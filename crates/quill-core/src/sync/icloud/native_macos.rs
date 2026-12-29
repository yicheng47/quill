//! Native macOS Foundation implementation of `IcloudSystemBackend` (#370 M4b).
//!
//! Compiled strictly under `#[cfg(target_os = "macos")]`. Zero Apple
//! dependencies are ever compiled or linked on Windows or Linux.
//!
//! Safety & lifetime invariants:
//! - Every native operation refuses execution on the UI/main thread
//!   (`pthread_main_np() == 0`).
//! - Container resolution reuses `icloud_probe` constants and bundle/dev guards
//!   and calls `NSFileManager::URLForUbiquityContainerIdentifier` on a bounded
//!   worker thread with NO `HOME` path fallback.
//! - Coordinated reads and writes use `NSFileCoordinator` with stack-allocated
//!   blocks (`block2::StackBlock`) inside short `autoreleasepool` scopes.
//! - Upload/download status queries (`NSURL::resourceValuesForKeys:error:`) and
//!   download requests (`startDownloadingUbiquitousItemAtURL:error:`) ALWAYS
//!   run OUTSIDE `NSFileCoordinator`.
//! - Opaque account tokens use native `[lhs isEqual:rhs]` object equality and
//!   `NSKeyedArchiver` / `NSKeyedUnarchiver` round-tripping with redacted
//!   `Debug` output.
//! - Account change (`NSUbiquityIdentityDidChangeNotification`) and remote
//!   metadata updates (`NSMetadataQuery` over `NSMetadataQueryUbiquitousDocumentsScope`)
//!   run on a dedicated background `NSRunLoop` thread whose observers and query
//!   are stopped and removed before the thread exits on `stop()`/`Drop`.

use std::any::Any;
use std::cell::RefCell;
use std::fmt;
use std::fs;
use std::os::macos::fs::MetadataExt as MacMetadataExt;
use std::os::unix::fs::MetadataExt as UnixMetadataExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use block2::{RcBlock, StackBlock};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::AnyObject;
use objc2::{msg_send, AnyThread};
use objc2_core_foundation::CFRunLoop;
use objc2_foundation::{
    NSArray, NSBundle, NSData, NSDate, NSDefaultRunLoopMode, NSDictionary, NSError,
    NSFileCoordinator, NSFileCoordinatorReadingOptions, NSFileCoordinatorWritingOptions,
    NSFileManager, NSKeyedArchiveRootObjectKey, NSKeyedArchiver, NSKeyedUnarchiver,
    NSMetadataQuery, NSMetadataQueryDidFinishGatheringNotification,
    NSMetadataQueryDidUpdateNotification, NSMetadataQueryUbiquitousDocumentsScope, NSNotification,
    NSNotificationCenter, NSNumber, NSOperationQueue, NSPredicate, NSRunLoop, NSString,
    NSURLFileSizeKey, NSURLIsDirectoryKey, NSURLIsRegularFileKey, NSURLIsSymbolicLinkKey,
    NSURLResourceKey, NSURLUbiquitousItemDownloadingErrorKey,
    NSURLUbiquitousItemDownloadingStatusCurrent, NSURLUbiquitousItemDownloadingStatusDownloaded,
    NSURLUbiquitousItemDownloadingStatusKey, NSURLUbiquitousItemDownloadingStatusNotDownloaded,
    NSURLUbiquitousItemHasUnresolvedConflictsKey, NSURLUbiquitousItemIsDownloadingKey,
    NSURLUbiquitousItemIsUploadedKey, NSURLUbiquitousItemIsUploadingKey,
    NSURLUbiquitousItemUploadingErrorKey, NSUbiquityIdentityDidChangeNotification, NSURL,
};

use crate::paths::{
    ACTIVE_BUILD_IDENTITY, APPLE_TEAM_ID, PROD_ICLOUD_CONTAINER_ID, PROD_IDENTIFIER,
    SYNC_TEST_ICLOUD_CONTAINER_ID, SYNC_TEST_IDENTIFIER,
};
use crate::sync::icloud_probe::{
    is_expected_container_url_path, is_expected_mac_bundle, is_off_main_thread,
    EXPECTED_MAC_BUNDLE_ID, ICLOUD_CONTAINER_ID,
};

use super::{
    file_identity_from_metadata, icloud_placeholder_path, is_icloud_placeholder_name,
    sanitize_io_error, DownloadAvailability, IcloudConsent, IcloudError, IcloudObserverHandle,
    IcloudSystemBackend, IcloudTransferErrorKind, ListedContainerEntry, ListingResult,
    OpaqueAccountToken, UbiquitousItemState,
};

const SF_DATALESS: u32 = 0x4000_0000;
const K_SEC_CS_SIGNING_INFORMATION: u32 = 2;

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecCodeInfoIdentifier: *const std::ffi::c_void;
    static kSecCodeInfoTeamIdentifier: *const std::ffi::c_void;
    static kSecCodeInfoEntitlementsDict: *const std::ffi::c_void;

    fn SecCodeCopySelf(flags: u32, self_code: *mut *mut std::ffi::c_void) -> i32;
    fn SecCodeCheckValidity(
        code: *mut std::ffi::c_void,
        flags: u32,
        requirement: *mut std::ffi::c_void,
    ) -> i32;
    fn SecCodeCopySigningInformation(
        code: *mut std::ffi::c_void,
        flags: u32,
        information: *mut *mut std::ffi::c_void,
    ) -> i32;

    fn CMSDecoderCreate(cms_decoder_out: *mut *mut std::ffi::c_void) -> i32;
    fn CMSDecoderUpdateMessage(
        cms_decoder: *mut std::ffi::c_void,
        msg_bytes: *const std::ffi::c_void,
        msg_bytes_len: usize,
    ) -> i32;
    fn CMSDecoderFinalizeMessage(cms_decoder: *mut std::ffi::c_void) -> i32;
    fn CMSDecoderCopyContent(
        cms_decoder: *mut std::ffi::c_void,
        content_out: *mut *const std::ffi::c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const std::ffi::c_void);
    fn CFGetTypeID(cf: *const std::ffi::c_void) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFPropertyListCreateWithData(
        allocator: *const std::ffi::c_void,
        data: *const std::ffi::c_void,
        options: usize,
        format: *mut usize,
        error: *mut *const std::ffi::c_void,
    ) -> *const std::ffi::c_void;
}

struct CfGuard(*const std::ffi::c_void);
impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Pointer was retained by CoreFoundation/Security Copy/Create API.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn ns_dict_string(dict: &NSDictionary<AnyObject, AnyObject>, key: &str) -> Option<String> {
    let k = NSString::from_str(key);
    let k_obj: &AnyObject = &k;
    dict.objectForKey(k_obj)
        .and_then(|o| o.downcast::<NSString>().ok())
        .map(|s| s.to_string())
}

fn ns_dict_string_array(
    dict: &NSDictionary<AnyObject, AnyObject>,
    key: &str,
) -> Option<Vec<String>> {
    let k = NSString::from_str(key);
    let k_obj: &AnyObject = &k;
    let arr = dict
        .objectForKey(k_obj)
        .and_then(|o| o.downcast::<NSArray>().ok())?;
    let mut out = Vec::with_capacity(arr.count());
    for idx in 0..arr.count() {
        let item = arr.objectAtIndex(idx);
        let Ok(s) = item.downcast::<NSString>() else {
            return None;
        };
        out.push(s.to_string());
    }
    Some(out)
}

fn is_restricted_icloud_entitlement_key(key: &str) -> bool {
    key.starts_with("com.apple.developer.icloud")
        || key.starts_with("com.apple.developer.ubiquity")
        || key == "com.apple.application-identifier"
        || key == "com.apple.developer.team-identifier"
}

fn validate_signed_entitlements_dict(
    ent_dict: &NSDictionary<AnyObject, AnyObject>,
    expected_bundle_id: &str,
    expected_team_id: &str,
    expected_container_id: &str,
) -> Result<(), &'static str> {
    if expected_bundle_id == SYNC_TEST_IDENTIFIER
        && (expected_container_id == PROD_ICLOUD_CONTAINER_ID
            || expected_bundle_id == PROD_IDENTIFIER)
    {
        return Err("sync_test_production_identity_forbidden");
    }

    let expected_app_id = format!("{expected_team_id}.{expected_bundle_id}");
    if ns_dict_string(ent_dict, "com.apple.application-identifier").as_deref()
        != Some(expected_app_id.as_str())
    {
        return Err("entitlement_app_id_mismatch");
    }
    if ns_dict_string(ent_dict, "com.apple.developer.team-identifier").as_deref()
        != Some(expected_team_id)
    {
        return Err("entitlement_team_id_mismatch");
    }
    if ns_dict_string_array(ent_dict, "com.apple.developer.icloud-services").as_deref()
        != Some(&["CloudDocuments".to_string()][..])
    {
        return Err("entitlement_icloud_services_mismatch");
    }
    let expected_containers = [expected_container_id.to_string()];
    if ns_dict_string_array(ent_dict, "com.apple.developer.icloud-container-identifiers").as_deref()
        != Some(&expected_containers[..])
    {
        return Err("entitlement_icloud_containers_mismatch");
    }
    if ns_dict_string_array(
        ent_dict,
        "com.apple.developer.ubiquity-container-identifiers",
    )
    .as_deref()
        != Some(&expected_containers[..])
    {
        return Err("entitlement_ubiquity_containers_mismatch");
    }
    if ns_dict_string(ent_dict, "com.apple.developer.icloud-container-environment").as_deref()
        != Some("Production")
    {
        return Err("entitlement_icloud_environment_mismatch");
    }

    let keys = ent_dict.allKeys();
    let mut restricted_count = 0usize;
    for idx in 0..keys.count() {
        let key_obj = keys.objectAtIndex(idx);
        let Ok(key_str) = key_obj.downcast::<NSString>() else {
            return Err("entitlement_non_string_key");
        };
        let key_s = key_str.to_string();
        if is_restricted_icloud_entitlement_key(&key_s) {
            restricted_count += 1;
        }
    }
    if restricted_count != 6 {
        return Err("entitlement_unexpected_restricted_keys");
    }

    Ok(())
}

fn decode_cms_content(cms_bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    if cms_bytes.is_empty() {
        return Err("profile_empty");
    }
    let mut decoder_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: Passing a valid out-pointer to `CMSDecoderCreate`.
    let rc_create = unsafe { CMSDecoderCreate(&mut decoder_ptr) };
    if rc_create != 0 || decoder_ptr.is_null() {
        return Err("profile_cms_decoder_create_failed");
    }
    let _decoder_guard = CfGuard(decoder_ptr);

    // SAFETY: `decoder_ptr` is valid and `cms_bytes` slice is valid for its length.
    let rc_update = unsafe {
        CMSDecoderUpdateMessage(
            decoder_ptr,
            cms_bytes.as_ptr().cast::<std::ffi::c_void>(),
            cms_bytes.len(),
        )
    };
    if rc_update != 0 {
        return Err("profile_cms_decode_failed");
    }

    // SAFETY: `decoder_ptr` is valid and has received message bytes.
    let rc_final = unsafe { CMSDecoderFinalizeMessage(decoder_ptr) };
    if rc_final != 0 {
        return Err("profile_cms_finalize_failed");
    }

    let mut content_ptr: *const std::ffi::c_void = std::ptr::null();
    // SAFETY: `decoder_ptr` is finalized; `CMSDecoderCopyContent` retains a `CFDataRef`.
    let rc_content = unsafe { CMSDecoderCopyContent(decoder_ptr, &mut content_ptr) };
    if rc_content != 0 || content_ptr.is_null() {
        return Err("profile_cms_content_missing");
    }
    let _content_guard = CfGuard(content_ptr);

    autoreleasepool(|_| {
        // SAFETY: `content_ptr` is a valid retained `CFDataRef` toll-free bridged to `NSData`.
        let data: &NSData = unsafe { &*(content_ptr as *const NSData) };
        let out = data.to_vec();
        if out.is_empty() {
            Err("profile_plist_empty")
        } else {
            Ok(out)
        }
    })
}

pub(crate) fn validate_provisioning_profile_plist_bytes(
    plist_bytes: &[u8],
    expected_bundle_id: &str,
    expected_team_id: &str,
    expected_container_id: &str,
    now_epoch_secs: f64,
) -> Result<(), &'static str> {
    if plist_bytes.is_empty() {
        return Err("profile_plist_empty");
    }
    autoreleasepool(|_| {
        let ns_data = NSData::with_bytes(plist_bytes);
        let data_ptr = (&*ns_data as *const NSData).cast::<std::ffi::c_void>();
        let mut cf_err: *const std::ffi::c_void = std::ptr::null();
        // SAFETY: `data_ptr` is a valid `NSData`/`CFDataRef` for this call.
        let plist_ptr = unsafe {
            CFPropertyListCreateWithData(
                std::ptr::null(),
                data_ptr,
                0,
                std::ptr::null_mut(),
                &mut cf_err,
            )
        };
        let _err_guard = CfGuard(cf_err);
        if plist_ptr.is_null() {
            return Err("profile_plist_parse_failed");
        }
        let _plist_guard = CfGuard(plist_ptr);

        // SAFETY: `plist_ptr` is a non-null CoreFoundation object.
        if unsafe { CFGetTypeID(plist_ptr) != CFDictionaryGetTypeID() } {
            return Err("profile_plist_not_dict");
        }
        // SAFETY: Verified to be a `CFDictionaryRef`, toll-free bridged to `NSDictionary`.
        let profile_dict: &NSDictionary<AnyObject, AnyObject> =
            unsafe { &*(plist_ptr as *const NSDictionary<AnyObject, AnyObject>) };

        // 1. ExpirationDate must exist and be strictly in the future.
        let exp_key = NSString::from_str("ExpirationDate");
        let exp_key_obj: &AnyObject = &exp_key;
        let Some(exp_date) = profile_dict
            .objectForKey(exp_key_obj)
            .and_then(|o| o.downcast::<NSDate>().ok())
        else {
            return Err("profile_expiration_missing");
        };
        if exp_date.timeIntervalSince1970() <= now_epoch_secs {
            return Err("profile_expired");
        }

        // 2. Platform must include OSX.
        let Some(platforms) = ns_dict_string_array(profile_dict, "Platform") else {
            return Err("profile_platform_missing");
        };
        if !platforms.iter().any(|p| p == "OSX") {
            return Err("profile_platform_not_osx");
        }

        // 3. DeveloperCertificates must be a non-empty array.
        let certs_key = NSString::from_str("DeveloperCertificates");
        let certs_key_obj: &AnyObject = &certs_key;
        let Some(certs_arr) = profile_dict
            .objectForKey(certs_key_obj)
            .and_then(|o| o.downcast::<NSArray>().ok())
        else {
            return Err("profile_certs_missing");
        };
        if certs_arr.count() == 0 {
            return Err("profile_certs_empty");
        }

        // 4. Entitlements must pin exact application-id, team-id, and container lists.
        let ent_key = NSString::from_str("Entitlements");
        let ent_key_obj: &AnyObject = &ent_key;
        let Some(ent_dict) = profile_dict
            .objectForKey(ent_key_obj)
            .and_then(|o| o.downcast::<NSDictionary>().ok())
        else {
            return Err("profile_entitlements_missing");
        };

        let expected_app_id = format!("{expected_team_id}.{expected_bundle_id}");
        if ns_dict_string(&ent_dict, "com.apple.application-identifier").as_deref()
            != Some(expected_app_id.as_str())
        {
            return Err("profile_app_id_mismatch");
        }
        if ns_dict_string(&ent_dict, "com.apple.developer.team-identifier").as_deref()
            != Some(expected_team_id)
        {
            return Err("profile_team_id_mismatch");
        }

        let expected_containers = [expected_container_id.to_string()];
        let icloud_containers =
            ns_dict_string_array(&ent_dict, "com.apple.developer.icloud-container-identifiers");
        if icloud_containers.as_deref() != Some(&expected_containers[..]) {
            return Err("profile_icloud_containers_mismatch");
        }
        let ubiquity_containers =
            ns_dict_string_array(&ent_dict, "com.apple.developer.ubiquity-container-identifiers");
        if ubiquity_containers.as_deref() != Some(&expected_containers[..]) {
            return Err("profile_ubiquity_containers_mismatch");
        }

        // Services may be "*" (Apple Developer ID profile wildcard) or an array containing CloudDocuments.
        let services_ok =
            ns_dict_string(&ent_dict, "com.apple.developer.icloud-services").as_deref()
                == Some("*")
                || ns_dict_string_array(&ent_dict, "com.apple.developer.icloud-services")
                    .is_some_and(|vals| vals.iter().any(|v| v == "CloudDocuments"));
        if !services_ok {
            return Err("profile_icloud_services_mismatch");
        }

        // Container environment may be "Production" or an array containing "Production".
        let env_ok =
            ns_dict_string(&ent_dict, "com.apple.developer.icloud-container-environment").as_deref()
                == Some("Production")
                || ns_dict_string_array(&ent_dict, "com.apple.developer.icloud-container-environment")
                    .is_some_and(|vals| vals.iter().any(|v| v == "Production"));
        if !env_ok {
            return Err("profile_icloud_environment_mismatch");
        }

        Ok(())
    })
}

/// Strictly validate a macOS Nightly `CFBundleShortVersionString` matching
/// `.github/workflows/nightly.yml` and `resolveMacBundleVersion`:
/// `<major>.<minor>.<patch>-nightly.<12-digit UTC stamp>`.
#[cfg(any(feature = "macos-nightly-icloud", test))]
pub(crate) fn is_valid_nightly_short_version(version: &str) -> bool {
    let Some((base, stamp)) = version.split_once("-nightly.") else {
        return false;
    };
    let mut base_parts = base.split('.');
    let (Some(major), Some(minor), Some(patch), None) = (
        base_parts.next(),
        base_parts.next(),
        base_parts.next(),
        base_parts.next(),
    ) else {
        return false;
    };
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    all_digits(major)
        && all_digits(minor)
        && all_digits(patch)
        && stamp.len() == 12
        && stamp.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(any(feature = "macos-nightly-icloud", test))]
pub(crate) fn validate_nightly_info_dict(
    info_dict: &NSDictionary<NSString, AnyObject>,
) -> Result<(), &'static str> {
    let key = NSString::from_str("CFBundleShortVersionString");
    let Some(short_version) = info_dict
        .objectForKey(&key)
        .and_then(|o| o.downcast::<NSString>().ok())
        .map(|s| s.to_string())
    else {
        return Err("nightly_version_missing");
    };
    if !is_valid_nightly_short_version(&short_version) {
        return Err("nightly_version_mismatch");
    }
    Ok(())
}

/// Verify at runtime that the active macOS host is the signed bundle matching
/// the compile-time build identity (`EXPECTED_MAC_BUNDLE_ID`, `APPLE_TEAM_ID`),
/// carrying the exact scoped restricted iCloud entitlements for
/// `ICLOUD_CONTAINER_ID` AND a valid non-symlink embedded provisioning profile
/// matching the exact same application ID, team, and container lists.
///
/// When compiled with `macos-nightly-icloud`, additionally requires that the
/// code-signature-sealed `Info.plist` `CFBundleShortVersionString` is a strict
/// Nightly version string (`<major>.<minor>.<patch>-nightly.<12 digits>`).
pub fn verify_signed_mac_host_bundle() -> Result<(), &'static str> {
    if ACTIVE_BUILD_IDENTITY.is_sync_test_app
        && (EXPECTED_MAC_BUNDLE_ID == PROD_IDENTIFIER
            || ICLOUD_CONTAINER_ID == PROD_ICLOUD_CONTAINER_ID)
    {
        return Err("sync_test_production_identity_forbidden");
    }
    if !ACTIVE_BUILD_IDENTITY.is_sync_test_app
        && (EXPECTED_MAC_BUNDLE_ID == SYNC_TEST_IDENTIFIER
            || ICLOUD_CONTAINER_ID == SYNC_TEST_ICLOUD_CONTAINER_ID)
    {
        return Err("standard_sync_test_identity_forbidden");
    }
    if !is_expected_mac_bundle() {
        return Err("bundle_identifier_mismatch");
    }

    autoreleasepool(|_| {
        let mut code_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: Passing zero flags and a valid out-pointer to `SecCodeCopySelf`.
        let status_self = unsafe { SecCodeCopySelf(0, &mut code_ptr) };
        if status_self != 0 || code_ptr.is_null() {
            return Err("seccode_copy_self_failed");
        }
        let _code_guard = CfGuard(code_ptr);

        // Verify the runtime binary has a valid code signature.
        // SAFETY: `code_ptr` is a valid `SecCodeRef` from `SecCodeCopySelf`.
        let status_valid = unsafe { SecCodeCheckValidity(code_ptr, 0, std::ptr::null_mut()) };
        if status_valid != 0 {
            return Err("seccode_signature_invalid");
        }

        let mut info_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `code_ptr` is valid; `K_SEC_CS_SIGNING_INFORMATION` returns a
        // `CFDictionaryRef` toll-free bridged to `NSDictionary`.
        let status_info = unsafe {
            SecCodeCopySigningInformation(code_ptr, K_SEC_CS_SIGNING_INFORMATION, &mut info_ptr)
        };
        if status_info != 0 || info_ptr.is_null() {
            return Err("seccode_signing_info_failed");
        }
        let _info_guard = CfGuard(info_ptr);

        // SAFETY: `info_ptr` is a valid retained `CFDictionaryRef` toll-free
        // bridged to `NSDictionary<NSString, AnyObject>` for this autoreleasepool scope.
        let info_dict: &NSDictionary<NSString, AnyObject> =
            unsafe { &*(info_ptr as *const NSDictionary<NSString, AnyObject>) };

        // SAFETY: `kSecCodeInfo*` are immutable Security.framework `CFStringRef` constants.
        let id_key: &NSString = unsafe { &*(kSecCodeInfoIdentifier as *const NSString) };
        let Some(ident) = info_dict
            .objectForKey(id_key)
            .and_then(|o| o.downcast::<NSString>().ok())
        else {
            return Err("signing_identifier_missing");
        };
        if ident.to_string() != EXPECTED_MAC_BUNDLE_ID {
            return Err("signing_identifier_mismatch");
        }

        let team_key: &NSString = unsafe { &*(kSecCodeInfoTeamIdentifier as *const NSString) };
        let Some(team) = info_dict
            .objectForKey(team_key)
            .and_then(|o| o.downcast::<NSString>().ok())
        else {
            return Err("signing_team_missing");
        };
        if team.to_string() != APPLE_TEAM_ID {
            return Err("signing_team_mismatch");
        }

        let ent_key: &NSString = unsafe { &*(kSecCodeInfoEntitlementsDict as *const NSString) };
        let Some(ent_obj) = info_dict.objectForKey(ent_key) else {
            return Err("entitlements_missing");
        };
        let Ok(ent_dict) = ent_obj.downcast::<NSDictionary>() else {
            return Err("entitlements_not_dict");
        };
        validate_signed_entitlements_dict(
            &ent_dict,
            EXPECTED_MAC_BUNDLE_ID,
            APPLE_TEAM_ID,
            ICLOUD_CONTAINER_ID,
        )?;

        let bundle_path = PathBuf::from(NSBundle::mainBundle().bundlePath().to_string());
        let profile_path = bundle_path
            .join("Contents")
            .join("embedded.provisionprofile");
        let meta = fs::symlink_metadata(&profile_path).map_err(|_| "embedded_profile_missing")?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
            return Err("embedded_profile_invalid");
        }
        let cms_bytes = fs::read(&profile_path).map_err(|_| "embedded_profile_read_failed")?;
        let plist_bytes = decode_cms_content(&cms_bytes)?;
        let now_epoch_secs = chrono::Utc::now().timestamp() as f64;
        validate_provisioning_profile_plist_bytes(
            &plist_bytes,
            EXPECTED_MAC_BUNDLE_ID,
            APPLE_TEAM_ID,
            ICLOUD_CONTAINER_ID,
            now_epoch_secs,
        )?;

        #[cfg(feature = "macos-nightly-icloud")]
        {
            let Some(bundle_info) = NSBundle::mainBundle().infoDictionary() else {
                return Err("bundle_info_missing");
            };
            validate_nightly_info_dict(&bundle_info)?;
        }

        Ok(())
    })
}

pub(crate) fn is_signed_and_entitled_mac_app() -> bool {
    verify_signed_mac_host_bundle().is_ok()
}

/// Thread-safe wrapper around a retained `CFRunLoop` reference.
/// Apple documents `CFRunLoopWakeUp` and `CFRunLoopStop` as explicitly safe to
/// invoke from any thread.
struct SendCfRunLoop(Retained<CFRunLoop>);

// SAFETY: `CFRunLoop` supports cross-thread `CFRunLoopWakeUp` / `CFRunLoopStop`
// and reference counting via `CFRetain` / `CFRelease`.
unsafe impl Send for SendCfRunLoop {}
unsafe impl Sync for SendCfRunLoop {}

/// Opaque macOS `NSFileManager.ubiquityIdentityToken` wrapper using native
/// `[lhs isEqual:rhs]` object equality and `NSKeyedArchiver` persistence.
pub struct MacOsAccountToken {
    inner: Retained<AnyObject>,
}

// SAFETY: Apple documents `ubiquityIdentityToken` as an immutable opaque token
// conforming to `NSCopying` and `NSCoding`. Every instance stored here is
// either copied on capture (`copy`) or freshly unarchived via
// `NSKeyedUnarchiver`, so its retained Objective-C object is immutable and safe
// to send/share across threads for `isEqual:` comparison and archiving.
unsafe impl Send for MacOsAccountToken {}
unsafe impl Sync for MacOsAccountToken {}

impl fmt::Debug for MacOsAccountToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MacOsAccountToken(<redacted>)")
    }
}

impl MacOsAccountToken {
    /// Wrap a retained Objective-C object conforming to `NSObjectProtocol + NSCopying + NSCoding`,
    /// taking an immutable copy when supported.
    pub(crate) fn from_objc_object(obj: Retained<AnyObject>) -> Self {
        let copied = autoreleasepool(|_| {
            // SAFETY: Apple's `ubiquityIdentityToken` conforms to `NSCopying`.
            let copy_res: Option<Retained<AnyObject>> = unsafe { msg_send![&*obj, copy] };
            copy_res.unwrap_or(obj)
        });
        Self { inner: copied }
    }

    pub(crate) fn unarchive(bytes: &[u8]) -> Result<Self, IcloudError> {
        if bytes.is_empty() {
            return Err(IcloudError::TokenArchiveError {
                code: "empty_archive".to_string(),
            });
        }
        autoreleasepool(|_| {
            let data = NSData::with_bytes(bytes);
            // SAFETY: `NSKeyedUnarchiver` reads local-only `secrets.db` bytes
            // archived by `NSKeyedArchiver` for the opaque Apple token.
            let unarchiver = unsafe {
                NSKeyedUnarchiver::initForReadingFromData_error(NSKeyedUnarchiver::alloc(), &data)
            }
            .map_err(|_| IcloudError::TokenArchiveError {
                code: "unarchiver_init_failed".to_string(),
            })?;
            unsafe {
                unarchiver.setRequiresSecureCoding(false);
            }
            let decoded = unsafe {
                unarchiver.decodeTopLevelObjectForKey_error(NSKeyedArchiveRootObjectKey)
            }
            .map_err(|_| IcloudError::TokenArchiveError {
                code: "unarchiver_decode_failed".to_string(),
            })?;
            unsafe {
                unarchiver.finishDecoding();
            }
            Ok(Self::from_objc_object(decoded))
        })
    }
}

impl OpaqueAccountToken for MacOsAccountToken {
    fn token_equals(&self, other: &dyn OpaqueAccountToken) -> bool {
        let Some(other_mac) = other.as_any().downcast_ref::<MacOsAccountToken>() else {
            return false;
        };
        autoreleasepool(|_| {
            // SAFETY: Both `self.inner` and `other_mac.inner` are valid retained
            // Objective-C objects conforming to `NSObjectProtocol`.
            unsafe { msg_send![&*self.inner, isEqual: &*other_mac.inner] }
        })
    }

    fn archive_bytes(&self) -> Result<Vec<u8>, IcloudError> {
        autoreleasepool(|_| {
            // SAFETY: `self.inner` conforms to `NSCoding`.
            let data = unsafe {
                NSKeyedArchiver::archivedDataWithRootObject_requiringSecureCoding_error(
                    &self.inner,
                    false,
                )
            }
            .map_err(|_| IcloudError::TokenArchiveError {
                code: "archive_failed".to_string(),
            })?;
            Ok(data.to_vec())
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Active background `NSRunLoop` observer handle with deterministic, bounded
/// teardown (stops `NSMetadataQuery`, removes all `NSNotificationCenter`
/// observers, wakes/stops `CFRunLoop`, and joins within a strict timeout).
pub struct MacOsObserverHandle {
    stop_flag: Arc<AtomicBool>,
    observer_exited: Arc<(Mutex<bool>, Condvar)>,
    cf_run_loop: Mutex<Option<SendCfRunLoop>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl MacOsObserverHandle {
    fn spawn_notification_loop(
        observe_metadata_query: bool,
        custom_notification_name: Option<String>,
        on_notification: Arc<dyn Fn() + Send + Sync>,
        on_remote_change: Option<Arc<dyn Fn() + Send + Sync>>,
        metadata_gathered: Arc<AtomicBool>,
    ) -> Result<Self, IcloudError> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop_flag);
        let observer_exited = Arc::new((Mutex::new(false), Condvar::new()));
        let exited_for_thread = Arc::clone(&observer_exited);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<SendCfRunLoop, IcloudError>>(1);

        let handle = std::thread::Builder::new()
            .name("quill-icloud-runloop".into())
            .spawn(move || {
                autoreleasepool(|_| {
                    let run_loop = NSRunLoop::currentRunLoop();
                    let cf_rl = run_loop.getCFRunLoop();
                    let center = NSNotificationCenter::defaultCenter();

                    let custom_ns_name = custom_notification_name
                        .as_deref()
                        .map(NSString::from_str);
                    let notif_name_ref: &objc2_foundation::NSNotificationName =
                        match custom_ns_name.as_deref() {
                            Some(custom) => custom,
                            // SAFETY: `NSUbiquityIdentityDidChangeNotification` is a static Foundation constant.
                            None => unsafe { NSUbiquityIdentityDidChangeNotification },
                        };

                    let notif_queue = NSOperationQueue::new();
                    notif_queue.setMaxConcurrentOperationCount(1);

                    let notif_cb = Arc::clone(&on_notification);
                    let notif_block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
                        notif_cb();
                    });
                    // SAFETY: Observer token is retained until explicitly removed
                    // with `center.removeObserver` before this thread exits. Using
                    // a dedicated serial background `NSOperationQueue` ensures
                    // delivery always runs off the main/posting thread.
                    let notif_observer = unsafe {
                        center.addObserverForName_object_queue_usingBlock(
                            Some(notif_name_ref),
                            None,
                            Some(&notif_queue),
                            &notif_block,
                        )
                    };

                    type ObjcObserverToken = Retained<
                        objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>,
                    >;
                    let mut query_bundle: Option<(
                        Retained<NSMetadataQuery>,
                        ObjcObserverToken,
                        ObjcObserverToken,
                    )> = None;

                    if observe_metadata_query {
                        if let Some(remote_cb) = on_remote_change {
                            let query = NSMetadataQuery::new();
                            let scope_any: &AnyObject =
                                unsafe { NSMetadataQueryUbiquitousDocumentsScope }.as_ref();
                            let scopes = NSArray::from_slice(&[scope_any]);
                            // SAFETY: `NSMetadataQueryUbiquitousDocumentsScope` is a
                            // documented `NSString` search scope for `NSMetadataQuery`
                            // observing `<container>/Documents/v2/libraries/<library-id>/...`.
                            unsafe {
                                query.setSearchScopes(&scopes);
                            }
                            let fmt = NSString::from_str("kMDItemFSName LIKE '*'");
                            // SAFETY: Constant format string with no arguments.
                            let predicate = unsafe {
                                NSPredicate::predicateWithFormat_argumentArray(&fmt, None)
                            };
                            query.setPredicate(Some(&predicate));

                            let query_any: &AnyObject = query.as_ref();
                            let gathered_flag = Arc::clone(&metadata_gathered);
                            let cb_finish = Arc::clone(&remote_cb);
                            let finish_block = RcBlock::new(move |_n: NonNull<NSNotification>| {
                                gathered_flag.store(true, Ordering::Release);
                                cb_finish();
                            });
                            let finish_obs = unsafe {
                                center.addObserverForName_object_queue_usingBlock(
                                    Some(NSMetadataQueryDidFinishGatheringNotification),
                                    Some(query_any),
                                    None,
                                    &finish_block,
                                )
                            };

                            let cb_update = Arc::clone(&remote_cb);
                            let update_block = RcBlock::new(move |_n: NonNull<NSNotification>| {
                                cb_update();
                            });
                            let update_obs = unsafe {
                                center.addObserverForName_object_queue_usingBlock(
                                    Some(NSMetadataQueryDidUpdateNotification),
                                    Some(query_any),
                                    None,
                                    &update_block,
                                )
                            };

                            if !query.startQuery() {
                                unsafe {
                                    center.removeObserver(finish_obs.as_ref());
                                    center.removeObserver(update_obs.as_ref());
                                    center.removeObserver(notif_observer.as_ref());
                                }
                                let _ = ready_tx.send(Err(IcloudError::CoordinatorFailed {
                                    code: "metadata_query_start_failed".to_string(),
                                }));
                                return;
                            }
                            query_bundle = Some((query, finish_obs, update_obs));
                        }
                    }

                    let _ = ready_tx.send(Ok(SendCfRunLoop(cf_rl)));

                    while !stop_for_thread.load(Ordering::Acquire) {
                        autoreleasepool(|_| {
                            let limit = NSDate::dateWithTimeIntervalSinceNow(0.1);
                            // SAFETY: `NSDefaultRunLoopMode` is a static Foundation constant.
                            let mode = unsafe { NSDefaultRunLoopMode };
                            let _ = run_loop.runMode_beforeDate(mode, &limit);
                        });
                    }

                    // Clean teardown: stop query and unregister ALL observers
                    // BEFORE dropping blocks or exiting thread.
                    if let Some((query, finish_obs, update_obs)) = query_bundle {
                        query.stopQuery();
                        unsafe {
                            center.removeObserver(finish_obs.as_ref());
                            center.removeObserver(update_obs.as_ref());
                        }
                    }
                    unsafe {
                        center.removeObserver(notif_observer.as_ref());
                    }
                    notif_queue.cancelAllOperations();
                });

                let (ex_lock, ex_cvar) = &*exited_for_thread;
                let mut done = ex_lock.lock().unwrap_or_else(|e| e.into_inner());
                *done = true;
                ex_cvar.notify_all();
            })
            .map_err(|_| IcloudError::Io {
                code: "observer_thread_spawn_failed".to_string(),
            })?;

        let cf_run_loop = match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(rl)) => rl,
            Ok(Err(err)) => {
                stop_flag.store(true, Ordering::Release);
                return Err(err);
            }
            Err(_) => {
                // Signal shutdown immediately so the spawned thread exits cleanly
                // instead of being orphaned on startup timeout.
                stop_flag.store(true, Ordering::Release);
                return Err(IcloudError::ContainerTimedOut);
            }
        };

        Ok(Self {
            stop_flag,
            observer_exited,
            cf_run_loop: Mutex::new(Some(cf_run_loop)),
            thread: Mutex::new(Some(handle)),
        })
    }
}

impl IcloudObserverHandle for MacOsObserverHandle {
    fn stop_bounded(&self, timeout: Duration) -> bool {
        self.stop_flag.store(true, Ordering::Release);
        if let Ok(guard) = self.cf_run_loop.lock() {
            if let Some(ref rl) = *guard {
                rl.0.wake_up();
                rl.0.stop();
            }
        }

        let deadline = Instant::now() + timeout;
        let (ex_lock, ex_cvar) = &*self.observer_exited;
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
        drop(exited);

        if let Ok(mut guard) = self.thread.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
        if let Ok(mut guard) = self.cf_run_loop.lock() {
            guard.take();
        }
        true
    }

    fn stop(&self) {
        let _ = self.stop_bounded(Duration::from_secs(2));
    }

    fn exited_signal(&self) -> Option<Arc<(Mutex<bool>, Condvar)>> {
        Some(Arc::clone(&self.observer_exited))
    }
}

impl Drop for MacOsObserverHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone)]
struct AuthorizedContainer {
    root: PathBuf,
    allow_writes: bool,
}

/// Real macOS Foundation backend implementing `IcloudSystemBackend`.
///
/// Every ubiquity/container API remains locked until `resolve_container_root`
/// succeeds under explicit consent, non-dev, off-main-thread, and signed +
/// entitled `com.wycstudios.quill` verification. Read-only discovery consent
/// keeps `coordinate_write` locked fail-closed.
pub struct MacOsIcloudBackend {
    /// Current per-query gathering readiness flag. Swapped to a fresh `false`
    /// flag on every `resolve_container_root` and `start_observers` so stale
    /// callbacks from prior queries can never mark a new session gathered.
    metadata_gathering_finished: Mutex<Arc<AtomicBool>>,
    authorized_container: Mutex<Option<AuthorizedContainer>>,
}

impl Default for MacOsIcloudBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsIcloudBackend {
    pub fn new() -> Self {
        Self {
            metadata_gathering_finished: Mutex::new(Arc::new(AtomicBool::new(false))),
            authorized_container: Mutex::new(None),
        }
    }

    fn current_gathering_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(
            &self
                .metadata_gathering_finished
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    fn reset_gathering_flag(&self) -> Arc<AtomicBool> {
        let fresh = Arc::new(AtomicBool::new(false));
        *self
            .metadata_gathering_finished
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Arc::clone(&fresh);
        fresh
    }

    pub fn metadata_gathering_finished(&self) -> bool {
        self.current_gathering_flag().load(Ordering::Acquire)
    }

    fn require_authorized_container(&self) -> Result<AuthorizedContainer, IcloudError> {
        self.authorized_container
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or(IcloudError::ConsentRequired)
    }

    fn require_path_in_authorized_container(
        &self,
        path: &Path,
        require_write: bool,
    ) -> Result<(), IcloudError> {
        let auth = self.require_authorized_container()?;
        if require_write && !auth.allow_writes {
            return Err(IcloudError::ConsentRequired);
        }
        if !path.starts_with(&auth.root) {
            return Err(IcloudError::PathAliasingRejected);
        }
        Ok(())
    }

    fn coordinate_read_raw(
        &self,
        path: &Path,
        without_changes: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError> {
        require_off_main()?;
        autoreleasepool(|_| {
            let url = url_from_path(path)?;
            let coordinator =
                NSFileCoordinator::initWithFilePresenter(NSFileCoordinator::alloc(), None);
            let options = if without_changes {
                NSFileCoordinatorReadingOptions::WithoutChanges
            } else {
                NSFileCoordinatorReadingOptions::empty()
            };
            let mut coord_err: Option<Retained<NSError>> = None;
            let accessor_cell = RefCell::new(accessor);
            let result_cell: RefCell<Option<Result<(), IcloudError>>> = RefCell::new(None);

            let block = StackBlock::new(|new_url: NonNull<NSURL>| {
                // SAFETY: `NSFileCoordinator` passes a valid `NSURL` pointer for
                // the duration of this synchronous accessor invocation.
                let url_ref = unsafe { new_url.as_ref() };
                let res = match url_ref.path() {
                    Some(p) => {
                        let pb = PathBuf::from(p.to_string());
                        (accessor_cell.borrow_mut())(&pb)
                    }
                    None => Err(IcloudError::CoordinatorFailed {
                        code: "missing_coordinated_url_path".to_string(),
                    }),
                };
                *result_cell.borrow_mut() = Some(res);
            });

            coordinator.coordinateReadingItemAtURL_options_error_byAccessor(
                &url,
                options,
                Some(&mut coord_err),
                &block,
            );

            if let Some(err) = coord_err {
                let (_kind, code) = classify_ns_error(&err);
                return Err(IcloudError::CoordinatorFailed { code });
            }
            match result_cell.into_inner() {
                Some(res) => res,
                None => Err(IcloudError::CoordinatorFailed {
                    code: "accessor_not_invoked".to_string(),
                }),
            }
        })
    }

    fn coordinate_write_raw(
        &self,
        path: &Path,
        for_deleting: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError> {
        require_off_main()?;
        autoreleasepool(|_| {
            let url = url_from_path(path)?;
            let coordinator =
                NSFileCoordinator::initWithFilePresenter(NSFileCoordinator::alloc(), None);
            let options = if for_deleting {
                NSFileCoordinatorWritingOptions::ForDeleting
            } else {
                NSFileCoordinatorWritingOptions::empty()
            };
            let mut coord_err: Option<Retained<NSError>> = None;
            let accessor_cell = RefCell::new(accessor);
            let result_cell: RefCell<Option<Result<(), IcloudError>>> = RefCell::new(None);

            let block = StackBlock::new(|new_url: NonNull<NSURL>| {
                // SAFETY: `NSFileCoordinator` passes a valid `NSURL` pointer for
                // the duration of this synchronous accessor invocation.
                let url_ref = unsafe { new_url.as_ref() };
                let res = match url_ref.path() {
                    Some(p) => {
                        let pb = PathBuf::from(p.to_string());
                        (accessor_cell.borrow_mut())(&pb)
                    }
                    None => Err(IcloudError::CoordinatorFailed {
                        code: "missing_coordinated_url_path".to_string(),
                    }),
                };
                *result_cell.borrow_mut() = Some(res);
            });

            coordinator.coordinateWritingItemAtURL_options_error_byAccessor(
                &url,
                options,
                Some(&mut coord_err),
                &block,
            );

            if let Some(err) = coord_err {
                let (_kind, code) = classify_ns_error(&err);
                return Err(IcloudError::CoordinatorFailed { code });
            }
            match result_cell.into_inner() {
                Some(res) => res,
                None => Err(IcloudError::CoordinatorFailed {
                    code: "accessor_not_invoked".to_string(),
                }),
            }
        })
    }
}

fn require_off_main() -> Result<(), IcloudError> {
    if !is_off_main_thread() {
        return Err(IcloudError::MainThreadForbidden);
    }
    Ok(())
}

pub(crate) fn classify_ns_error(err: &NSError) -> (IcloudTransferErrorKind, String) {
    let domain = err.domain().to_string();
    let code = err.code();
    let label = format!("{domain}({code})");
    let kind = match (domain.as_str(), code) {
        ("NSCocoaErrorDomain", 640) | ("NSPOSIXErrorDomain", 28) => {
            IcloudTransferErrorKind::LowDiskSpace
        }
        // NSUbiquitousFileNotUploadedDueToQuotaError = 4354
        ("NSCocoaErrorDomain", 4354)
        | ("CKErrorDomain", 25)
        | ("UBErrorDomain", 4)
        | ("NSPOSIXErrorDomain", 69) => IcloudTransferErrorKind::QuotaExceeded,
        // NSUbiquitousFileUbiquityServerNotAvailable = 4355
        ("NSCocoaErrorDomain", 4355)
        | ("NSURLErrorDomain", -1009 | -1005 | -1001 | -1004 | -1020)
        | ("CKErrorDomain", 3 | 4) => IcloudTransferErrorKind::Offline,
        ("NSCocoaErrorDomain", 257 | 513) | ("NSPOSIXErrorDomain", 13) => {
            IcloudTransferErrorKind::PermissionDenied
        }
        ("NSCocoaErrorDomain", 3072) => IcloudTransferErrorKind::Cancelled,
        _ => IcloudTransferErrorKind::Transient,
    };
    (kind, label)
}

fn url_from_path(path: &Path) -> Result<Retained<NSURL>, IcloudError> {
    let s = path.to_str().ok_or_else(|| IcloudError::InvalidKey {
        code: "non_utf8_path".to_string(),
    })?;
    let ns_path = NSString::from_str(s);
    Ok(NSURL::fileURLWithPath(&ns_path))
}

impl IcloudSystemBackend for MacOsIcloudBackend {
    fn is_native_production_backend(&self) -> bool {
        true
    }

    fn resolve_container_root(
        &self,
        is_dev: bool,
        consent: &IcloudConsent,
        timeout: Duration,
    ) -> Result<PathBuf, IcloudError> {
        if is_dev {
            return Err(IcloudError::RefusedInDev);
        }
        require_off_main()?;
        if !consent.is_read_only() && !consent.has_provider_managed_disclosure() {
            return Err(IcloudError::DisclosureNotAcknowledged);
        }
        if !is_signed_and_entitled_mac_app() {
            return Err(IcloudError::RefusedUnbundled);
        }

        let (tx, rx) = mpsc::sync_channel::<Result<PathBuf, IcloudError>>(1);
        std::thread::Builder::new()
            .name("quill-icloud-resolve".into())
            .spawn(move || {
                let res = autoreleasepool(|_| {
                    if !is_off_main_thread() {
                        return Err(IcloudError::MainThreadForbidden);
                    }
                    let fm = NSFileManager::defaultManager();
                    let ns_id = NSString::from_str(ICLOUD_CONTAINER_ID);
                    let Some(url) = fm.URLForUbiquityContainerIdentifier(Some(&ns_id)) else {
                        return Err(IcloudError::ContainerUnavailable);
                    };
                    if !url.isFileURL() {
                        return Err(IcloudError::ContainerUnavailable);
                    }
                    let Some(ns_path) = url.path() else {
                        return Err(IcloudError::ContainerUnavailable);
                    };
                    Ok(PathBuf::from(ns_path.to_string()))
                });
                let _ = tx.send(res);
            })
            .map_err(|_| IcloudError::Io {
                code: "resolve_thread_spawn_failed".to_string(),
            })?;

        let resolved = match rx.recv_timeout(timeout) {
            Ok(res) => res?,
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(IcloudError::ContainerTimedOut),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(IcloudError::ContainerUnavailable)
            }
        };

        if !is_expected_container_url_path(&resolved, ICLOUD_CONTAINER_ID) {
            return Err(IcloudError::PathAliasingRejected);
        }

        let meta = fs::symlink_metadata(&resolved).map_err(|_| IcloudError::ContainerUnavailable)?;
        if meta.file_type().is_symlink() {
            return Err(IcloudError::SymlinkRejected);
        }
        if !meta.is_dir() {
            return Err(IcloudError::ContainerUnavailable);
        }

        *self
            .authorized_container
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(AuthorizedContainer {
            root: resolved.clone(),
            allow_writes: consent.has_provider_managed_disclosure(),
        });
        // Reset gathering readiness on every container resolution / reattach so
        // an earlier query can never mark a fresh container session gathered.
        let _ = self.reset_gathering_flag();
        Ok(resolved)
    }

    fn current_account_token(&self) -> Result<Option<Arc<dyn OpaqueAccountToken>>, IcloudError> {
        require_off_main()?;
        let _ = self.require_authorized_container()?;
        Ok(autoreleasepool(|_| {
            let fm = NSFileManager::defaultManager();
            fm.ubiquityIdentityToken()
                .map(|obj| Arc::new(MacOsAccountToken::from_objc_object(obj)) as Arc<dyn OpaqueAccountToken>)
        }))
    }

    fn unarchive_account_token(
        &self,
        archived_bytes: &[u8],
    ) -> Result<Arc<dyn OpaqueAccountToken>, IcloudError> {
        Ok(Arc::new(MacOsAccountToken::unarchive(archived_bytes)?))
    }

    fn item_state(&self, path: &Path) -> Result<UbiquitousItemState, IcloudError> {
        require_off_main()?;
        self.require_path_in_authorized_container(path, false)?;

        // Check lstat first so symlinks are NEVER followed and missing items
        // check sibling `.name.icloud` placeholders cleanly.
        let placeholder_candidate = icloud_placeholder_path(path);
        let (query_path, fs_meta, is_placeholder_file) = match fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let mut s = UbiquitousItemState::missing();
                    s.exists = true;
                    s.is_symlink = true;
                    return Ok(s);
                }
                (path.to_path_buf(), Some(meta), false)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(ph_path) = placeholder_candidate.filter(|p| p.exists()) {
                    let ph_meta = fs::symlink_metadata(&ph_path).ok();
                    if ph_meta
                        .as_ref()
                        .is_some_and(|m| m.file_type().is_symlink())
                    {
                        let mut s = UbiquitousItemState::missing();
                        s.exists = true;
                        s.is_symlink = true;
                        return Ok(s);
                    }
                    (ph_path, ph_meta, true)
                } else {
                    return Ok(UbiquitousItemState::missing());
                }
            }
            Err(e) => return Err(sanitize_io_error(&e)),
        };

        let fs_dataless = is_placeholder_file
            || fs_meta.as_ref().is_some_and(|m| {
                (m.st_flags() & SF_DATALESS) != 0 || (m.blocks() == 0 && m.len() > 0)
            });

        autoreleasepool(|_| {
            let url = url_from_path(&query_path)?;
            // SAFETY: All `NSURL*Key` statics are immutable Foundation constants.
            let keys: Vec<&NSURLResourceKey> = unsafe {
                vec![
                    NSURLIsRegularFileKey,
                    NSURLIsDirectoryKey,
                    NSURLIsSymbolicLinkKey,
                    NSURLFileSizeKey,
                    NSURLUbiquitousItemIsUploadedKey,
                    NSURLUbiquitousItemIsUploadingKey,
                    NSURLUbiquitousItemUploadingErrorKey,
                    NSURLUbiquitousItemDownloadingStatusKey,
                    NSURLUbiquitousItemIsDownloadingKey,
                    NSURLUbiquitousItemDownloadingErrorKey,
                    NSURLUbiquitousItemHasUnresolvedConflictsKey,
                ]
            };
            let key_array = NSArray::from_slice(&keys);
            let values = match url.resourceValuesForKeys_error(&key_array) {
                Ok(dict) => dict,
                Err(ns_err) => {
                    let (kind, label) = classify_ns_error(&ns_err);
                    return match kind {
                        IcloudTransferErrorKind::PermissionDenied => {
                            Err(IcloudError::PermissionDenied)
                        }
                        _ => Err(IcloudError::Io { code: label }),
                    };
                }
            };

            let get_bool = |key: &NSURLResourceKey| -> bool {
                values
                    .objectForKey(key)
                    .and_then(|obj| obj.downcast::<NSNumber>().ok())
                    .is_some_and(|num| num.boolValue())
            };
            let get_err = |key: &NSURLResourceKey| -> Option<(IcloudTransferErrorKind, String)> {
                values
                    .objectForKey(key)
                    .and_then(|obj| obj.downcast::<NSError>().ok())
                    .map(|err| classify_ns_error(&err))
            };

            let is_symlink = unsafe { get_bool(NSURLIsSymbolicLinkKey) };
            let is_regular_file = if is_placeholder_file {
                false
            } else {
                unsafe { get_bool(NSURLIsRegularFileKey) }
            };
            let is_directory = unsafe { get_bool(NSURLIsDirectoryKey) };
            let is_uploaded = unsafe { get_bool(NSURLUbiquitousItemIsUploadedKey) };
            let is_uploading = unsafe { get_bool(NSURLUbiquitousItemIsUploadingKey) };
            let uploading_error = unsafe { get_err(NSURLUbiquitousItemUploadingErrorKey) };
            let is_downloading = unsafe { get_bool(NSURLUbiquitousItemIsDownloadingKey) };
            let downloading_error = unsafe { get_err(NSURLUbiquitousItemDownloadingErrorKey) };
            let has_unresolved_conflicts =
                unsafe { get_bool(NSURLUbiquitousItemHasUnresolvedConflictsKey) };

            let download_status = if fs_dataless {
                DownloadAvailability::NotDownloaded
            } else {
                let raw_status = unsafe { values.objectForKey(NSURLUbiquitousItemDownloadingStatusKey) }
                    .and_then(|obj| obj.downcast::<NSString>().ok());
                match raw_status {
                    Some(s) => {
                        let s_str = s.to_string();
                        let cur = unsafe { NSURLUbiquitousItemDownloadingStatusCurrent }.to_string();
                        let dl =
                            unsafe { NSURLUbiquitousItemDownloadingStatusDownloaded }.to_string();
                        let not_dl = unsafe { NSURLUbiquitousItemDownloadingStatusNotDownloaded }
                            .to_string();
                        if s_str == not_dl {
                            DownloadAvailability::NotDownloaded
                        } else if s_str == cur {
                            DownloadAvailability::Current
                        } else if s_str == dl {
                            DownloadAvailability::Downloaded
                        } else {
                            DownloadAvailability::NotDownloaded
                        }
                    }
                    None => DownloadAvailability::NotDownloaded,
                }
            };

            let file_size = unsafe { values.objectForKey(NSURLFileSizeKey) }
                .and_then(|obj| obj.downcast::<NSNumber>().ok())
                .map(|n| n.unsignedLongLongValue())
                .or_else(|| fs_meta.as_ref().map(|m| m.len()));
            let file_identity = if !is_placeholder_file && is_regular_file {
                fs_meta.as_ref().map(file_identity_from_metadata)
            } else {
                None
            };

            Ok(UbiquitousItemState {
                exists: true,
                is_regular_file,
                is_directory,
                is_symlink,
                is_uploaded,
                is_uploading,
                uploading_error,
                download_status,
                is_downloading,
                downloading_error,
                has_unresolved_conflicts,
                file_size,
                file_identity,
            })
        })
    }

    fn start_downloading(&self, path: &Path) -> Result<(), IcloudError> {
        require_off_main()?;
        self.require_path_in_authorized_container(path, false)?;
        autoreleasepool(|_| {
            let target = if path.exists() {
                path.to_path_buf()
            } else if let Some(ph) = icloud_placeholder_path(path).filter(|p| p.exists()) {
                ph
            } else {
                path.to_path_buf()
            };
            let url = url_from_path(&target)?;
            let fm = NSFileManager::defaultManager();
            fm.startDownloadingUbiquitousItemAtURL_error(&url)
                .map_err(|ns_err| {
                    let (kind, code) = classify_ns_error(&ns_err);
                    match kind {
                        IcloudTransferErrorKind::QuotaExceeded => IcloudError::QuotaExceeded,
                        IcloudTransferErrorKind::Offline => IcloudError::Offline,
                        IcloudTransferErrorKind::LowDiskSpace => IcloudError::LowDiskSpace,
                        IcloudTransferErrorKind::PermissionDenied => IcloudError::PermissionDenied,
                        IcloudTransferErrorKind::Cancelled => IcloudError::Cancelled,
                        _ => IcloudError::Io { code },
                    }
                })
        })
    }

    fn coordinate_read(
        &self,
        path: &Path,
        without_changes: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError> {
        self.require_path_in_authorized_container(path, false)?;
        self.coordinate_read_raw(path, without_changes, accessor)
    }

    fn coordinate_write(
        &self,
        path: &Path,
        for_deleting: bool,
        accessor: &mut dyn FnMut(&Path) -> Result<(), IcloudError>,
    ) -> Result<(), IcloudError> {
        self.require_path_in_authorized_container(path, true)?;
        self.coordinate_write_raw(path, for_deleting, accessor)
    }

    fn list_tree(
        &self,
        container_root: &Path,
        dir_path: &Path,
    ) -> Result<ListingResult, IcloudError> {
        require_off_main()?;
        let authorized = self.require_authorized_container()?;
        if container_root != authorized.root || !dir_path.starts_with(&authorized.root) {
            return Err(IcloudError::PathAliasingRejected);
        }
        // Sample the active per-query readiness flag BEFORE walking so a query
        // finishing mid-walk cannot retroactively validate pre-gather entries,
        // and verify the active flag was not swapped (re-resolved/restarted)
        // during the walk.
        let gathering_flag_at_start = self.current_gathering_flag();
        let gathered_before_walk = gathering_flag_at_start.load(Ordering::Acquire);
        let mut entries = Vec::new();
        let mut had_error = false;
        walk_tree_no_symlinks(container_root, dir_path, &mut entries, &mut had_error);
        let same_query_instance =
            Arc::ptr_eq(&gathering_flag_at_start, &self.current_gathering_flag());
        // Separate directory enumeration completeness from individual object
        // placeholder readiness: `listing_complete` proves initial metadata
        // gathering was already finished at the start of the walk, the active
        // query instance did not change mid-walk, and recursive enumeration
        // encountered zero I/O errors. Native pruning always stays disabled.
        let listing_complete = gathered_before_walk && same_query_instance && !had_error;
        Ok(ListingResult {
            entries,
            listing_complete,
            authoritative_for_pruning: false,
        })
    }

    fn available_disk_bytes(&self, path: &Path) -> Result<Option<u64>, IcloudError> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let probe = existing_ancestor(path).unwrap_or_else(|| PathBuf::from("/"));
        let Ok(cpath) = CString::new(probe.as_os_str().as_bytes()) else {
            return Ok(None);
        };
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `cpath` is NUL-terminated and `stat` is a valid stack buffer.
        let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) };
        if rc != 0 {
            return Ok(None);
        }
        let avail = u64::from(stat.f_bavail).saturating_mul(stat.f_frsize);
        Ok(Some(avail))
    }

    fn start_observers(
        &self,
        container_root: &Path,
        on_account_change: Arc<dyn Fn() + Send + Sync>,
        on_remote_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn IcloudObserverHandle>, IcloudError> {
        require_off_main()?;
        let authorized = self.require_authorized_container()?;
        if container_root != authorized.root {
            return Err(IcloudError::PathAliasingRejected);
        }
        let fresh_gathering_flag = self.reset_gathering_flag();
        let handle = MacOsObserverHandle::spawn_notification_loop(
            true,
            None,
            on_account_change,
            Some(on_remote_change),
            fresh_gathering_flag,
        )?;
        Ok(Box::new(handle))
    }

    fn ensure_metadata_gathered(
        &self,
        container_root: &Path,
        cancel: &AtomicBool,
        timeout: Duration,
    ) -> Result<(), IcloudError> {
        require_off_main()?;
        let authorized = self.require_authorized_container()?;
        if container_root != authorized.root {
            return Err(IcloudError::PathAliasingRejected);
        }
        if cancel.load(Ordering::Acquire) {
            return Err(IcloudError::Cancelled);
        }
        if self.metadata_gathering_finished() {
            return Ok(());
        }

        let gathering_flag = self.reset_gathering_flag();
        let gathered_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let sig_for_cb = Arc::clone(&gathered_signal);
        let flag_for_cb = Arc::clone(&gathering_flag);
        let handle = MacOsObserverHandle::spawn_notification_loop(
            true,
            None,
            Arc::new(|| {}),
            Some(Arc::new(move || {
                if flag_for_cb.load(Ordering::Acquire) {
                    let (l, c) = &*sig_for_cb;
                    *l.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    c.notify_all();
                }
            })),
            Arc::clone(&gathering_flag),
        )?;

        let deadline = Instant::now() + timeout;
        let result = loop {
            if cancel.load(Ordering::Acquire) {
                break Err(IcloudError::Cancelled);
            }
            if gathering_flag.load(Ordering::Acquire) {
                break Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                // Leave gathering_flag = false so `list_tree` reports
                // `listing_complete = false` instead of inferring empty!
                break Ok(());
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            let (l, c) = &*gathered_signal;
            let guard = l.lock().unwrap_or_else(|e| e.into_inner());
            if *guard {
                break Ok(());
            }
            let _ = c.wait_timeout(guard, wait);
        };

        let _ = handle.stop_bounded(Duration::from_secs(2));
        result
    }
}

fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = path;
    loop {
        if cur.exists() {
            return Some(cur.to_path_buf());
        }
        cur = cur.parent()?;
    }
}

pub(crate) fn walk_tree_no_symlinks(
    container_root: &Path,
    dir_path: &Path,
    out: &mut Vec<ListedContainerEntry>,
    had_error: &mut bool,
) {
    let read_dir = match fs::read_dir(dir_path) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            *had_error = true;
            return;
        }
    };

    for entry_res in read_dir {
        let Ok(entry) = entry_res else {
            *had_error = true;
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            *had_error = true;
            continue;
        };
        let Ok(rel) = path.strip_prefix(container_root) else {
            *had_error = true;
            continue;
        };
        let rel_str = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect::<Vec<_>>()
            .join("/");
        let is_symlink = meta.file_type().is_symlink();
        let is_directory = !is_symlink && meta.is_dir();
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        let is_placeholder = !is_directory
            && !is_symlink
            && (is_icloud_placeholder_name(&name_str)
                || (meta.st_flags() & SF_DATALESS) != 0
                || (meta.blocks() == 0 && meta.len() > 0));
        out.push(ListedContainerEntry {
            relative_path: rel_str,
            is_directory,
            is_symlink,
            is_placeholder,
        });
        if is_directory {
            walk_tree_no_symlinks(container_root, &path, out, had_error);
        }
    }
}

/// Non-ubiquity native macOS unit tests verifying ObjC `NSKeyedArchiver` /
/// `NSKeyedUnarchiver` / `isEqual:`, `NSFileCoordinator` short read/write
/// lifetimes, and `NSRunLoop` + `NSNotificationCenter` observer teardown
/// WITHOUT calling any real iCloud/ubiquity API!
#[cfg(test)]
mod tests {
    use super::*;
    use objc2_foundation::NSUUID;
    use tempfile::TempDir;

    #[test]
    fn native_objc_token_archive_unarchive_and_is_equal_round_trip() {
        let raw_a1 = NSString::from_str("synthetic-token-alpha");
        let raw_a2 = NSString::from_str("synthetic-token-alpha");
        let raw_b = NSString::from_str("synthetic-token-beta");

        let tok_a1 = MacOsAccountToken::from_objc_object(Retained::into_super(Retained::into_super(raw_a1)));
        let tok_a2 = MacOsAccountToken::from_objc_object(Retained::into_super(Retained::into_super(raw_a2)));
        let tok_b = MacOsAccountToken::from_objc_object(Retained::into_super(Retained::into_super(raw_b)));

        assert!(tok_a1.token_equals(&tok_a2));
        assert!(!tok_a1.token_equals(&tok_b));
        assert_eq!(format!("{tok_a1:?}"), "MacOsAccountToken(<redacted>)");

        let archived = tok_a1.archive_bytes().unwrap();
        let restored = MacOsAccountToken::unarchive(&archived).unwrap();
        assert!(restored.token_equals(&tok_a1));
        assert!(restored.token_equals(&tok_a2));
        assert!(!restored.token_equals(&tok_b));

        // Also verify NSUUID (a distinct NSCoding value class).
        let uuid_obj = NSUUID::new();
        let tok_u = MacOsAccountToken::from_objc_object(Retained::into_super(uuid_obj).into());
        let u_bytes = tok_u.archive_bytes().unwrap();
        let u_restored = MacOsAccountToken::unarchive(&u_bytes).unwrap();
        assert!(u_restored.token_equals(&tok_u));
        assert!(!u_restored.token_equals(&tok_a1));
    }

    #[test]
    fn native_file_coordinator_reads_and_writes_temp_files_off_main_thread() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("coord-test.json");
        let backend = Arc::new(MacOsIcloudBackend::new());
        let b = Arc::clone(&backend);
        let f = file.clone();

        // Spawn worker thread so `pthread_main_np() == 0` holds reliably.
        // Uses internal raw coordinator helpers without arming ubiquity access.
        std::thread::spawn(move || {
            b.coordinate_write_raw(&f, false, &mut |coord_path| {
                fs::write(coord_path, b"{\"ok\":true}").map_err(|e| sanitize_io_error(&e))
            })
            .unwrap();

            let mut read_back = Vec::new();
            b.coordinate_read_raw(&f, true, &mut |coord_path| {
                read_back = fs::read(coord_path).map_err(|e| sanitize_io_error(&e))?;
                Ok(())
            })
            .unwrap();
            assert_eq!(read_back, b"{\"ok\":true}");

            assert!(b.available_disk_bytes(&f).unwrap().unwrap_or(0) > 0);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn native_macos_cocoa_error_codes_distinguish_quota_4354_from_server_unavailable_4355() {
        autoreleasepool(|_| {
            let domain = NSString::from_str("NSCocoaErrorDomain");
            let quota_err = unsafe { NSError::errorWithDomain_code_userInfo(&domain, 4354, None) };
            let (quota_kind, _) = classify_ns_error(&quota_err);
            assert_eq!(quota_kind, IcloudTransferErrorKind::QuotaExceeded);

            let unavail_err =
                unsafe { NSError::errorWithDomain_code_userInfo(&domain, 4355, None) };
            let (unavail_kind, _) = classify_ns_error(&unavail_err);
            assert_eq!(unavail_kind, IcloudTransferErrorKind::Offline);
        });
    }

    #[test]
    fn native_macos_backend_refuses_unguarded_token_and_path_access_before_resolution() {
        let backend = Arc::new(MacOsIcloudBackend::new());
        let b = Arc::clone(&backend);
        std::thread::spawn(move || {
            assert_eq!(
                b.current_account_token().unwrap_err(),
                IcloudError::ConsentRequired
            );
            assert_eq!(
                b.item_state(Path::new("/tmp/not-authorized")).unwrap_err(),
                IcloudError::ConsentRequired
            );
            assert_eq!(
                b.list_tree(Path::new("/tmp"), Path::new("/tmp")).unwrap_err(),
                IcloudError::ConsentRequired
            );
            assert!(!is_signed_and_entitled_mac_app());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn native_run_loop_observer_receives_synthetic_notification_and_stops_cleanly() {
        let (tx, rx) = mpsc::sync_channel::<std::thread::ThreadId>(4);
        let notif_str = "com.wycstudios.quill.test.SyntheticRunLoopEvent";
        let gathered = Arc::new(AtomicBool::new(false));
        let handle = MacOsObserverHandle::spawn_notification_loop(
            false,
            Some(notif_str.to_string()),
            Arc::new(move || {
                let _ = tx.try_send(std::thread::current().id());
            }),
            None,
            gathered,
        )
        .unwrap();

        let posting_thread = std::thread::current().id();
        autoreleasepool(|_| {
            let center = NSNotificationCenter::defaultCenter();
            let ns_name = NSString::from_str(notif_str);
            unsafe {
                center.postNotificationName_object(&ns_name, None);
            }
        });

        let delivered_thread = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("active run-loop observer must receive notification");
        assert_ne!(
            delivered_thread, posting_thread,
            "notification observer must deliver off the posting/main thread via NSOperationQueue"
        );

        handle.stop();
        // Verify notifications posted AFTER stop do NOT fire the callback!
        autoreleasepool(|_| {
            let center = NSNotificationCenter::defaultCenter();
            let ns_name = NSString::from_str(notif_str);
            unsafe {
                center.postNotificationName_object(&ns_name, None);
            }
        });
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    }

    #[test]
    fn native_macos_backend_refuses_dev_and_unbundled_container_resolution() {
        let backend = Arc::new(MacOsIcloudBackend::new());
        let consent =
            IcloudConsent::for_provider_managed_sync(crate::sync::format::PROVIDER_MANAGED_DISCLOSURE_ID)
                .unwrap();

        let b1 = Arc::clone(&backend);
        let c1 = consent.clone();
        let dev_res = std::thread::spawn(move || {
            b1.resolve_container_root(true, &c1, Duration::from_secs(1))
        })
        .join()
        .unwrap();
        assert_eq!(dev_res, Err(IcloudError::RefusedInDev));

        let b2 = Arc::clone(&backend);
        let c2 = consent.clone();
        let unbundled_res = std::thread::spawn(move || {
            b2.resolve_container_root(false, &c2, Duration::from_secs(1))
        })
        .join()
        .unwrap();
        assert_eq!(unbundled_res, Err(IcloudError::RefusedUnbundled));
    }

    #[test]
    fn native_macos_read_only_authorization_refuses_writes_and_list_tree_separates_placeholders() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        let docs = root.join("Documents");
        let blobs = docs.join("v2").join("libraries").join("lib-ro").join("blobs");
        fs::create_dir_all(&blobs).unwrap();
        let file_path = docs.join("sample.txt");
        fs::write(&file_path, b"hello-ro").unwrap();
        fs::write(blobs.join(".old-blob.icloud"), b"placeholder").unwrap();

        let backend = Arc::new(MacOsIcloudBackend::new());
        *backend.authorized_container.lock().unwrap() = Some(AuthorizedContainer {
            root: root.clone(),
            allow_writes: false,
        });

        let b = Arc::clone(&backend);
        let f_read = file_path.clone();
        let f_write = file_path.clone();
        let r_clone = root.clone();
        let missing_dir = docs.join("v2").join("libraries").join("lib-missing");
        std::thread::spawn(move || {
            // Read-only authorization allows coordinated reads, NEVER writes!
            let mut saw_bytes = Vec::new();
            b.coordinate_read(&f_read, true, &mut |p| {
                saw_bytes = fs::read(p).unwrap();
                Ok(())
            })
            .unwrap();
            assert_eq!(saw_bytes, b"hello-ro");
            assert_eq!(
                b.coordinate_write(&f_write, false, &mut |_| Ok(())),
                Err(IcloudError::ConsentRequired)
            );
            assert_eq!(
                b.coordinate_write(&f_write, true, &mut |_| Ok(())),
                Err(IcloudError::ConsentRequired)
            );

            // Pre-gather absence reports `listing_complete = false`.
            let pre_gather = b.list_tree(&r_clone, &missing_dir).unwrap();
            assert!(!pre_gather.listing_complete);
            assert!(!pre_gather.authoritative_for_pruning);

            // Post-gather listing marks placeholder entries individually without
            // failing directory enumeration (`listing_complete == true`), while
            // keeping native pruning disabled (`authoritative_for_pruning == false`).
            let first_query_flag = b.current_gathering_flag();
            first_query_flag.store(true, Ordering::Release);
            let post_gather = b.list_tree(&r_clone, &docs).unwrap();
            assert!(post_gather.listing_complete);
            assert!(!post_gather.authoritative_for_pruning);
            assert!(post_gather
                .entries
                .iter()
                .any(|e| e.relative_path.ends_with(".old-blob.icloud") && e.is_placeholder));

            // Re-resolution / new observer start installs a fresh per-query
            // readiness flag: stale callbacks flipping the old flag NEVER mark
            // the new session gathered, and `list_tree` returns incomplete
            // until the new query's own flag becomes true!
            let second_query_flag = b.reset_gathering_flag();
            first_query_flag.store(true, Ordering::Release);
            assert!(!b.metadata_gathering_finished());
            assert!(!b.list_tree(&r_clone, &missing_dir).unwrap().listing_complete);
            second_query_flag.store(true, Ordering::Release);
            assert!(b.metadata_gathering_finished());
            assert!(b.list_tree(&r_clone, &docs).unwrap().listing_complete);
        })
        .join()
        .unwrap();
    }

    fn parse_xml_plist_dict(xml: &str) -> Retained<NSDictionary<AnyObject, AnyObject>> {
        let ns_data = NSData::with_bytes(xml.as_bytes());
        let data_ptr = (&*ns_data as *const NSData).cast::<std::ffi::c_void>();
        let mut cf_err: *const std::ffi::c_void = std::ptr::null();
        let plist_ptr = unsafe {
            CFPropertyListCreateWithData(
                std::ptr::null(),
                data_ptr,
                0,
                std::ptr::null_mut(),
                &mut cf_err,
            )
        };
        let _err_guard = CfGuard(cf_err);
        assert!(!plist_ptr.is_null(), "test plist should parse");
        assert_eq!(unsafe { CFGetTypeID(plist_ptr) }, unsafe {
            CFDictionaryGetTypeID()
        });
        unsafe { Retained::from_raw(plist_ptr as *mut NSDictionary<AnyObject, AnyObject>) }
            .expect("retained dictionary")
    }

    #[test]
    fn signed_entitlements_validator_enforces_exact_test_scope_and_rejects_production_leak() {
        let valid_test = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>com.apple.application-identifier</key><string>49B2V2W538.com.wycstudios.quill.test</string>
  <key>com.apple.developer.team-identifier</key><string>49B2V2W538</string>
  <key>com.apple.developer.icloud-services</key><array><string>CloudDocuments</string></array>
  <key>com.apple.developer.icloud-container-identifiers</key><array><string>iCloud.com.wycstudios.quill.test</string></array>
  <key>com.apple.developer.ubiquity-container-identifiers</key><array><string>iCloud.com.wycstudios.quill.test</string></array>
  <key>com.apple.developer.icloud-container-environment</key><string>Production</string>
  <key>com.apple.security.cs.allow-jit</key><true/>
</dict></plist>"#;
        let dict = parse_xml_plist_dict(valid_test);
        assert!(validate_signed_entitlements_dict(
            &dict,
            SYNC_TEST_IDENTIFIER,
            APPLE_TEAM_ID,
            SYNC_TEST_ICLOUD_CONTAINER_ID
        )
        .is_ok());
        // Production policy must reject test entitlements and test policy must reject prod entitlements.
        assert_eq!(
            validate_signed_entitlements_dict(
                &dict,
                PROD_IDENTIFIER,
                APPLE_TEAM_ID,
                PROD_ICLOUD_CONTAINER_ID
            ),
            Err("entitlement_app_id_mismatch")
        );

        let with_prod_container = valid_test.replace(
            "<string>iCloud.com.wycstudios.quill.test</string></array>",
            "<string>iCloud.com.wycstudios.quill.test</string><string>iCloud.com.wycstudios.quill</string></array>",
        );
        assert_eq!(
            validate_signed_entitlements_dict(
                &parse_xml_plist_dict(&with_prod_container),
                SYNC_TEST_IDENTIFIER,
                APPLE_TEAM_ID,
                SYNC_TEST_ICLOUD_CONTAINER_ID
            ),
            Err("entitlement_icloud_containers_mismatch")
        );

        let with_extra_restricted = valid_test.replace(
            "<key>com.apple.security.cs.allow-jit</key><true/>",
            "<key>com.apple.developer.ubiquity-kvstore-identifier</key><string>49B2V2W538.com.wycstudios.quill.test</string>",
        );
        assert_eq!(
            validate_signed_entitlements_dict(
                &parse_xml_plist_dict(&with_extra_restricted),
                SYNC_TEST_IDENTIFIER,
                APPLE_TEAM_ID,
                SYNC_TEST_ICLOUD_CONTAINER_ID
            ),
            Err("entitlement_unexpected_restricted_keys")
        );

        let wrong_env = valid_test.replace("<string>Production</string>", "<string>Development</string>");
        assert_eq!(
            validate_signed_entitlements_dict(
                &parse_xml_plist_dict(&wrong_env),
                SYNC_TEST_IDENTIFIER,
                APPLE_TEAM_ID,
                SYNC_TEST_ICLOUD_CONTAINER_ID
            ),
            Err("entitlement_icloud_environment_mismatch")
        );
    }

    #[test]
    fn provisioning_profile_validator_accepts_exact_test_profile_and_rejects_mismatches() {
        let now_2026 = 1_798_450_000.0;
        let valid_profile = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>ExpirationDate</key><date>2028-01-01T00:00:00Z</date>
  <key>Platform</key><array><string>OSX</string></array>
  <key>DeveloperCertificates</key><array><data>AQID</data></array>
  <key>Entitlements</key><dict>
    <key>com.apple.application-identifier</key><string>49B2V2W538.com.wycstudios.quill.test</string>
    <key>com.apple.developer.team-identifier</key><string>49B2V2W538</string>
    <key>com.apple.developer.icloud-services</key><string>*</string>
    <key>com.apple.developer.icloud-container-identifiers</key><array><string>iCloud.com.wycstudios.quill.test</string></array>
    <key>com.apple.developer.ubiquity-container-identifiers</key><array><string>iCloud.com.wycstudios.quill.test</string></array>
    <key>com.apple.developer.icloud-container-environment</key><string>Production</string>
  </dict>
</dict></plist>"#;

        assert!(validate_provisioning_profile_plist_bytes(
            valid_profile.as_bytes(),
            SYNC_TEST_IDENTIFIER,
            APPLE_TEAM_ID,
            SYNC_TEST_ICLOUD_CONTAINER_ID,
            now_2026
        )
        .is_ok());

        // Production profile must fail test validation.
        let prod_profile = valid_profile
            .replace("com.wycstudios.quill.test", "com.wycstudios.quill");
        assert_eq!(
            validate_provisioning_profile_plist_bytes(
                prod_profile.as_bytes(),
                SYNC_TEST_IDENTIFIER,
                APPLE_TEAM_ID,
                SYNC_TEST_ICLOUD_CONTAINER_ID,
                now_2026
            ),
            Err("profile_app_id_mismatch")
        );

        // Expired profile must fail.
        let expired = valid_profile.replace("2028-01-01T00:00:00Z", "2020-01-01T00:00:00Z");
        assert_eq!(
            validate_provisioning_profile_plist_bytes(
                expired.as_bytes(),
                SYNC_TEST_IDENTIFIER,
                APPLE_TEAM_ID,
                SYNC_TEST_ICLOUD_CONTAINER_ID,
                now_2026
            ),
            Err("profile_expired")
        );

        // Wildcard container must fail.
        let wildcard = valid_profile.replace(
            "<string>iCloud.com.wycstudios.quill.test</string>",
            "<string>*</string>",
        );
        assert_eq!(
            validate_provisioning_profile_plist_bytes(
                wildcard.as_bytes(),
                SYNC_TEST_IDENTIFIER,
                APPLE_TEAM_ID,
                SYNC_TEST_ICLOUD_CONTAINER_ID,
                now_2026
            ),
            Err("profile_icloud_containers_mismatch")
        );

        // Extra production container alongside test container must fail.
        let dual_container = valid_profile.replace(
            "<string>iCloud.com.wycstudios.quill.test</string></array>",
            "<string>iCloud.com.wycstudios.quill.test</string><string>iCloud.com.wycstudios.quill</string></array>",
        );
        assert_eq!(
            validate_provisioning_profile_plist_bytes(
                dual_container.as_bytes(),
                SYNC_TEST_IDENTIFIER,
                APPLE_TEAM_ID,
                SYNC_TEST_ICLOUD_CONTAINER_ID,
                now_2026
            ),
            Err("profile_icloud_containers_mismatch")
        );

        // Non-OSX profile must fail.
        let ios_only = valid_profile.replace("<string>OSX</string>", "<string>iOS</string>");
        assert_eq!(
            validate_provisioning_profile_plist_bytes(
                ios_only.as_bytes(),
                SYNC_TEST_IDENTIFIER,
                APPLE_TEAM_ID,
                SYNC_TEST_ICLOUD_CONTAINER_ID,
                now_2026
            ),
            Err("profile_platform_not_osx")
        );

        // Non-dictionary plist (e.g. plain string) and malformed XML plist must both fail.
        assert_eq!(
            validate_provisioning_profile_plist_bytes(
                b"not-a-plist",
                SYNC_TEST_IDENTIFIER,
                APPLE_TEAM_ID,
                SYNC_TEST_ICLOUD_CONTAINER_ID,
                now_2026
            ),
            Err("profile_plist_not_dict")
        );
        assert_eq!(
            validate_provisioning_profile_plist_bytes(
                b"<?xml version=\"1.0\"?><plist><broken",
                SYNC_TEST_IDENTIFIER,
                APPLE_TEAM_ID,
                SYNC_TEST_ICLOUD_CONTAINER_ID,
                now_2026
            ),
            Err("profile_plist_parse_failed")
        );
    }

    #[test]
    fn security_framework_code_info_keys_and_cms_decoder_fail_closed_on_bad_input() {
        autoreleasepool(|_| {
            let id_key: &NSString = unsafe { &*(kSecCodeInfoIdentifier as *const NSString) };
            let team_key: &NSString = unsafe { &*(kSecCodeInfoTeamIdentifier as *const NSString) };
            let ent_key: &NSString =
                unsafe { &*(kSecCodeInfoEntitlementsDict as *const NSString) };
            assert_eq!(id_key.to_string(), "identifier");
            assert_eq!(team_key.to_string(), "teamid");
            assert_eq!(ent_key.to_string(), "entitlements-dict");
        });

        assert_eq!(decode_cms_content(b""), Err("profile_empty"));
        assert!(decode_cms_content(b"not-valid-cms-bytes").is_err());
    }

    #[test]
    fn nightly_short_version_validator_accepts_strict_nightly_and_rejects_stable_rc_and_malformed() {
        assert!(is_valid_nightly_short_version("2.0.0-nightly.202612290830"));
        assert!(is_valid_nightly_short_version("2.1.14-nightly.202701012359"));

        for rejected in [
            "",
            "2.0.0",
            "2.0.0-rc.1",
            "2.0.0-beta.1",
            "2.0.0-nightly",
            "2.0.0-nightly.",
            "2.0.0-nightly.20261229",
            "2.0.0-nightly.2026122908301",
            "2.0.0-nightly.20261229083a",
            "2.0-nightly.202612290830",
            "v2.0.0-nightly.202612290830",
            "2.0.0-rc.1-nightly.202612290830",
            "2.0.0-nightly.202612290830-extra",
        ] {
            assert!(
                !is_valid_nightly_short_version(rejected),
                "expected {rejected:?} to be rejected as a nightly version"
            );
        }
    }

    #[test]
    fn nightly_info_dict_validator_enforces_signed_bundle_short_version() {
        fn parse_info_dict(xml: &str) -> Retained<NSDictionary<NSString, AnyObject>> {
            let ns_data = NSData::with_bytes(xml.as_bytes());
            let data_ptr = (&*ns_data as *const NSData).cast::<std::ffi::c_void>();
            let mut cf_err: *const std::ffi::c_void = std::ptr::null();
            let plist_ptr = unsafe {
                CFPropertyListCreateWithData(
                    std::ptr::null(),
                    data_ptr,
                    0,
                    std::ptr::null_mut(),
                    &mut cf_err,
                )
            };
            let _err_guard = CfGuard(cf_err);
            assert!(!plist_ptr.is_null());
            unsafe { Retained::from_raw(plist_ptr as *mut NSDictionary<NSString, AnyObject>) }
                .expect("retained info dict")
        }

        let nightly_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleShortVersionString</key><string>2.0.0-nightly.202612290830</string>
</dict></plist>"#;
        assert!(validate_nightly_info_dict(&parse_info_dict(nightly_plist)).is_ok());

        let stable_plist = nightly_plist.replace("2.0.0-nightly.202612290830", "2.0.0");
        assert_eq!(
            validate_nightly_info_dict(&parse_info_dict(&stable_plist)),
            Err("nightly_version_mismatch")
        );

        let rc_plist = nightly_plist.replace("2.0.0-nightly.202612290830", "2.0.0-rc.1");
        assert_eq!(
            validate_nightly_info_dict(&parse_info_dict(&rc_plist)),
            Err("nightly_version_mismatch")
        );

        let missing_plist = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict/></plist>"#;
        assert_eq!(
            validate_nightly_info_dict(&parse_info_dict(missing_plist)),
            Err("nightly_version_missing")
        );

        let non_string_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleShortVersionString</key><integer>200</integer>
</dict></plist>"#;
        assert_eq!(
            validate_nightly_info_dict(&parse_info_dict(non_string_plist)),
            Err("nightly_version_missing")
        );
    }

    #[test]
    fn signed_entitlements_and_profile_validators_enforce_standard_nightly_production_identity() {
        let now_2026 = 1_798_450_000.0;
        let valid_prod_ent = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>com.apple.application-identifier</key><string>49B2V2W538.com.wycstudios.quill</string>
  <key>com.apple.developer.team-identifier</key><string>49B2V2W538</string>
  <key>com.apple.developer.icloud-services</key><array><string>CloudDocuments</string></array>
  <key>com.apple.developer.icloud-container-identifiers</key><array><string>iCloud.com.wycstudios.quill</string></array>
  <key>com.apple.developer.ubiquity-container-identifiers</key><array><string>iCloud.com.wycstudios.quill</string></array>
  <key>com.apple.developer.icloud-container-environment</key><string>Production</string>
  <key>com.apple.security.cs.allow-jit</key><true/>
</dict></plist>"#;

        assert!(validate_signed_entitlements_dict(
            &parse_xml_plist_dict(valid_prod_ent),
            PROD_IDENTIFIER,
            APPLE_TEAM_ID,
            PROD_ICLOUD_CONTAINER_ID
        )
        .is_ok());

        // Test container in production/nightly entitlements must be rejected.
        let test_container_ent = valid_prod_ent.replace(
            "iCloud.com.wycstudios.quill",
            "iCloud.com.wycstudios.quill.test",
        );
        assert_eq!(
            validate_signed_entitlements_dict(
                &parse_xml_plist_dict(&test_container_ent),
                PROD_IDENTIFIER,
                APPLE_TEAM_ID,
                PROD_ICLOUD_CONTAINER_ID
            ),
            Err("entitlement_icloud_containers_mismatch")
        );

        let valid_prod_profile = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>ExpirationDate</key><date>2028-01-01T00:00:00Z</date>
  <key>Platform</key><array><string>OSX</string></array>
  <key>DeveloperCertificates</key><array><data>AQID</data></array>
  <key>Entitlements</key><dict>
    <key>com.apple.application-identifier</key><string>49B2V2W538.com.wycstudios.quill</string>
    <key>com.apple.developer.team-identifier</key><string>49B2V2W538</string>
    <key>com.apple.developer.icloud-services</key><string>*</string>
    <key>com.apple.developer.icloud-container-identifiers</key><array><string>iCloud.com.wycstudios.quill</string></array>
    <key>com.apple.developer.ubiquity-container-identifiers</key><array><string>iCloud.com.wycstudios.quill</string></array>
    <key>com.apple.developer.icloud-container-environment</key><string>Production</string>
  </dict>
</dict></plist>"#;

        assert!(validate_provisioning_profile_plist_bytes(
            valid_prod_profile.as_bytes(),
            PROD_IDENTIFIER,
            APPLE_TEAM_ID,
            PROD_ICLOUD_CONTAINER_ID,
            now_2026
        )
        .is_ok());

        let sync_test_profile = valid_prod_profile
            .replace("com.wycstudios.quill", "com.wycstudios.quill.test");
        assert_eq!(
            validate_provisioning_profile_plist_bytes(
                sync_test_profile.as_bytes(),
                PROD_IDENTIFIER,
                APPLE_TEAM_ID,
                PROD_ICLOUD_CONTAINER_ID,
                now_2026
            ),
            Err("profile_app_id_mismatch")
        );
    }
}
