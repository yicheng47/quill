import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import {
  APP_BUILD_IDENTITY,
  APPLE_TEAM_ID,
  COMPILED_MAIN_BUNDLE_MARKER,
  MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY,
  MACOS_SYNC_TEST_BUILD_IDENTITY,
  PROD_BUNDLE_ID,
  PROD_ICLOUD_CONTAINER_ID,
  PROD_PRODUCT_NAME,
  STANDARD_BUILD_IDENTITY,
  SYNC_TEST_BUNDLE_ID,
  SYNC_TEST_ICLOUD_CONTAINER_ID,
  SYNC_TEST_PRODUCT_NAME,
  resolveChromiumUserDataDirName,
  resolveMacBundleInfoPlistPath,
  validateAddonBuildIdentity,
  validateNightlyIcloudHostEnvironment,
  validateSyncTestHostEnvironment,
  type NativeBuildIdentity,
} from "./buildIdentity";

const tempDirs: string[] = [];

function makeTempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "quill-build-id-test-"));
  tempDirs.push(dir);
  return dir;
}

afterEach(() => {
  while (tempDirs.length > 0) {
    fs.rmSync(tempDirs.pop()!, { recursive: true, force: true });
  }
});

function nativeIdentityFrom(id: typeof STANDARD_BUILD_IDENTITY): NativeBuildIdentity {
  return {
    variant: id.variant,
    productName: id.productName,
    bundleId: id.bundleId,
    devBundleId: id.devBundleId,
    icloudContainerId: id.icloudContainerId,
    teamId: id.teamId,
    applicationIdentifier: id.applicationIdentifier,
    isSyncTestApp: id.isSyncTestApp,
    isNightlyIcloud: id.isNightlyIcloud,
  };
}

describe("buildIdentity", () => {
  it("defaults to standard Quill build identity and keeps Chromium userData directories strictly distinct", () => {
    expect(APP_BUILD_IDENTITY).toEqual(STANDARD_BUILD_IDENTITY);
    expect(COMPILED_MAIN_BUNDLE_MARKER).toBe(
      "QUILL_MAIN_BUNDLE_V1:variant=standard;bundle_id=com.wycstudios.quill",
    );
    expect(MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY).toEqual({
      variant: "macos_nightly_icloud",
      isSyncTestApp: false,
      isNightlyIcloud: true,
      productName: PROD_PRODUCT_NAME,
      bundleId: PROD_BUNDLE_ID,
      devBundleId: "com.wycstudios.quill-dev",
      icloudContainerId: PROD_ICLOUD_CONTAINER_ID,
      teamId: APPLE_TEAM_ID,
      applicationIdentifier: `${APPLE_TEAM_ID}.${PROD_BUNDLE_ID}`,
    });
    expect(resolveChromiumUserDataDirName(STANDARD_BUILD_IDENTITY, false)).toBe(
      "com.wycstudios.quill-chromium",
    );
    expect(resolveChromiumUserDataDirName(STANDARD_BUILD_IDENTITY, true)).toBe(
      "com.wycstudios.quill-chromium-dev",
    );
    expect(resolveChromiumUserDataDirName(MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY, false)).toBe(
      "com.wycstudios.quill-chromium",
    );
    expect(resolveChromiumUserDataDirName(MACOS_SYNC_TEST_BUILD_IDENTITY, false)).toBe(
      "com.wycstudios.quill.test-chromium",
    );
    expect(resolveChromiumUserDataDirName(MACOS_SYNC_TEST_BUILD_IDENTITY, true)).toBe(
      "com.wycstudios.quill.test-chromium",
    );
  });

  it("validates exact addon identity match and rejects cross-variant or production mismatches", () => {
    expect(() =>
      validateAddonBuildIdentity(
        STANDARD_BUILD_IDENTITY,
        nativeIdentityFrom(STANDARD_BUILD_IDENTITY),
      ),
    ).not.toThrow();
    expect(() =>
      validateAddonBuildIdentity(
        MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY,
        nativeIdentityFrom(MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY),
      ),
    ).not.toThrow();
    expect(() =>
      validateAddonBuildIdentity(
        MACOS_SYNC_TEST_BUILD_IDENTITY,
        nativeIdentityFrom(MACOS_SYNC_TEST_BUILD_IDENTITY),
      ),
    ).not.toThrow();

    // Every cross-variant pairing among standard, macos_nightly_icloud, and macos_sync_test fails closed.
    for (const [expected, actual] of [
      [STANDARD_BUILD_IDENTITY, MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY],
      [STANDARD_BUILD_IDENTITY, MACOS_SYNC_TEST_BUILD_IDENTITY],
      [MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY, STANDARD_BUILD_IDENTITY],
      [MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY, MACOS_SYNC_TEST_BUILD_IDENTITY],
      [MACOS_SYNC_TEST_BUILD_IDENTITY, STANDARD_BUILD_IDENTITY],
      [MACOS_SYNC_TEST_BUILD_IDENTITY, MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY],
    ] as const) {
      expect(() =>
        validateAddonBuildIdentity(expected, nativeIdentityFrom(actual)),
      ).toThrow(/variant mismatch/);
    }

    // Wrong nightly-icloud flag with matching variant fails closed.
    expect(() =>
      validateAddonBuildIdentity(MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY, {
        ...nativeIdentityFrom(MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY),
        isNightlyIcloud: false,
      }),
    ).toThrow(/nightly-icloud flag mismatch/);

    // Test bundle or test container inside nightly/standard identity fails closed.
    expect(() =>
      validateAddonBuildIdentity(MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY, {
        ...nativeIdentityFrom(MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY),
        icloudContainerId: SYNC_TEST_ICLOUD_CONTAINER_ID,
      }),
    ).toThrow(/iCloud container mismatch/);
    expect(() =>
      validateAddonBuildIdentity(MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY, {
        ...nativeIdentityFrom(MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY),
        bundleId: SYNC_TEST_BUNDLE_ID,
      }),
    ).toThrow(/bundleId mismatch/);

    // Production container or bundle ID under sync-test variant must fail closed.
    expect(() =>
      validateAddonBuildIdentity(MACOS_SYNC_TEST_BUILD_IDENTITY, {
        ...nativeIdentityFrom(MACOS_SYNC_TEST_BUILD_IDENTITY),
        icloudContainerId: PROD_ICLOUD_CONTAINER_ID,
      }),
    ).toThrow(/iCloud container mismatch/);

    expect(() =>
      validateAddonBuildIdentity(MACOS_SYNC_TEST_BUILD_IDENTITY, {
        ...nativeIdentityFrom(MACOS_SYNC_TEST_BUILD_IDENTITY),
        bundleId: PROD_BUNDLE_ID,
      }),
    ).toThrow(/bundleId mismatch/);

    expect(() =>
      validateAddonBuildIdentity(MACOS_SYNC_TEST_BUILD_IDENTITY, {
        ...nativeIdentityFrom(MACOS_SYNC_TEST_BUILD_IDENTITY),
        teamId: "WRONGTEAM1",
      }),
    ).toThrow(/teamId mismatch/);
  });

  it("resolves .app Info.plist path from packaged macOS execPath only", () => {
    expect(
      resolveMacBundleInfoPlistPath(
        "/tmp/Quill Sync Test.app/Contents/MacOS/Quill Sync Test",
      ),
    ).toBe("/tmp/Quill Sync Test.app/Contents/Info.plist");
    expect(resolveMacBundleInfoPlistPath("/Applications/Quill.app/Contents/MacOS/Quill")).toBe(
      "/Applications/Quill.app/Contents/Info.plist",
    );
    expect(resolveMacBundleInfoPlistPath("/usr/local/bin/electron")).toBeNull();
  });

  it("enforces all sync-test startup isolation invariants before touching disk", () => {
    const tmpRoot = makeTempDir();
    const isolatedHome = path.join(tmpRoot, "isolated-home");
    const realHomeStandIn = path.join(tmpRoot, "real-account-home");
    fs.mkdirSync(path.join(isolatedHome, "Library", "Application Support"), { recursive: true });
    fs.mkdirSync(path.join(isolatedHome, "Library", "Logs"), { recursive: true });
    fs.mkdirSync(realHomeStandIn, { recursive: true });

    const validInput = {
      identity: MACOS_SYNC_TEST_BUILD_IDENTITY,
      isPackaged: true,
      platform: "darwin" as const,
      appName: SYNC_TEST_PRODUCT_NAME,
      bundleIdentifier: SYNC_TEST_BUNDLE_ID,
      appDataBaseDir: path.join(isolatedHome, "Library", "Application Support"),
      logDir: path.join(isolatedHome, "Library", "Logs", SYNC_TEST_BUNDLE_ID),
      homeEnv: isolatedHome,
      cfFixedUserHomeEnv: isolatedHome,
      realAccountHomeDir: realHomeStandIn,
      signedHostVerification: {
        ok: true,
        reason: "ok",
        bundleId: SYNC_TEST_BUNDLE_ID,
        icloudContainerId: SYNC_TEST_ICLOUD_CONTAINER_ID,
      },
    };

    expect(() => validateSyncTestHostEnvironment(validInput)).not.toThrow();

    // Non-macOS refused.
    expect(() =>
      validateSyncTestHostEnvironment({ ...validInput, platform: "win32" }),
    ).toThrow(/macOS only/);

    // Unpackaged / dev refused.
    expect(() =>
      validateSyncTestHostEnvironment({ ...validInput, isPackaged: false }),
    ).toThrow(/unpackaged/);

    // Wrong product name (e.g. missing extraMetadata.productName -> "quill") refused.
    expect(() =>
      validateSyncTestHostEnvironment({ ...validInput, appName: "quill" }),
    ).toThrow(/product name mismatch/);
    expect(() =>
      validateSyncTestHostEnvironment({ ...validInput, appName: "Quill" }),
    ).toThrow(/product name mismatch/);

    // Wrong or missing bundle identifier refused.
    expect(() =>
      validateSyncTestHostEnvironment({ ...validInput, bundleIdentifier: PROD_BUNDLE_ID }),
    ).toThrow(/bundle identifier mismatch/);
    expect(() =>
      validateSyncTestHostEnvironment({ ...validInput, bundleIdentifier: null }),
    ).toThrow(/bundle identifier mismatch/);

    // Unsigned or mis-entitled host refused.
    expect(() =>
      validateSyncTestHostEnvironment({
        ...validInput,
        signedHostVerification: {
          ok: false,
          reason: "entitlement_icloud_containers_mismatch",
          bundleId: SYNC_TEST_BUNDLE_ID,
          icloudContainerId: SYNC_TEST_ICLOUD_CONTAINER_ID,
        },
      }),
    ).toThrow(/signed host verification/);

    // Signed host reporting production container refused.
    expect(() =>
      validateSyncTestHostEnvironment({
        ...validInput,
        signedHostVerification: {
          ok: true,
          reason: "ok",
          bundleId: SYNC_TEST_BUNDLE_ID,
          icloudContainerId: PROD_ICLOUD_CONTAINER_ID,
        },
      }),
    ).toThrow(/signed host verification/);

    // Missing CFFIXED_USER_HOME or HOME refused even when appData and logDir share a parent.
    expect(() =>
      validateSyncTestHostEnvironment({ ...validInput, cfFixedUserHomeEnv: undefined }),
    ).toThrow(/requires both HOME and CFFIXED_USER_HOME/);
    expect(() =>
      validateSyncTestHostEnvironment({ ...validInput, cfFixedUserHomeEnv: "   " }),
    ).toThrow(/requires both HOME and CFFIXED_USER_HOME/);
    expect(() =>
      validateSyncTestHostEnvironment({ ...validInput, homeEnv: undefined }),
    ).toThrow(/requires both HOME and CFFIXED_USER_HOME/);

    // Relative home env paths refused.
    expect(() =>
      validateSyncTestHostEnvironment({
        ...validInput,
        homeEnv: "relative/home",
        cfFixedUserHomeEnv: "relative/home",
      }),
    ).toThrow(/absolute HOME and CFFIXED_USER_HOME/);

    // Real account home (disposable stand-in) refused even when HOME === CFFIXED_USER_HOME.
    expect(() =>
      validateSyncTestHostEnvironment({
        ...validInput,
        homeEnv: realHomeStandIn,
        cfFixedUserHomeEnv: realHomeStandIn,
        appDataBaseDir: path.join(realHomeStandIn, "Library", "Application Support"),
        logDir: path.join(realHomeStandIn, "Library", "Logs", SYNC_TEST_BUNDLE_ID),
      }),
    ).toThrow(/real macOS account home/);

    // Mismatched HOME vs CFFIXED_USER_HOME refused.
    expect(() =>
      validateSyncTestHostEnvironment({
        ...validInput,
        homeEnv: path.join(tmpRoot, "home-a"),
        cfFixedUserHomeEnv: path.join(tmpRoot, "home-b"),
      }),
    ).toThrow(/mismatched HOME and CFFIXED_USER_HOME/);

    // Both appData and logDir outside supplied HOME/CFFIXED_USER_HOME refused even if they share a parent.
    const otherHome = path.join(tmpRoot, "other-home");
    expect(() =>
      validateSyncTestHostEnvironment({
        ...validInput,
        appDataBaseDir: path.join(otherHome, "Library", "Application Support"),
        logDir: path.join(otherHome, "Library", "Logs", SYNC_TEST_BUNDLE_ID),
      }),
    ).toThrow(/outside isolated HOME\/CFFIXED_USER_HOME/);

    // Mobile Documents and production identifier paths refused.
    const icloudHome = path.join(tmpRoot, "Mobile Documents", "bad-home");
    expect(() =>
      validateSyncTestHostEnvironment({
        ...validInput,
        homeEnv: icloudHome,
        cfFixedUserHomeEnv: icloudHome,
        appDataBaseDir: path.join(icloudHome, "Library", "Application Support"),
        logDir: path.join(icloudHome, "Library", "Logs", SYNC_TEST_BUNDLE_ID),
      }),
    ).toThrow(/Mobile Documents/);

    expect(() =>
      validateSyncTestHostEnvironment({
        ...validInput,
        logDir: path.join(isolatedHome, "Library", "Logs", PROD_BUNDLE_ID),
      }),
    ).toThrow(/production or Mobile Documents/);

    // macOS `/tmp` <-> `/private/tmp` canonical alias must be accepted when pointing to the same home.
    if (process.platform === "darwin" && fs.existsSync("/private/tmp")) {
      const tmpAlias = isolatedHome.startsWith("/private/tmp/")
        ? isolatedHome.replace("/private/tmp/", "/tmp/")
        : isolatedHome.replace("/tmp/", "/private/tmp/");
      expect(() =>
        validateSyncTestHostEnvironment({
          ...validInput,
          appDataBaseDir: path.join(tmpAlias, "Library", "Application Support"),
          logDir: path.join(isolatedHome, "Library", "Logs", SYNC_TEST_BUNDLE_ID),
          homeEnv: isolatedHome,
          cfFixedUserHomeEnv: tmpAlias,
        }),
      ).not.toThrow();
    }

    // Symlinked Chromium userData, app data dir, and direct storage entries must fail closed.
    if (process.platform !== "win32") {
      const sentinelDir = path.join(tmpRoot, "sentinel-dir");
      const sentinelFile = path.join(sentinelDir, "sentinel.bin");
      fs.mkdirSync(sentinelDir, { recursive: true });
      fs.writeFileSync(sentinelFile, "sentinel");

      const chromiumDir = path.join(
        isolatedHome,
        "Library",
        "Application Support",
        "com.wycstudios.quill.test-chromium",
      );
      fs.symlinkSync(sentinelDir, chromiumDir);
      expect(() => validateSyncTestHostEnvironment(validInput)).toThrow(
        /symlinked Chromium userData directory/,
      );
      fs.unlinkSync(chromiumDir);

      const appDataDir = path.join(
        isolatedHome,
        "Library",
        "Application Support",
        SYNC_TEST_BUNDLE_ID,
      );
      fs.mkdirSync(appDataDir, { recursive: true });
      for (const entry of ["quill.db", "secrets.db", "device.json", "books", "covers"]) {
        const entryPath = path.join(appDataDir, entry);
        fs.symlinkSync(
          entry === "books" || entry === "covers" ? sentinelDir : sentinelFile,
          entryPath,
        );
        expect(() => validateSyncTestHostEnvironment(validInput)).toThrow(
          new RegExp(`symlinked storage entry ${entry}`),
        );
        fs.unlinkSync(entryPath);
      }
    }
  });

  it("enforces Mac Nightly iCloud host invariants (packaged macOS standard Quill only)", () => {
    const valid = {
      identity: MACOS_NIGHTLY_ICLOUD_BUILD_IDENTITY,
      isPackaged: true,
      platform: "darwin" as const,
      appName: PROD_PRODUCT_NAME,
      bundleIdentifier: PROD_BUNDLE_ID,
    };
    expect(() => validateNightlyIcloudHostEnvironment(valid)).not.toThrow();
    expect(() =>
      validateNightlyIcloudHostEnvironment({ ...valid, identity: STANDARD_BUILD_IDENTITY, platform: "win32", isPackaged: false }),
    ).not.toThrow();
    expect(() =>
      validateNightlyIcloudHostEnvironment({ ...valid, platform: "win32" }),
    ).toThrow(/macOS only/);
    expect(() =>
      validateNightlyIcloudHostEnvironment({ ...valid, isPackaged: false }),
    ).toThrow(/unpackaged/);
    expect(() =>
      validateNightlyIcloudHostEnvironment({ ...valid, appName: SYNC_TEST_PRODUCT_NAME }),
    ).toThrow(/product name mismatch/);
    expect(() =>
      validateNightlyIcloudHostEnvironment({ ...valid, bundleIdentifier: SYNC_TEST_BUNDLE_ID }),
    ).toThrow(/bundle identifier mismatch/);
    expect(() =>
      validateNightlyIcloudHostEnvironment({ ...valid, bundleIdentifier: null }),
    ).toThrow(/bundle identifier mismatch/);
  });

  it("wires preflight isolation before userData/single-instance/boot/probe and disables auto-import, lsregister, and updater in sync-test", () => {
    const mainIndex = fs
      .readFileSync(path.resolve(__dirname, "index.ts"), "utf8")
      .replace(/\r\n/g, "\n");
    const preflightIdx = mainIndex.indexOf("assertRuntimeStartupIsolation();");
    const userDataIdx = mainIndex.indexOf('app.setPath(\n    "userData"');
    const lockIdx = mainIndex.indexOf("app.requestSingleInstanceLock()");
    const bootIdx = mainIndex.indexOf("bootQuillCore(");

    expect(preflightIdx).toBeGreaterThan(0);
    expect(userDataIdx).toBeGreaterThan(preflightIdx);
    expect(lockIdx).toBeGreaterThan(userDataIdx);
    expect(bootIdx).toBeGreaterThan(lockIdx);

    // Probe branch must also invoke assertRuntimeStartupIsolation for packaged sync-test and nightly builds.
    const probeBranch = mainIndex.slice(
      mainIndex.indexOf("if (icloudProbeMode) {"),
      mainIndex.indexOf("} else {"),
    );
    expect(probeBranch).toContain(
      "if ((APP_BUILD_IDENTITY.isSyncTestApp || APP_BUILD_IDENTITY.isNightlyIcloud) && !isDev)",
    );
    expect(probeBranch).toContain("assertRuntimeStartupIsolation();");
    expect(mainIndex).toContain("COMPILED_MAIN_BUNDLE_MARKER");
    expect(mainIndex).toContain("validateNightlyIcloudHostEnvironment(");

    expect(mainIndex).toContain(
      "if (!APP_BUILD_IDENTITY.isSyncTestApp) {\n          const liveCore = core;\n          void refreshMacBundleIconIfVersionChanged(",
    );
    expect(mainIndex).toContain("disabled: APP_BUILD_IDENTITY.isSyncTestApp");
    expect(mainIndex).toContain("disableUpdates: APP_BUILD_IDENTITY.isSyncTestApp");
    expect(mainIndex).toContain("if (APP_BUILD_IDENTITY.isSyncTestApp) {\n      return [];\n    }");
    expect(APPLE_TEAM_ID).toBe("49B2V2W538");
  });
});
