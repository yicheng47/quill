#!/usr/bin/env node
/**
 * Explicit, reproducible macOS-only build script for `Quill Sync Test.app`
 * (`com.wycstudios.quill.test` / `iCloud.com.wycstudios.quill.test`).
 *
 * Isolation guarantees:
 * - Never touches `out/`, `dist-electron/`, `crates/quill-node/index.node`,
 *   `target/debug`, `target/release`, or `build/embedded.provisionprofile`.
 * - Stages the validated read-only provisioning profile strictly at
 *   `build/embedded.sync-test.provisionprofile` for the duration of packaging
 *   and removes it in `finally`.
 * - Never logs profile contents, certificates, credentials, or account IDs.
 * - Produces one private verified archive + SHA-256 + manifest outside the
 *   repository worktree.
 */

import console from "node:console";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { assertBinaryArch } from "./binary-arch.mjs";
import {
  SYNC_TEST_PROFILE_POLICY,
  assertBinaryBuildVariant,
  assertMainBundleContentVariant,
  sha256File,
  validateProvisioningProfileFile,
  verifySignedMacBundle,
} from "./sync-test-profile.mjs";

if (process.platform !== "darwin") {
  throw new Error("build-sync-test-mac.mjs is macOS-only");
}

function parseArgs(argv) {
  const parsed = {};
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--skip-notarize") {
      parsed["skip-notarize"] = "true";
      continue;
    }
    if (arg === "--require-clean") {
      parsed["require-clean"] = "true";
      continue;
    }
    if (arg.startsWith("--")) {
      parsed[arg.slice(2)] = argv[i + 1];
      i += 1;
    }
  }
  return parsed;
}

function run(cmd, args, options = {}) {
  execFileSync(cmd, args, {
    stdio: "inherit",
    ...options,
  });
}

function runCapture(cmd, args, options = {}) {
  return execFileSync(cmd, args, {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    ...options,
  }).trim();
}

function ensureDeveloperIdAvailable(teamId) {
  const out = runCapture("/usr/bin/security", ["find-identity", "-v", "-p", "codesigning"]);
  const hasMatchingDevId = out
    .split("\n")
    .some((line) => line.includes("Developer ID Application:") && line.includes(`(${teamId})`));
  if (!hasMatchingDevId) {
    throw new Error(
      `No matching Developer ID Application signing identity for team ${teamId} found in keychain`,
    );
  }
}

function detectLocalNotarizationMethod(env) {
  if (env.QUILL_NOTARY_KEYCHAIN_PROFILE?.trim()) {
    return { kind: "keychain-profile", profile: env.QUILL_NOTARY_KEYCHAIN_PROFILE.trim() };
  }
  if (
    env.APPLE_ID?.trim() &&
    env.APPLE_APP_SPECIFIC_PASSWORD?.trim() &&
    env.APPLE_TEAM_ID?.trim()
  ) {
    return { kind: "apple-id" };
  }
  if (
    env.APPLE_API_KEY?.trim() &&
    env.APPLE_API_KEY_ID?.trim() &&
    env.APPLE_API_ISSUER?.trim()
  ) {
    return { kind: "api-key" };
  }
  return null;
}

function archiveAppBundle(appDir, archivePath) {
  fs.mkdirSync(path.dirname(archivePath), { recursive: true });
  fs.rmSync(archivePath, { force: true });
  run("/usr/bin/ditto", ["-c", "-k", "--sequesterRsrc", "--keepParent", appDir, archivePath]);
}

const args = parseArgs(process.argv.slice(2));
const repoRoot = process.cwd();
const arch = args.arch ?? (process.arch === "arm64" ? "arm64" : "x64");
if (!["arm64", "x64"].includes(arch)) {
  throw new Error(`Unsupported macOS arch: ${arch}`);
}
const rustTarget = arch === "arm64" ? "aarch64-apple-darwin" : "x86_64-apple-darwin";
const defaultProfile = path.join(
  os.homedir(),
  "Library",
  "Developer",
  "Quill",
  "Signing",
  "com.wycstudios.quill.test.provisionprofile",
);
const sourceProfilePath = path.resolve(args.profile ?? defaultProfile);
const outputRoot = path.resolve(
  args["output-dir"] ??
    path.join(os.homedir(), "Library", "Developer", "Quill", "SyncTestArtifacts"),
);
const skipNotarize = args["skip-notarize"] === "true";

function realpathPreservingTail(targetPath) {
  const missingParts = [];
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

// Ensure output archive stays outside the repository/worktree.
const resolvedRepo = fs.realpathSync(repoRoot);
const resolvedOutputRoot = realpathPreservingTail(outputRoot);
if (
  resolvedOutputRoot === resolvedRepo ||
  resolvedOutputRoot.startsWith(resolvedRepo + path.sep)
) {
  throw new Error(`Private sync-test archive output-dir must be outside the worktree: ${outputRoot}`);
}

// 1. Validate read-only input provisioning profile, dedicated icon, and local Developer ID signing identity.
validateProvisioningProfileFile(sourceProfilePath, SYNC_TEST_PROFILE_POLICY);
ensureDeveloperIdAvailable(SYNC_TEST_PROFILE_POLICY.teamId);

const prodIconPath = path.join(repoRoot, "build", "icons", "icon.icns");
const syncTestIconPath = path.join(repoRoot, "build", "icons", "sync-test.icns");
if (!fs.existsSync(syncTestIconPath)) {
  throw new Error(
    `Missing dedicated sync-test icon at ${syncTestIconPath}; run node scripts/generate-sync-test-icon.mjs`,
  );
}
const syncTestIconSha256 = sha256File(syncTestIconPath);
if (syncTestIconSha256 === sha256File(prodIconPath)) {
  throw new Error("build/icons/sync-test.icns must differ from production build/icons/icon.icns");
}

const pkg = JSON.parse(fs.readFileSync(path.join(repoRoot, "package.json"), "utf8"));
const commitSha = runCapture("git", ["rev-parse", "HEAD"], { cwd: repoRoot });
const shortSha = commitSha.slice(0, 8);
const treeSha = runCapture("git", ["rev-parse", "HEAD^{tree}"], { cwd: repoRoot });
const gitStatusRaw = execFileSync("git", ["status", "--porcelain"], {
  cwd: repoRoot,
  encoding: "utf8",
  stdio: ["ignore", "pipe", "pipe"],
}).trimEnd();
const buildRelevantDirtyLines = gitStatusRaw
  .split("\n")
  .filter(Boolean)
  .filter((line) => !/^\?\? docs\/tests\/runs\/[^/]+\.md$/.test(line));
const gitDirty = buildRelevantDirtyLines.length > 0;
if (args["require-clean"] === "true" && gitDirty) {
  throw new Error(
    `Refusing to build sync-test candidate archive from a dirty git working tree:\n${buildRelevantDirtyLines.join("\n")}`,
  );
}

const syncTestOutDir = path.join(repoRoot, "out-sync-test");
const syncTestDistDir = path.join(repoRoot, "dist-electron-sync-test");
const syncTestNativeDir = path.join(syncTestOutDir, "native", rustTarget);
const syncTestCargoTargetDir = path.join(repoRoot, "target", "sync-test");
const stagedProfilePath = path.join(repoRoot, "build", "embedded.sync-test.provisionprofile");

// Clean dedicated sync-test staging directories only (never touching ordinary `out/` or `dist-electron/`).
fs.rmSync(syncTestOutDir, { recursive: true, force: true });
fs.rmSync(syncTestDistDir, { recursive: true, force: true });
fs.mkdirSync(syncTestNativeDir, { recursive: true });

// 2. Build release quill-node and quill-mcp with `--features macos-sync-test-app` into isolated target dir.
run(
  "npx",
  [
    "napi",
    "build",
    "--manifest-path",
    "crates/quill-node/Cargo.toml",
    "--target-dir",
    syncTestCargoTargetDir,
    "-o",
    syncTestNativeDir,
    "--target",
    rustTarget,
    "--release",
    "--features",
    "macos-sync-test-app",
  ],
  { cwd: repoRoot },
);

run(
  "cargo",
  [
    "build",
    "--release",
    "--manifest-path",
    "crates/quill-mcp/Cargo.toml",
    "--target-dir",
    syncTestCargoTargetDir,
    "--target",
    rustTarget,
    "--features",
    "macos-sync-test-app",
  ],
  { cwd: repoRoot },
);

const builtMcpPath = path.join(syncTestCargoTargetDir, rustTarget, "release", "quill-mcp");
const stagedMcpPath = path.join(syncTestNativeDir, "quill-mcp");
const stagedAddonPath = path.join(syncTestNativeDir, "index.node");
fs.copyFileSync(builtMcpPath, stagedMcpPath);
fs.chmodSync(stagedMcpPath, 0o755);

assertBinaryArch(stagedAddonPath, arch);
assertBinaryArch(stagedMcpPath, arch);
assertBinaryBuildVariant(stagedAddonPath, "macos_sync_test");
assertBinaryBuildVariant(stagedMcpPath, "macos_sync_test");

if (arch === (process.arch === "arm64" ? "arm64" : "x64")) {
  const mcpId = JSON.parse(runCapture(stagedMcpPath, ["--print-build-identity"]));
  if (
    mcpId.variant !== "macos_sync_test" ||
    mcpId.bundleId !== SYNC_TEST_PROFILE_POLICY.bundleId ||
    mcpId.icloudContainerId !== SYNC_TEST_PROFILE_POLICY.icloudContainerId ||
    mcpId.isSyncTestApp !== true
  ) {
    throw new Error(`Unexpected quill-mcp --print-build-identity output: ${JSON.stringify(mcpId)}`);
  }
}

// 3. Build isolated Electron main/preload/renderer bundles strictly into `out-sync-test/`.
run("npx", ["electron-vite", "build", "--config", "electron.vite.sync-test.config.ts"], {
  cwd: repoRoot,
});
assertMainBundleContentVariant(
  fs.readFileSync(path.join(syncTestOutDir, "main", "index.js"), "utf8"),
  "macos_sync_test",
  "out-sync-test/main/index.js",
);

const macOutDir =
  arch === "arm64"
    ? path.join(syncTestDistDir, "mac-arm64")
    : path.join(syncTestDistDir, "mac");
const appDir = path.join(macOutDir, `${SYNC_TEST_PROFILE_POLICY.productName}.app`);

// 4. Stage validated provisioning profile ONLY for this build via exclusive
//    creation (`wx`, never following symlinks or overwriting a pre-existing file)
//    and remove ONLY the file created by this run in `finally`.
if (realpathPreservingTail(sourceProfilePath) === realpathPreservingTail(stagedProfilePath)) {
  throw new Error(
    "Input --profile path must not point to the temporary staging path build/embedded.sync-test.provisionprofile",
  );
}
try {
  fs.lstatSync(stagedProfilePath);
  throw new Error(
    `Refusing to overwrite pre-existing file or symlink at ${stagedProfilePath}; remove it before building`,
  );
} catch (err) {
  if (err?.code !== "ENOENT") {
    throw err;
  }
}

const sourceProfileBytes = fs.readFileSync(sourceProfilePath);
let createdStagedProfile = false;
try {
  fs.writeFileSync(stagedProfilePath, sourceProfileBytes, { flag: "wx", mode: 0o600 });
  createdStagedProfile = true;

  run(
    "npx",
    [
      "electron-builder",
      "--config",
      "electron-builder.sync-test.ts",
      "--mac",
      "dir",
      `--${arch}`,
      "--publish",
      "never",
    ],
    { cwd: repoRoot },
  );

  // 5. Run full pack + signed entitlement + helper isolation + profile byte-match
  //    + leaf signer certificate membership verification.
  run(
    process.execPath,
    [
      "scripts/validate-pack.mjs",
      "--variant",
      "macos-sync-test",
      "--platform",
      "darwin",
      "--arch",
      arch,
      "--dist",
      syncTestDistDir,
      "--expect-provisioning-profile",
      "true",
      "--verify-signed",
      "true",
      "--source-profile",
      sourceProfilePath,
    ],
    { cwd: repoRoot },
  );
} finally {
  if (createdStagedProfile) {
    fs.unlinkSync(stagedProfilePath);
  }
}

const signedSummary = verifySignedMacBundle({
  appDir,
  variant: "macos_sync_test",
  sourceProfilePath,
});

// 6. Create private archive outside worktree and optionally notarize if authorized local creds exist.
const archiveName = `Quill-Sync-Test-${pkg.version}-${shortSha}-${arch}-mac.zip`;
const archiveDir = path.join(outputRoot, `${pkg.version}-${shortSha}-${arch}`);
const archivePath = path.join(archiveDir, archiveName);
archiveAppBundle(appDir, archivePath);

let notarized = false;
let notarizationStatus = "skipped_by_flag";
let notarizationReason = "Skipped via --skip-notarize";

if (!skipNotarize) {
  const method = detectLocalNotarizationMethod(process.env);
  if (!method) {
    notarizationStatus = "blocked_unconfigured";
    notarizationReason =
      "No authorized local notarytool credentials or QUILL_NOTARY_KEYCHAIN_PROFILE configured in environment; signed local app preserved without weakening Gatekeeper or extracting credentials.";
  } else {
    try {
      const submitArgs = ["notarytool", "submit", archivePath, "--wait"];
      if (method.kind === "keychain-profile") {
        submitArgs.push("--keychain-profile", method.profile);
      } else if (method.kind === "apple-id") {
        submitArgs.push(
          "--apple-id",
          process.env.APPLE_ID,
          "--password",
          process.env.APPLE_APP_SPECIFIC_PASSWORD,
          "--team-id",
          process.env.APPLE_TEAM_ID,
        );
      } else if (method.kind === "api-key") {
        submitArgs.push(
          "--key",
          process.env.APPLE_API_KEY,
          "--key-id",
          process.env.APPLE_API_KEY_ID,
          "--issuer",
          process.env.APPLE_API_ISSUER,
        );
      }
      run("/usr/bin/xcrun", submitArgs);
      run("/usr/bin/xcrun", ["stapler", "staple", appDir]);
      run("/usr/bin/xcrun", ["stapler", "validate", appDir]);
      run("/usr/bin/spctl", ["-a", "-t", "exec", "-vv", appDir]);
      // Re-archive after stapling so the private archive contains the stapled ticket.
      archiveAppBundle(appDir, archivePath);
      notarized = true;
      notarizationStatus = "notarized_and_stapled";
      notarizationReason = "Notarized with authorized local notarytool credentials and stapled.";
    } catch {
      notarized = false;
      notarizationStatus = "notarization_failed";
      notarizationReason =
        "Authorized local notarytool submission or stapling failed; preserved verified locally signed archive.";
    }
  }
}

const archiveSha256 = sha256File(archivePath);
const archiveSizeBytes = fs.statSync(archivePath).size;
const shaPath = `${archivePath}.sha256`;
fs.writeFileSync(shaPath, `${archiveSha256}  ${archiveName}\n`, "utf8");

const manifest = {
  productName: SYNC_TEST_PROFILE_POLICY.productName,
  variant: SYNC_TEST_PROFILE_POLICY.variant,
  version: pkg.version,
  arch,
  commitSha,
  treeSha,
  gitDirty,
  bundleId: signedSummary.bundleId,
  teamId: signedSummary.teamId,
  icloudContainerId: SYNC_TEST_PROFILE_POLICY.icloudContainerId,
  iconFile: "Contents/Resources/icon.icns",
  iconSha256: syncTestIconSha256,
  helperCount: signedSummary.helperCount,
  restrictedEntitlements: signedSummary.restrictedEntitlements,
  notarized,
  notarizationStatus,
  notarizationReason,
  archivePath,
  archiveName,
  archiveSha256,
  archiveSizeBytes,
  launchInstructions: {
    prepareHome:
      'TEST_HOME=$(mktemp -d /tmp/quill-sync-test-home.XXXXXX) && mkdir -p "$TEST_HOME/Library/Application Support" "$TEST_HOME/Library/Logs" "$TEST_HOME/.codex" "$TEST_HOME/.codex-sqlite" && echo "$TEST_HOME"',
    extract: `ditto -x -k "${archivePath}" "$DEST_DIR"`,
    probe:
      'HOME="$TEST_HOME" CFFIXED_USER_HOME="$TEST_HOME" CODEX_HOME="$TEST_HOME/.codex" CODEX_SQLITE_HOME="$TEST_HOME/.codex-sqlite" "$DEST_DIR/Quill Sync Test.app/Contents/MacOS/Quill Sync Test" --probe-icloud-container',
    launch:
      'HOME="$TEST_HOME" CFFIXED_USER_HOME="$TEST_HOME" CODEX_HOME="$TEST_HOME/.codex" CODEX_SQLITE_HOME="$TEST_HOME/.codex-sqlite" "$DEST_DIR/Quill Sync Test.app/Contents/MacOS/Quill Sync Test"',
    restartNote:
      "Reuse the same TEST_HOME path across restarts on a Mac so the isolated test library, device.json, and secrets.db persist; keep CODEX_HOME and CODEX_SQLITE_HOME under TEST_HOME so the first-run AI setup dialog never touches the host user's Codex state.",
  },
};

const manifestPath = `${archivePath}.manifest.json`;
fs.writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`, "utf8");

console.log(JSON.stringify(manifest, null, 2));
