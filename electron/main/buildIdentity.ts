import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

declare const __QUILL_APP_VARIANT__: string | undefined;
declare const __QUILL_EXPECTED_PRODUCT_NAME__: string | undefined;
declare const __QUILL_EXPECTED_BUNDLE_ID__: string | undefined;
declare const __QUILL_EXPECTED_ICLOUD_CONTAINER_ID__: string | undefined;
declare const __QUILL_EXPECTED_TEAM_ID__: string | undefined;

export type AppBuildVariant = "standard" | "macos_nightly_icloud" | "macos_sync_test";

export interface AppBuildIdentity {
  readonly variant: AppBuildVariant;
  readonly isSyncTestApp: boolean;
  readonly isNightlyIcloud: boolean;
  readonly productName: string;
  readonly bundleId: string;
  readonly devBundleId: string;
  readonly icloudContainerId: string;
  readonly teamId: string;
  readonly applicationIdentifier: string;
}

export interface NativeBuildIdentity {
  variant: string;
  productName: string;
  bundleId: string;
  devBundleId: string;
  icloudContainerId: string;
  teamId: string;
  applicationIdentifier: string;
  isSyncTestApp: boolean;
  isNightlyIcloud: boolean;
}

export interface NativeHostVerification {
  ok: boolean;
  reason: string;
  bundleId: string;
  icloudContainerId: string;
}

export const PROD_BUNDLE_ID = "com.wycstudios.quill";
export const DEV_BUNDLE_ID = "com.wycstudios.quill-dev";
export const SYNC_TEST_BUNDLE_ID = "com.wycstudios.quill.test";
export const SYNC_TEST_DEV_BUNDLE_ID = "com.wycstudios.quill.test-dev";
export const PROD_ICLOUD_CONTAINER_ID = "iCloud.com.wycstudios.quill";
export const SYNC_TEST_ICLOUD_CONTAINER_ID = "iCloud.com.wycstudios.quill.test";
export const APPLE_TEAM_ID = "49B2V2W538";
export const PROD_PRODUCT_NAME = "Quill";
export const SYNC_TEST_PRODUCT_NAME = "Quill Sync Test";

export const STANDARD_BUILD_IDENTITY: AppBuildIdentity = Object.freeze({
  variant: "standard",
  isSyncTestApp: false,
  isNightlyIcloud: false,
  productName: PROD_PRODUCT_NAME,
  bundleId: PROD_BUNDLE_ID,
  devBundleId: DEV_BUNDLE_ID,
  icloudContainerId: PROD_ICLOUD_CONTAINER_ID,
  teamId: APPLE_TEAM_ID,
  applicationIdentifier: `${APPLE_TEAM_ID}.${PROD_BUNDLE_ID}`,
});

export const MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY: AppBuildIdentity = Object.freeze({
  variant: "macos_nightly_icloud",
  isSyncTestApp: false,
  isNightlyIcloud: true,
  productName: PROD_PRODUCT_NAME,
  bundleId: PROD_BUNDLE_ID,
  devBundleId: DEV_BUNDLE_ID,
  icloudContainerId: PROD_ICLOUD_CONTAINER_ID,
  teamId: APPLE_TEAM_ID,
  applicationIdentifier: `${APPLE_TEAM_ID}.${PROD_BUNDLE_ID}`,
});

export const MACOS_SYNC_TEST_BUILD_IDENTITY: AppBuildIdentity = Object.freeze({
  variant: "macos_sync_test",
  isSyncTestApp: true,
  isNightlyIcloud: false,
  productName: SYNC_TEST_PRODUCT_NAME,
  bundleId: SYNC_TEST_BUNDLE_ID,
  devBundleId: SYNC_TEST_DEV_BUNDLE_ID,
  icloudContainerId: SYNC_TEST_ICLOUD_CONTAINER_ID,
  teamId: APPLE_TEAM_ID,
  applicationIdentifier: `${APPLE_TEAM_ID}.${SYNC_TEST_BUNDLE_ID}`,
});

const COMPILED_VARIANT_TAG =
  typeof __QUILL_APP_VARIANT__ !== "undefined" ? __QUILL_APP_VARIANT__ : "standard";

export const COMPILED_MAIN_BUNDLE_MARKER =
  COMPILED_VARIANT_TAG === "macos_sync_test"
    ? "QUILL_MAIN_BUNDLE_V1:variant=macos_sync_test;bundle_id=com.wycstudios.quill.test"
    : COMPILED_VARIANT_TAG === "macos_nightly_icloud"
      ? "QUILL_MAIN_BUNDLE_V1:variant=macos_nightly_icloud;bundle_id=com.wycstudios.quill"
      : "QUILL_MAIN_BUNDLE_V1:variant=standard;bundle_id=com.wycstudios.quill";

function resolveCompiledBuildIdentity(): AppBuildIdentity {
  const variant = COMPILED_VARIANT_TAG;
  if (variant === "macos_sync_test") {
    const productName =
      typeof __QUILL_EXPECTED_PRODUCT_NAME__ !== "undefined"
        ? __QUILL_EXPECTED_PRODUCT_NAME__
        : SYNC_TEST_PRODUCT_NAME;
    const bundleId =
      typeof __QUILL_EXPECTED_BUNDLE_ID__ !== "undefined"
        ? __QUILL_EXPECTED_BUNDLE_ID__
        : SYNC_TEST_BUNDLE_ID;
    const icloudContainerId =
      typeof __QUILL_EXPECTED_ICLOUD_CONTAINER_ID__ !== "undefined"
        ? __QUILL_EXPECTED_ICLOUD_CONTAINER_ID__
        : SYNC_TEST_ICLOUD_CONTAINER_ID;
    const teamId =
      typeof __QUILL_EXPECTED_TEAM_ID__ !== "undefined"
        ? __QUILL_EXPECTED_TEAM_ID__
        : APPLE_TEAM_ID;
    if (
      productName !== SYNC_TEST_PRODUCT_NAME ||
      bundleId !== SYNC_TEST_BUNDLE_ID ||
      icloudContainerId !== SYNC_TEST_ICLOUD_CONTAINER_ID ||
      teamId !== APPLE_TEAM_ID
    ) {
      throw new Error("Inconsistent compile-time identity for macos_sync_test build");
    }
    return MACOS_SYNC_TEST_BUILD_IDENTITY;
  }
  if (variant === "macos_nightly_icloud") {
    const productName =
      typeof __QUILL_EXPECTED_PRODUCT_NAME__ !== "undefined"
        ? __QUILL_EXPECTED_PRODUCT_NAME__
        : PROD_PRODUCT_NAME;
    const bundleId =
      typeof __QUILL_EXPECTED_BUNDLE_ID__ !== "undefined"
        ? __QUILL_EXPECTED_BUNDLE_ID__
        : PROD_BUNDLE_ID;
    const icloudContainerId =
      typeof __QUILL_EXPECTED_ICLOUD_CONTAINER_ID__ !== "undefined"
        ? __QUILL_EXPECTED_ICLOUD_CONTAINER_ID__
        : PROD_ICLOUD_CONTAINER_ID;
    const teamId =
      typeof __QUILL_EXPECTED_TEAM_ID__ !== "undefined"
        ? __QUILL_EXPECTED_TEAM_ID__
        : APPLE_TEAM_ID;
    if (
      productName !== PROD_PRODUCT_NAME ||
      bundleId !== PROD_BUNDLE_ID ||
      icloudContainerId !== PROD_ICLOUD_CONTAINER_ID ||
      teamId !== APPLE_TEAM_ID
    ) {
      throw new Error("Inconsistent compile-time identity for macos_nightly_icloud build");
    }
    return MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY;
  }
  if (variant !== "standard") {
    throw new Error(`Unsupported compile-time Quill build variant: ${variant}`);
  }
  return STANDARD_BUILD_IDENTITY;
}

export const APP_BUILD_IDENTITY: AppBuildIdentity = resolveCompiledBuildIdentity();

export function resolveChromiumUserDataDirName(
  identity: AppBuildIdentity,
  isDev: boolean,
): string {
  if (identity.isSyncTestApp) {
    return `${SYNC_TEST_BUNDLE_ID}-chromium`;
  }
  return isDev ? "com.wycstudios.quill-chromium-dev" : "com.wycstudios.quill-chromium";
}

export function validateAddonBuildIdentity(
  expected: AppBuildIdentity,
  actual: NativeBuildIdentity,
): void {
  if (actual.variant !== expected.variant) {
    throw new Error(
      `Native addon build variant mismatch: expected ${expected.variant}, got ${actual.variant}`,
    );
  }
  if (actual.isSyncTestApp !== expected.isSyncTestApp) {
    throw new Error(
      `Native addon sync-test flag mismatch: expected ${String(expected.isSyncTestApp)}, got ${String(actual.isSyncTestApp)}`,
    );
  }
  if (Boolean(actual.isNightlyIcloud) !== expected.isNightlyIcloud) {
    throw new Error(
      `Native addon nightly-icloud flag mismatch: expected ${String(expected.isNightlyIcloud)}, got ${String(actual.isNightlyIcloud)}`,
    );
  }
  if (actual.productName !== expected.productName) {
    throw new Error(
      `Native addon productName mismatch: expected ${expected.productName}, got ${actual.productName}`,
    );
  }
  if (actual.bundleId !== expected.bundleId) {
    throw new Error(
      `Native addon bundleId mismatch: expected ${expected.bundleId}, got ${actual.bundleId}`,
    );
  }
  if (actual.icloudContainerId !== expected.icloudContainerId) {
    throw new Error(
      `Native addon iCloud container mismatch: expected ${expected.icloudContainerId}, got ${actual.icloudContainerId}`,
    );
  }
  if (actual.teamId !== expected.teamId) {
    throw new Error(
      `Native addon teamId mismatch: expected ${expected.teamId}, got ${actual.teamId}`,
    );
  }
  if (
    expected.isSyncTestApp &&
    (actual.bundleId === PROD_BUNDLE_ID || actual.icloudContainerId === PROD_ICLOUD_CONTAINER_ID)
  ) {
    throw new Error("Quill Sync Test refused production native identity");
  }
  if (
    !expected.isSyncTestApp &&
    (actual.bundleId === SYNC_TEST_BUNDLE_ID ||
      actual.icloudContainerId === SYNC_TEST_ICLOUD_CONTAINER_ID)
  ) {
    throw new Error("Standard/Nightly Quill refused sync-test native identity");
  }
}

export function resolveMacBundleInfoPlistPath(execPath: string): string | null {
  if (!execPath) return null;
  let dir = path.posix.dirname(execPath);
  while (dir && dir !== path.posix.dirname(dir)) {
    if (path.posix.basename(dir).endsWith(".app")) {
      return path.posix.join(dir, "Contents", "Info.plist");
    }
    dir = path.posix.dirname(dir);
  }
  return null;
}

export function readMacBundleIdentifierFromExecPath(execPath: string): string | null {
  const plistPath = resolveMacBundleInfoPlistPath(execPath);
  if (!plistPath || !fs.existsSync(plistPath)) {
    return null;
  }
  try {
    const raw = execFileSync(
      "/usr/bin/plutil",
      ["-extract", "CFBundleIdentifier", "raw", "-o", "-", plistPath],
      { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] },
    ).trim();
    return raw.length > 0 ? raw : null;
  } catch {
    return null;
  }
}

function canonicalizePreservingTail(targetPath: string): string {
  const missingParts: string[] = [];
  let cur = path.resolve(targetPath);
  while (!fs.existsSync(cur)) {
    const parent = path.dirname(cur);
    if (parent === cur) break;
    missingParts.unshift(path.basename(cur));
    cur = parent;
  }
  const base = fs.existsSync(cur) ? fs.realpathSync(cur) : cur;
  return path.join(base, ...missingParts);
}

function hasForbiddenSyncTestPathSegment(targetPath: string): boolean {
  const candidates = [path.resolve(targetPath), canonicalizePreservingTail(targetPath)];
  for (const normalized of candidates) {
    const parts = normalized.split(path.sep).filter(Boolean);
    if (
      parts.some(
        (part) =>
          part.toLowerCase() === "mobile documents" ||
          part === PROD_BUNDLE_ID ||
          part === DEV_BUNDLE_ID ||
          part === PROD_ICLOUD_CONTAINER_ID ||
          part === "iCloud~com~wycstudios~quill",
      )
    ) {
      return true;
    }
  }
  return false;
}

function rejectSymlinkIfPresent(targetPath: string, label: string): void {
  let stat: fs.Stats;
  try {
    stat = fs.lstatSync(targetPath);
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === "ENOENT") {
      return;
    }
    throw new Error(`Quill Sync Test failed to inspect ${label}`);
  }
  if (stat.isSymbolicLink()) {
    throw new Error(`Quill Sync Test refused symlinked ${label}`);
  }
}

export interface ValidateNightlyIcloudHostInput {
  identity: AppBuildIdentity;
  isPackaged: boolean;
  platform: NodeJS.Platform;
  appName: string;
  bundleIdentifier: string | null;
}

/**
 * Fail closed before creating `userData`, logs, or opening SQLite whenever a
 * `macos_nightly_icloud` build runs on non-macOS, in unpackaged/dev mode, or
 * inside a bundle whose product name or bundle ID does not match standard Quill.
 * Signature, entitlement, provisioning profile, and `-nightly.` version checks
 * are enforced natively in `quill-core` so unsigned/mis-entitled bundles remain
 * strictly local-only without losing access to local reading.
 */
export function validateNightlyIcloudHostEnvironment(
  input: ValidateNightlyIcloudHostInput,
): void {
  if (!input.identity.isNightlyIcloud) {
    return;
  }
  if (input.platform !== "darwin") {
    throw new Error("Quill Mac Nightly iCloud build is supported on macOS only");
  }
  if (!input.isPackaged) {
    throw new Error("Quill Mac Nightly iCloud build refuses development/unpackaged execution");
  }
  if (input.appName !== PROD_PRODUCT_NAME) {
    throw new Error(
      `Quill Mac Nightly iCloud product name mismatch: expected ${PROD_PRODUCT_NAME}, got ${input.appName}`,
    );
  }
  if (input.bundleIdentifier !== PROD_BUNDLE_ID) {
    throw new Error(
      `Quill Mac Nightly iCloud bundle identifier mismatch: expected ${PROD_BUNDLE_ID}, got ${input.bundleIdentifier ?? "missing"}`,
    );
  }
}

export interface ValidateSyncTestHostInput {
  identity: AppBuildIdentity;
  isPackaged: boolean;
  platform: NodeJS.Platform;
  appName: string;
  bundleIdentifier: string | null;
  appDataBaseDir: string;
  logDir: string;
  homeEnv?: string;
  cfFixedUserHomeEnv?: string;
  realAccountHomeDir?: string;
  signedHostVerification: NativeHostVerification;
}

/**
 * Fail closed before creating `userData`, logs, SQLite, or contacting iCloud
 * whenever `Quill Sync Test.app` sees a mismatched bundle, unsigned/mis-entitled
 * host, dev launch, non-macOS host, missing/split/real-account HOME or
 * CFFIXED_USER_HOME, symlinked storage/Chromium profile, or forbidden
 * production/iCloud path.
 */
export function validateSyncTestHostEnvironment(input: ValidateSyncTestHostInput): void {
  if (!input.identity.isSyncTestApp) {
    return;
  }
  if (input.platform !== "darwin") {
    throw new Error("Quill Sync Test is supported on macOS only");
  }
  if (!input.isPackaged) {
    throw new Error("Quill Sync Test refuses development/unpackaged execution");
  }
  if (input.appName !== SYNC_TEST_PRODUCT_NAME) {
    throw new Error(
      `Quill Sync Test product name mismatch: expected ${SYNC_TEST_PRODUCT_NAME}, got ${input.appName}`,
    );
  }
  if (input.bundleIdentifier !== SYNC_TEST_BUNDLE_ID) {
    throw new Error(
      `Quill Sync Test bundle identifier mismatch: expected ${SYNC_TEST_BUNDLE_ID}, got ${input.bundleIdentifier ?? "missing"}`,
    );
  }
  if (
    !input.signedHostVerification.ok ||
    input.signedHostVerification.bundleId !== SYNC_TEST_BUNDLE_ID ||
    input.signedHostVerification.icloudContainerId !== SYNC_TEST_ICLOUD_CONTAINER_ID
  ) {
    throw new Error(
      `Quill Sync Test failed signed host verification: ${input.signedHostVerification.reason}`,
    );
  }

  const trimmedHome = input.homeEnv?.trim() ?? "";
  const trimmedCfHome = input.cfFixedUserHomeEnv?.trim() ?? "";
  if (!trimmedHome || !trimmedCfHome) {
    throw new Error(
      "Quill Sync Test requires both HOME and CFFIXED_USER_HOME set to an isolated disposable directory",
    );
  }
  if (!path.isAbsolute(trimmedHome) || !path.isAbsolute(trimmedCfHome)) {
    throw new Error("Quill Sync Test requires absolute HOME and CFFIXED_USER_HOME paths");
  }

  const canonicalHome = canonicalizePreservingTail(trimmedHome);
  const canonicalCfHome = canonicalizePreservingTail(trimmedCfHome);
  if (canonicalHome !== canonicalCfHome) {
    throw new Error("Quill Sync Test refused launch with mismatched HOME and CFFIXED_USER_HOME");
  }

  const realHomeRaw = input.realAccountHomeDir ?? os.userInfo().homedir;
  if (realHomeRaw) {
    const canonicalRealHome = canonicalizePreservingTail(realHomeRaw);
    if (canonicalHome === canonicalRealHome) {
      throw new Error(
        "Quill Sync Test refused real macOS account home; set HOME and CFFIXED_USER_HOME to an isolated disposable directory",
      );
    }
  }

  if (
    hasForbiddenSyncTestPathSegment(trimmedHome) ||
    hasForbiddenSyncTestPathSegment(trimmedCfHome) ||
    hasForbiddenSyncTestPathSegment(input.appDataBaseDir) ||
    hasForbiddenSyncTestPathSegment(input.logDir)
  ) {
    throw new Error("Quill Sync Test refused production or Mobile Documents path");
  }

  const expectedAppData = path.join(canonicalHome, "Library", "Application Support");
  const expectedLogDir = path.join(canonicalHome, "Library", "Logs", SYNC_TEST_BUNDLE_ID);
  const resolvedAppData = canonicalizePreservingTail(input.appDataBaseDir);
  const resolvedLogDir = canonicalizePreservingTail(input.logDir);

  if (resolvedAppData !== expectedAppData) {
    throw new Error(
      "Quill Sync Test refused appData path outside isolated HOME/CFFIXED_USER_HOME",
    );
  }
  if (resolvedLogDir !== expectedLogDir) {
    throw new Error(
      "Quill Sync Test refused log directory outside isolated HOME/CFFIXED_USER_HOME",
    );
  }

  // Reject symlinks on the isolated Library/storage/Chromium directory chain
  // so SingletonLock, caches, DB, secrets, or books cannot be redirected.
  const libraryDir = path.join(canonicalHome, "Library");
  const logsBaseDir = path.join(libraryDir, "Logs");
  const appDataDir = path.join(expectedAppData, SYNC_TEST_BUNDLE_ID);
  const chromiumDir = path.join(
    expectedAppData,
    resolveChromiumUserDataDirName(input.identity, false),
  );

  rejectSymlinkIfPresent(trimmedHome, "isolated home directory");
  rejectSymlinkIfPresent(libraryDir, "Library directory");
  rejectSymlinkIfPresent(expectedAppData, "Application Support directory");
  rejectSymlinkIfPresent(logsBaseDir, "Logs directory");
  rejectSymlinkIfPresent(expectedLogDir, "log directory");
  rejectSymlinkIfPresent(path.join(expectedLogDir, "quill.log"), "log file");
  rejectSymlinkIfPresent(chromiumDir, "Chromium userData directory");
  rejectSymlinkIfPresent(appDataDir, "app data directory");
  for (const entry of [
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
  ]) {
    rejectSymlinkIfPresent(path.join(appDataDir, entry), `storage entry ${entry}`);
  }
}
