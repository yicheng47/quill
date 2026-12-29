import fs from "node:fs";
import path from "node:path";
import type { AfterPackContext } from "electron-builder";
import { Arch } from "electron-builder";
import { assertBinaryArch, type BinaryArch } from "../../scripts/binary-arch.mjs";
import {
  MACOS_NIGHTLY_ICLOUD_PROFILE_POLICY,
  SYNC_TEST_PROFILE_POLICY,
  assertBinaryBuildVariant,
  assertMainBundleContentVariant,
  validateProvisioningProfileFile,
  type PackBuildVariant,
} from "../../scripts/sync-test-profile.mjs";

export const PROVISIONING_PROFILE_PATH = "build/embedded.provisionprofile";
export const SYNC_TEST_PROVISIONING_PROFILE_PATH = "build/embedded.sync-test.provisionprofile";
export const MAC_BASE_ENTITLEMENTS_PATH = "build/entitlements.mac.plist";
export const MAC_ICLOUD_ENTITLEMENTS_PATH = "build/entitlements.mac.icloud.plist";
export const MAC_SYNC_TEST_ENTITLEMENTS_PATH = "build/entitlements.mac.icloud-sync-test.plist";
export const MAC_INHERIT_ENTITLEMENTS_PATH = "build/entitlements.mac.inherit.plist";

export const SYNC_TEST_APP_ID = "com.wycstudios.quill.test";
export const SYNC_TEST_PRODUCT_NAME = "Quill Sync Test";
export const SYNC_TEST_TEAM_ID = "49B2V2W538";
export const SYNC_TEST_ICLOUD_CONTAINER_ID = "iCloud.com.wycstudios.quill.test";

export interface MacSigningConfig {
  entitlements: string;
  entitlementsInherit: string;
  provisioningProfile?: string;
  useIcloudEntitlements: boolean;
}

export function isMacSigningDisabled(env: NodeJS.ProcessEnv = process.env): boolean {
  const hasExplicitIdentity = Boolean(env.CSC_LINK?.trim() || env.CSC_NAME?.trim());
  return env.CSC_IDENTITY_AUTO_DISCOVERY === "false" && !hasExplicitIdentity;
}

/**
 * Only attach restricted iCloud entitlements and the embedded provisioning
 * profile to the main app when a non-empty profile is staged and macOS code
 * signing is enabled. Unsigned and profile-less builds keep the minimal base
 * entitlements so AMFI never rejects them and helpers stay isolated.
 */
export function resolveMacSigningConfig(
  projectDir: string,
  env: NodeJS.ProcessEnv = process.env,
): MacSigningConfig {
  const profileAbsPath = path.resolve(projectDir, PROVISIONING_PROFILE_PATH);
  let hasProvisioningProfile = false;
  try {
    const stat = fs.statSync(profileAbsPath);
    hasProvisioningProfile = stat.isFile() && stat.size > 0;
  } catch {
    hasProvisioningProfile = false;
  }

  if (hasProvisioningProfile && !isMacSigningDisabled(env)) {
    return {
      entitlements: MAC_ICLOUD_ENTITLEMENTS_PATH,
      entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
      provisioningProfile: PROVISIONING_PROFILE_PATH,
      useIcloudEntitlements: true,
    };
  }

  return {
    entitlements: MAC_BASE_ENTITLEMENTS_PATH,
    entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
    useIcloudEntitlements: false,
  };
}

/**
 * Signing configuration for the regular signed macOS Nightly iCloud build
 * (`com.wycstudios.quill` / `iCloud.com.wycstudios.quill`).
 *
 * Refuses unsigned packaging and missing/symlinked/invalid provisioning
 * profiles by default so CI can never silently emit an unsigned Nightly.
 * Only permits an unsigned base-entitlements fallback when BOTH signing is
 * explicitly disabled AND `allowUnsignedDebugPack` (`QUILL_PACK_ALLOW_DEBUG=1`)
 * is set for local secret-free `--dir` smoke checks.
 */
export function resolveMacNightlySigningConfig(
  projectDir: string,
  env: NodeJS.ProcessEnv = process.env,
  options: {
    platform?: NodeJS.Platform;
    allowUnsignedDebugPack?: boolean;
    validateProfile?: (profilePath: string) => void;
  } = {},
): MacSigningConfig {
  const platform = options.platform ?? process.platform;
  if (platform !== "darwin") {
    throw new Error("Quill Mac Nightly iCloud signing is supported on macOS only");
  }
  if (isMacSigningDisabled(env)) {
    if (options.allowUnsignedDebugPack) {
      return {
        entitlements: MAC_BASE_ENTITLEMENTS_PATH,
        entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
        useIcloudEntitlements: false,
      };
    }
    throw new Error(
      "Quill Mac Nightly iCloud packaging requires Developer ID signing (unsigned packaging is refused)",
    );
  }

  const profileAbsPath = path.resolve(projectDir, PROVISIONING_PROFILE_PATH);
  let stat: fs.Stats;
  try {
    stat = fs.lstatSync(profileAbsPath);
  } catch {
    throw new Error(
      `Missing staged provisioning profile for Mac Nightly at ${PROVISIONING_PROFILE_PATH}`,
    );
  }
  if (stat.isSymbolicLink() || !stat.isFile() || stat.size === 0) {
    throw new Error(
      `Invalid staged provisioning profile for Mac Nightly at ${PROVISIONING_PROFILE_PATH}`,
    );
  }

  const validator =
    options.validateProfile ??
    ((p: string) => {
      validateProvisioningProfileFile(p, MACOS_NIGHTLY_ICLOUD_PROFILE_POLICY);
    });
  validator(profileAbsPath);

  return {
    entitlements: MAC_ICLOUD_ENTITLEMENTS_PATH,
    entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
    provisioningProfile: PROVISIONING_PROFILE_PATH,
    useIcloudEntitlements: true,
  };
}

/**
 * Dedicated signing configuration for `Quill Sync Test.app` (`com.wycstudios.quill.test`).
 * Mac-only, never falls back to unsigned/base entitlements, never uses the
 * production provisioning profile path, and requires a validated non-symlink
 * sync-test provisioning profile authorizing ONLY `iCloud.com.wycstudios.quill.test`.
 */
export function resolveMacSyncTestSigningConfig(
  projectDir: string,
  env: NodeJS.ProcessEnv = process.env,
  options: {
    platform?: NodeJS.Platform;
    validateProfile?: (profilePath: string) => void;
  } = {},
): MacSigningConfig {
  const platform = options.platform ?? process.platform;
  if (platform !== "darwin") {
    throw new Error("Quill Sync Test signing is supported on macOS only");
  }
  if (isMacSigningDisabled(env)) {
    throw new Error(
      "Quill Sync Test requires local Developer ID signing (unsigned packaging is refused)",
    );
  }
  const profileAbsPath = path.resolve(projectDir, SYNC_TEST_PROVISIONING_PROFILE_PATH);
  let stat: fs.Stats;
  try {
    stat = fs.lstatSync(profileAbsPath);
  } catch {
    throw new Error(
      `Missing staged sync-test provisioning profile at ${SYNC_TEST_PROVISIONING_PROFILE_PATH}`,
    );
  }
  if (stat.isSymbolicLink() || !stat.isFile() || stat.size === 0) {
    throw new Error(
      `Invalid staged sync-test provisioning profile at ${SYNC_TEST_PROVISIONING_PROFILE_PATH}`,
    );
  }

  const validator =
    options.validateProfile ??
    ((p: string) => {
      validateProvisioningProfileFile(p, SYNC_TEST_PROFILE_POLICY);
    });
  validator(profileAbsPath);

  return {
    entitlements: MAC_SYNC_TEST_ENTITLEMENTS_PATH,
    entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
    provisioningProfile: SYNC_TEST_PROVISIONING_PROFILE_PATH,
    useIcloudEntitlements: true,
  };
}

export interface PackagingTargetSpec {
  platform: "darwin" | "win32";
  arch: "arm64" | "x64";
  rustTarget: string;
  pdfiumRelativePath: string;
  pdfiumDestName: string;
  mcpBinaryName: string;
  expectedBinaryArch: BinaryArch;
}

export interface NativeBundleSources {
  spec: PackagingTargetSpec;
  nodeAddon: string;
  mcpBinary: string;
  pdfiumLib: string;
  dictDb: string;
}

export function isStrictNightlyVersion(version: string): boolean {
  return /^\d+\.\d+\.\d+-nightly\.\d{12}$/.test(version);
}

/**
 * Derive a strictly 1-to-3-component numeric macOS CFBundleVersion matching Apple's
 * documented Info.plist integer format (`major.minor.patch` or `YYYYMMDD.HHMM`).
 */
export function resolveMacBundleVersion(version: string): string {
  const nightly = /^\d+\.\d+\.\d+-nightly\.(\d{8})(\d{4})$/.exec(version);
  if (nightly) {
    return `${nightly[1]}.${nightly[2]}`;
  }
  const core = /^(\d+\.\d+\.\d+)/.exec(version);
  if (core) {
    return core[1];
  }
  throw new Error(`Unsupported version format for macOS CFBundleVersion: ${version}`);
}

export function hostRustTarget(
  platform: NodeJS.Platform = process.platform,
  arch: string = process.arch,
): string | null {
  if (platform === "darwin" && arch === "arm64") return "aarch64-apple-darwin";
  if (platform === "darwin" && arch === "x64") return "x86_64-apple-darwin";
  if (platform === "win32" && arch === "x64") return "x86_64-pc-windows-msvc";
  return null;
}

export function resolvePackagingTarget(
  electronPlatformName: string,
  arch: Arch | "arm64" | "x64",
  envRustTarget?: string,
): PackagingTargetSpec {
  const archName = typeof arch === "string" ? arch : Arch[arch];

  let spec: PackagingTargetSpec;
  if (electronPlatformName === "darwin" && archName === "arm64") {
    spec = {
      platform: "darwin",
      arch: "arm64",
      rustTarget: "aarch64-apple-darwin",
      pdfiumRelativePath: "crates/quill-core/binaries/macos-aarch64/libpdfium.dylib",
      pdfiumDestName: "libpdfium.dylib",
      mcpBinaryName: "quill-mcp",
      expectedBinaryArch: "arm64",
    };
  } else if (electronPlatformName === "darwin" && archName === "x64") {
    spec = {
      platform: "darwin",
      arch: "x64",
      rustTarget: "x86_64-apple-darwin",
      pdfiumRelativePath: "crates/quill-core/binaries/macos-x86_64/libpdfium.dylib",
      pdfiumDestName: "libpdfium.dylib",
      mcpBinaryName: "quill-mcp",
      expectedBinaryArch: "x64",
    };
  } else if (electronPlatformName === "win32" && archName === "x64") {
    spec = {
      platform: "win32",
      arch: "x64",
      rustTarget: "x86_64-pc-windows-msvc",
      pdfiumRelativePath: "crates/quill-core/binaries/windows-x86_64/pdfium.dll",
      pdfiumDestName: "pdfium.dll",
      mcpBinaryName: "quill-mcp.exe",
      expectedBinaryArch: "x64",
    };
  } else {
    throw new Error(`Unsupported packaging target: ${electronPlatformName}/${archName}`);
  }

  if (envRustTarget && envRustTarget !== spec.rustTarget) {
    throw new Error(
      `QUILL_RUST_TARGET (${envRustTarget}) does not match packaging target (${spec.rustTarget})`,
    );
  }

  return spec;
}

function firstExisting(candidates: string[]): string | null {
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  }
  return null;
}

export function resolveNativeBundleSources(
  projectDir: string,
  electronPlatformName: string,
  arch: Arch | "arm64" | "x64",
  options: {
    allowDebugFallback?: boolean;
    envRustTarget?: string;
    hostPlatform?: NodeJS.Platform;
    hostArch?: string;
    cargoTargetDir?: string;
    verifyBuildVariant?: PackBuildVariant;
  } = {},
): NativeBundleSources {
  const spec = resolvePackagingTarget(electronPlatformName, arch, options.envRustTarget);
  const cargoTargetRoot = options.cargoTargetDir
    ? path.resolve(options.cargoTargetDir)
    : path.join(projectDir, "target");
  const isHostTarget =
    spec.rustTarget === hostRustTarget(options.hostPlatform, options.hostArch);

  const nodeCandidates = [
    path.join(projectDir, "out", "native", spec.rustTarget, "index.node"),
    path.join(projectDir, "crates", "quill-node", "index.node"),
  ];
  const nodeAddon = firstExisting(nodeCandidates);
  if (!nodeAddon) {
    throw new Error(
      `Missing quill-node addon for ${spec.rustTarget} (checked ${nodeCandidates.join(", ")})`,
    );
  }
  assertBinaryArch(nodeAddon, spec.expectedBinaryArch);
  if (options.verifyBuildVariant) {
    assertBinaryBuildVariant(nodeAddon, options.verifyBuildVariant);
  }

  const mcpCandidates = [
    path.join(cargoTargetRoot, spec.rustTarget, "release", spec.mcpBinaryName),
  ];
  if (options.allowDebugFallback) {
    mcpCandidates.push(
      path.join(cargoTargetRoot, spec.rustTarget, "debug", spec.mcpBinaryName),
    );
  }
  if (isHostTarget) {
    mcpCandidates.push(path.join(cargoTargetRoot, "release", spec.mcpBinaryName));
    if (options.allowDebugFallback) {
      mcpCandidates.push(path.join(cargoTargetRoot, "debug", spec.mcpBinaryName));
    }
  }
  const mcpBinary = firstExisting(mcpCandidates);
  if (!mcpBinary) {
    throw new Error(
      `Missing quill-mcp binary for ${spec.rustTarget} (checked ${mcpCandidates.join(", ")})`,
    );
  }
  assertBinaryArch(mcpBinary, spec.expectedBinaryArch);
  if (options.verifyBuildVariant) {
    assertBinaryBuildVariant(mcpBinary, options.verifyBuildVariant);
  }

  // Never fall back to `binaries/macos/libpdfium.dylib`, which tracks whichever
  // target ran build.rs last and can contain the wrong architecture in cross-builds.
  const pdfiumLib = path.join(projectDir, spec.pdfiumRelativePath);
  if (!fs.existsSync(pdfiumLib)) {
    throw new Error(
      `Missing target-arch pdfium library for ${spec.rustTarget} at ${pdfiumLib}`,
    );
  }
  assertBinaryArch(pdfiumLib, spec.expectedBinaryArch);

  const dictCandidates = [
    path.join(projectDir, "crates", "quill-core", "resources", "dict.db"),
  ];
  if (options.allowDebugFallback) {
    dictCandidates.push(
      path.join(projectDir, "crates", "quill-core", "resources", "dict-test.db"),
    );
  }
  const dictDb = firstExisting(dictCandidates);
  if (!dictDb) {
    throw new Error(
      `Missing built-in dictionary database (checked ${dictCandidates.join(", ")})`,
    );
  }

  return {
    spec,
    nodeAddon,
    mcpBinary,
    pdfiumLib,
    dictDb,
  };
}

/**
 * Resolve native artifacts strictly from the isolated `out-nightly-mac/native/<target>/`
 * staging area for signed regular Mac Nightly builds (arm64 and x64). Never falls
 * back to `out/native/`, `crates/quill-node/index.node`, or `target/{debug,release}`
 * so stale standard or sync-test artifacts can never enter Mac Nightly.
 */
export function resolveNightlyMacNativeBundleSources(
  projectDir: string,
  electronPlatformName: string,
  arch: Arch | "arm64" | "x64",
  options: {
    allowDebugFallback?: boolean;
    envRustTarget?: string;
  } = {},
): NativeBundleSources {
  if (electronPlatformName !== "darwin") {
    throw new Error(
      `Quill Mac Nightly iCloud packaging is macOS-only (got ${electronPlatformName})`,
    );
  }
  const spec = resolvePackagingTarget(electronPlatformName, arch, options.envRustTarget);
  const nativeStageDir = path.join(projectDir, "out-nightly-mac", "native", spec.rustTarget);

  const nodeAddon = path.join(nativeStageDir, "index.node");
  if (!fs.existsSync(nodeAddon)) {
    throw new Error(
      `Missing isolated Mac Nightly quill-node addon at ${nodeAddon}`,
    );
  }
  assertBinaryArch(nodeAddon, spec.expectedBinaryArch);
  assertBinaryBuildVariant(nodeAddon, "macos_nightly_icloud");

  const mcpBinary = path.join(nativeStageDir, spec.mcpBinaryName);
  if (!fs.existsSync(mcpBinary)) {
    throw new Error(
      `Missing isolated Mac Nightly quill-mcp binary at ${mcpBinary}`,
    );
  }
  assertBinaryArch(mcpBinary, spec.expectedBinaryArch);
  assertBinaryBuildVariant(mcpBinary, "macos_nightly_icloud");

  const pdfiumLib = path.join(projectDir, spec.pdfiumRelativePath);
  if (!fs.existsSync(pdfiumLib)) {
    throw new Error(
      `Missing target-arch pdfium library for ${spec.rustTarget} at ${pdfiumLib}`,
    );
  }
  assertBinaryArch(pdfiumLib, spec.expectedBinaryArch);

  const dictCandidates = [
    path.join(projectDir, "crates", "quill-core", "resources", "dict.db"),
  ];
  if (options.allowDebugFallback) {
    dictCandidates.push(
      path.join(projectDir, "crates", "quill-core", "resources", "dict-test.db"),
    );
  }
  const dictDb = firstExisting(dictCandidates);
  if (!dictDb) {
    throw new Error(
      `Missing built-in dictionary database (checked ${dictCandidates.join(", ")})`,
    );
  }

  return {
    spec,
    nodeAddon,
    mcpBinary,
    pdfiumLib,
    dictDb,
  };
}

/**
 * Resolve native artifacts strictly from the isolated `out-sync-test/native/<target>/`
 * staging area. Never falls back to ordinary `crates/quill-node/index.node`,
 * `out/native/`, or `target/{debug,release}` so stale ordinary or debug artifacts
 * can never enter `Quill Sync Test.app`.
 */
export function resolveSyncTestNativeBundleSources(
  projectDir: string,
  electronPlatformName: string,
  arch: Arch | "arm64" | "x64",
  options: {
    allowTestDictFallback?: boolean;
    envRustTarget?: string;
  } = {},
): NativeBundleSources {
  if (electronPlatformName !== "darwin") {
    throw new Error(
      `Quill Sync Test packaging is macOS-only (got ${electronPlatformName})`,
    );
  }
  const spec = resolvePackagingTarget(electronPlatformName, arch, options.envRustTarget);
  const nativeStageDir = path.join(projectDir, "out-sync-test", "native", spec.rustTarget);

  const nodeAddon = path.join(nativeStageDir, "index.node");
  if (!fs.existsSync(nodeAddon)) {
    throw new Error(
      `Missing isolated sync-test quill-node addon at ${nodeAddon}`,
    );
  }
  assertBinaryArch(nodeAddon, spec.expectedBinaryArch);
  assertBinaryBuildVariant(nodeAddon, "macos_sync_test");

  const mcpBinary = path.join(nativeStageDir, spec.mcpBinaryName);
  if (!fs.existsSync(mcpBinary)) {
    throw new Error(
      `Missing isolated sync-test quill-mcp binary at ${mcpBinary}`,
    );
  }
  assertBinaryArch(mcpBinary, spec.expectedBinaryArch);
  assertBinaryBuildVariant(mcpBinary, "macos_sync_test");

  const pdfiumLib = path.join(projectDir, spec.pdfiumRelativePath);
  if (!fs.existsSync(pdfiumLib)) {
    throw new Error(
      `Missing target-arch pdfium library for ${spec.rustTarget} at ${pdfiumLib}`,
    );
  }
  assertBinaryArch(pdfiumLib, spec.expectedBinaryArch);

  const dictCandidates = [
    path.join(projectDir, "crates", "quill-core", "resources", "dict.db"),
  ];
  if (options.allowTestDictFallback ?? true) {
    dictCandidates.push(
      path.join(projectDir, "crates", "quill-core", "resources", "dict-test.db"),
    );
  }
  const dictDb = firstExisting(dictCandidates);
  if (!dictDb) {
    throw new Error(
      `Missing built-in dictionary database (checked ${dictCandidates.join(", ")})`,
    );
  }

  return {
    spec,
    nodeAddon,
    mcpBinary,
    pdfiumLib,
    dictDb,
  };
}

function copyStagedNativeResources(resourcesDir: string, sources: NativeBundleSources): void {
  const nodeDest = path.join(resourcesDir, "quill-node", "index.node");
  fs.mkdirSync(path.dirname(nodeDest), { recursive: true });
  fs.copyFileSync(sources.nodeAddon, nodeDest);

  const mcpDest = path.join(resourcesDir, sources.spec.mcpBinaryName);
  fs.copyFileSync(sources.mcpBinary, mcpDest);
  if (sources.spec.platform === "darwin") {
    fs.chmodSync(mcpDest, 0o755);
  }

  const pdfiumDest = path.join(resourcesDir, sources.spec.pdfiumDestName);
  fs.copyFileSync(sources.pdfiumLib, pdfiumDest);

  const dictDest = path.join(resourcesDir, "dict.db");
  fs.copyFileSync(sources.dictDb, dictDest);
}

export async function stageNativeResourcesIntoPack(context: AfterPackContext): Promise<void> {
  const projectDir = context.packager.projectDir;
  const mainEntry = path.join(projectDir, "out", "main", "index.js");
  if (fs.existsSync(mainEntry)) {
    assertMainBundleContentVariant(fs.readFileSync(mainEntry, "utf8"), "standard", mainEntry);
  }
  const resourcesDir = context.packager.getResourcesDir(context.appOutDir);
  const sources = resolveNativeBundleSources(
    projectDir,
    context.electronPlatformName,
    context.arch,
    {
      allowDebugFallback: process.env.QUILL_PACK_ALLOW_DEBUG === "1",
      envRustTarget: process.env.QUILL_RUST_TARGET,
      cargoTargetDir: process.env.CARGO_TARGET_DIR,
      verifyBuildVariant: "standard",
    },
  );
  copyStagedNativeResources(resourcesDir, sources);
}

export async function stageNightlyMacNativeResourcesIntoPack(
  context: AfterPackContext,
): Promise<void> {
  const projectDir = context.packager.projectDir;
  const mainEntry = path.join(projectDir, "out-nightly-mac", "main", "index.js");
  if (!fs.existsSync(mainEntry)) {
    throw new Error(`Missing Mac Nightly Electron main bundle at ${mainEntry}`);
  }
  assertMainBundleContentVariant(
    fs.readFileSync(mainEntry, "utf8"),
    "macos_nightly_icloud",
    mainEntry,
  );

  const resourcesDir = context.packager.getResourcesDir(context.appOutDir);
  const sources = resolveNightlyMacNativeBundleSources(
    projectDir,
    context.electronPlatformName,
    context.arch,
    {
      allowDebugFallback: process.env.QUILL_PACK_ALLOW_DEBUG === "1",
      envRustTarget: process.env.QUILL_RUST_TARGET,
    },
  );
  copyStagedNativeResources(resourcesDir, sources);
}

export async function stageSyncTestNativeResourcesIntoPack(
  context: AfterPackContext,
): Promise<void> {
  const projectDir = context.packager.projectDir;
  const mainEntry = path.join(projectDir, "out-sync-test", "main", "index.js");
  if (!fs.existsSync(mainEntry)) {
    throw new Error(`Missing sync-test Electron main bundle at ${mainEntry}`);
  }
  assertMainBundleContentVariant(
    fs.readFileSync(mainEntry, "utf8"),
    "macos_sync_test",
    mainEntry,
  );

  const resourcesDir = context.packager.getResourcesDir(context.appOutDir);
  const sources = resolveSyncTestNativeBundleSources(
    projectDir,
    context.electronPlatformName,
    context.arch,
    {
      allowTestDictFallback: true,
      envRustTarget: process.env.QUILL_RUST_TARGET,
    },
  );
  copyStagedNativeResources(resourcesDir, sources);
}
