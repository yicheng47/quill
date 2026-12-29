import { Buffer } from "node:buffer";
import { execFileSync, spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export const STANDARD_BINARY_IDENTITY_MARKER =
  "QUILL_BUILD_IDENTITY_V1:variant=standard;bundle_id=com.wycstudios.quill;container_id=iCloud.com.wycstudios.quill";

export const NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER =
  "QUILL_BUILD_IDENTITY_V1:variant=macos_nightly_icloud;bundle_id=com.wycstudios.quill;container_id=iCloud.com.wycstudios.quill";

export const SYNC_TEST_BINARY_IDENTITY_MARKER =
  "QUILL_BUILD_IDENTITY_V1:variant=macos_sync_test;bundle_id=com.wycstudios.quill.test;container_id=iCloud.com.wycstudios.quill.test";

export const STANDARD_MAIN_BUNDLE_MARKER =
  "QUILL_MAIN_BUNDLE_V1:variant=standard;bundle_id=com.wycstudios.quill";

export const NIGHTLY_ICLOUD_MAIN_BUNDLE_MARKER =
  "QUILL_MAIN_BUNDLE_V1:variant=macos_nightly_icloud;bundle_id=com.wycstudios.quill";

export const SYNC_TEST_MAIN_BUNDLE_MARKER =
  "QUILL_MAIN_BUNDLE_V1:variant=macos_sync_test;bundle_id=com.wycstudios.quill.test";

export const STANDARD_PROFILE_POLICY = Object.freeze({
  variant: "standard",
  productName: "Quill",
  bundleId: "com.wycstudios.quill",
  teamId: "49B2V2W538",
  icloudContainerId: "iCloud.com.wycstudios.quill",
});

export const MACOS_NIGHTLY_ICLOUD_PROFILE_POLICY = Object.freeze({
  variant: "macos_nightly_icloud",
  productName: "Quill",
  bundleId: "com.wycstudios.quill",
  teamId: "49B2V2W538",
  icloudContainerId: "iCloud.com.wycstudios.quill",
});

export const SYNC_TEST_PROFILE_POLICY = Object.freeze({
  variant: "macos_sync_test",
  productName: "Quill Sync Test",
  bundleId: "com.wycstudios.quill.test",
  teamId: "49B2V2W538",
  icloudContainerId: "iCloud.com.wycstudios.quill.test",
});

const RESTRICTED_PREFIXES = [
  "com.apple.developer.icloud",
  "com.apple.developer.ubiquity",
  "com.apple.application-identifier",
  "com.apple.developer.team-identifier",
];

function arraysEqual(a, b) {
  return Array.isArray(a) && Array.isArray(b) && a.length === b.length && a.every((v, i) => v === b[i]);
}

const BINARY_MARKERS_BY_VARIANT = Object.freeze({
  standard: STANDARD_BINARY_IDENTITY_MARKER,
  macos_nightly_icloud: NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER,
  macos_sync_test: SYNC_TEST_BINARY_IDENTITY_MARKER,
});

export function assertBinaryBuildVariant(binaryPath, expectedVariant) {
  if (!Object.prototype.hasOwnProperty.call(BINARY_MARKERS_BY_VARIANT, expectedVariant)) {
    throw new Error(`Unsupported build variant: ${expectedVariant}`);
  }
  const bytes = fs.readFileSync(binaryPath);
  const expectedMarker = Buffer.from(BINARY_MARKERS_BY_VARIANT[expectedVariant], "utf8");

  for (const [otherVariant, marker] of Object.entries(BINARY_MARKERS_BY_VARIANT)) {
    if (otherVariant === expectedVariant) continue;
    if (bytes.includes(Buffer.from(marker, "utf8"))) {
      throw new Error(
        `Binary build-variant cross-contamination in ${binaryPath}: found forbidden marker for ${otherVariant} (expected ${expectedVariant})`,
      );
    }
  }
  if (!bytes.includes(expectedMarker)) {
    throw new Error(
      `Binary build-variant mismatch in ${binaryPath}: missing expected ${expectedVariant} identity marker`,
    );
  }
}

export function assertMainBundleContentVariant(content, expectedVariant, label = "out/main/index.js") {
  if (expectedVariant === "macos_sync_test") {
    for (const forbidden of [STANDARD_MAIN_BUNDLE_MARKER, NIGHTLY_ICLOUD_MAIN_BUNDLE_MARKER]) {
      if (content.includes(forbidden)) {
        throw new Error(`${label} unexpectedly contains non-sync-test main bundle marker`);
      }
    }
    for (const required of [
      "macos_sync_test",
      "com.wycstudios.quill.test",
      "iCloud.com.wycstudios.quill.test",
      "Quill Sync Test",
    ]) {
      if (!content.includes(required)) {
        throw new Error(`${label} missing expected sync-test identity token "${required}"`);
      }
    }
    return;
  }

  if (expectedVariant === "macos_nightly_icloud") {
    for (const forbidden of [
      STANDARD_MAIN_BUNDLE_MARKER,
      SYNC_TEST_MAIN_BUNDLE_MARKER,
      "__QUILL_APP_VARIANT__:\"macos_sync_test\"",
      "variant:\"macos_sync_test\"",
      "variant: \"macos_sync_test\"",
      "__QUILL_APP_VARIANT__:\"standard\"",
      "variant:\"standard\"",
      "variant: \"standard\"",
    ]) {
      if (content.includes(forbidden)) {
        throw new Error(`${label} unexpectedly contains mismatched variant token "${forbidden}"`);
      }
    }
    for (const required of [
      NIGHTLY_ICLOUD_MAIN_BUNDLE_MARKER,
      "com.wycstudios.quill",
      "iCloud.com.wycstudios.quill",
    ]) {
      if (!content.includes(required)) {
        throw new Error(`${label} missing expected macos_nightly_icloud identity token "${required}"`);
      }
    }
    return;
  }

  if (expectedVariant === "standard") {
    for (const forbidden of [
      SYNC_TEST_MAIN_BUNDLE_MARKER,
      NIGHTLY_ICLOUD_MAIN_BUNDLE_MARKER,
      "__QUILL_APP_VARIANT__:\"macos_sync_test\"",
      "variant:\"macos_sync_test\"",
      "variant: \"macos_sync_test\"",
      "__QUILL_APP_VARIANT__:\"macos_nightly_icloud\"",
      "variant:\"macos_nightly_icloud\"",
      "variant: \"macos_nightly_icloud\"",
    ]) {
      if (content.includes(forbidden)) {
        throw new Error(`${label} unexpectedly appears compiled for non-standard variant (${forbidden})`);
      }
    }
    if (content.includes("QUILL_MAIN_BUNDLE_V1:") && !content.includes(STANDARD_MAIN_BUNDLE_MARKER)) {
      throw new Error(`${label} missing expected standard main bundle marker`);
    }
    // In electron-vite production builds, the compiled define replaces
    // `__QUILL_APP_VARIANT__` with `"standard"` and dead-code-eliminates the
    // `macos_sync_test` branch inside `resolveCompiledBuildIdentity`.
    if (content.includes("Quill Sync Test product name mismatch") && !content.includes('"standard"')) {
      throw new Error(`${label} missing compiled standard build variant`);
    }
    return;
  }

  throw new Error(`Unsupported build variant: ${expectedVariant}`);
}

export function validateProvisioningProfileMetadata(meta, policy, now = new Date()) {
  if (!meta || typeof meta !== "object") {
    throw new Error("Provisioning profile metadata is missing or invalid");
  }

  if (typeof meta.expirationDate !== "string" || meta.expirationDate.length === 0) {
    throw new Error("Provisioning profile is missing ExpirationDate");
  }
  const expiresAt = new Date(meta.expirationDate);
  if (Number.isNaN(expiresAt.getTime())) {
    throw new Error("Provisioning profile ExpirationDate is invalid");
  }
  if (expiresAt.getTime() <= now.getTime()) {
    throw new Error("Provisioning profile is expired");
  }

  if (!Array.isArray(meta.platforms) || !meta.platforms.includes("OSX")) {
    throw new Error("Provisioning profile does not target macOS (OSX)");
  }

  if (typeof meta.developerCertificateCount !== "number" || meta.developerCertificateCount < 1) {
    throw new Error("Provisioning profile contains no DeveloperCertificates");
  }

  const ent = meta.entitlements;
  if (!ent || typeof ent !== "object") {
    throw new Error("Provisioning profile is missing Entitlements dictionary");
  }

  const expectedAppId = `${policy.teamId}.${policy.bundleId}`;
  if (ent["com.apple.application-identifier"] !== expectedAppId) {
    throw new Error(
      `Provisioning profile application-identifier mismatch: expected ${expectedAppId}`,
    );
  }
  if (ent["com.apple.developer.team-identifier"] !== policy.teamId) {
    throw new Error(
      `Provisioning profile team-identifier mismatch: expected ${policy.teamId}`,
    );
  }

  const expectedContainers = [policy.icloudContainerId];
  if (!arraysEqual(ent["com.apple.developer.icloud-container-identifiers"], expectedContainers)) {
    throw new Error(
      `Provisioning profile icloud-container-identifiers must equal [${policy.icloudContainerId}]`,
    );
  }
  if (!arraysEqual(ent["com.apple.developer.ubiquity-container-identifiers"], expectedContainers)) {
    throw new Error(
      `Provisioning profile ubiquity-container-identifiers must equal [${policy.icloudContainerId}]`,
    );
  }

  const services = ent["com.apple.developer.icloud-services"];
  const servicesOk =
    services === "*" ||
    (Array.isArray(services) && services.length > 0 && services.includes("CloudDocuments"));
  if (!servicesOk) {
    throw new Error("Provisioning profile does not authorize CloudDocuments iCloud service");
  }

  const envVal = ent["com.apple.developer.icloud-container-environment"];
  const envOk =
    envVal === "Production" || (Array.isArray(envVal) && envVal.includes("Production"));
  if (!envOk) {
    throw new Error("Provisioning profile does not authorize Production iCloud environment");
  }

  if (policy.variant === "macos_sync_test") {
    const icloudList = ent["com.apple.developer.icloud-container-identifiers"];
    const ubiquityList = ent["com.apple.developer.ubiquity-container-identifiers"];
    if (
      icloudList.includes("iCloud.com.wycstudios.quill") ||
      ubiquityList.includes("iCloud.com.wycstudios.quill")
    ) {
      throw new Error("Sync-test provisioning profile must never authorize the production container");
    }
  } else {
    const icloudList = ent["com.apple.developer.icloud-container-identifiers"];
    const ubiquityList = ent["com.apple.developer.ubiquity-container-identifiers"];
    if (
      icloudList.includes("iCloud.com.wycstudios.quill.test") ||
      ubiquityList.includes("iCloud.com.wycstudios.quill.test")
    ) {
      throw new Error("Standard/Nightly provisioning profile must never authorize the sync-test container");
    }
  }
}

export function decodeProvisioningProfileMetadata(profilePath) {
  let stat;
  try {
    stat = fs.lstatSync(profilePath);
  } catch {
    throw new Error("Provisioning profile file not found");
  }
  if (stat.isSymbolicLink() || !stat.isFile() || stat.size === 0) {
    throw new Error("Provisioning profile must be a non-empty regular file (not a symlink)");
  }

  let plistXml;
  try {
    plistXml = execFileSync("/usr/bin/security", ["cms", "-D", "-i", profilePath], {
      stdio: ["ignore", "pipe", "ignore"],
    });
  } catch {
    throw new Error("Failed to decode CMS-signed provisioning profile");
  }

  const pyScript = `
import datetime, hashlib, json, plistlib, sys
pl = plistlib.loads(sys.stdin.buffer.read())
exp = pl.get("ExpirationDate")
if isinstance(exp, datetime.datetime):
    if exp.tzinfo is None:
        exp = exp.replace(tzinfo=datetime.timezone.utc)
    exp_iso = exp.isoformat()
else:
    exp_iso = None
raw_ent = pl.get("Entitlements") or {}
safe_ent = {}
for k, v in raw_ent.items():
    if isinstance(v, (str, bool, int)):
        safe_ent[k] = v
    elif isinstance(v, list) and all(isinstance(x, str) for x in v):
        safe_ent[k] = v
certs = pl.get("DeveloperCertificates") or []
cert_digests = [
    hashlib.sha256(c).hexdigest()
    for c in certs
    if isinstance(c, (bytes, bytearray)) and len(c) > 0
]
platforms = pl.get("Platform") or []
out = {
    "expirationDate": exp_iso,
    "platforms": [p for p in platforms if isinstance(p, str)],
    "developerCertificateCount": len(cert_digests),
    "developerCertificateSha256s": cert_digests,
    "entitlements": safe_ent,
}
sys.stdout.write(json.dumps(out))
`;

  let parsedJson;
  try {
    parsedJson = execFileSync("/usr/bin/python3", ["-c", pyScript], {
      input: plistXml,
      encoding: "utf8",
      stdio: ["pipe", "pipe", "ignore"],
    });
  } catch {
    throw new Error("Failed to parse decoded provisioning profile plist");
  }

  return JSON.parse(parsedJson);
}

export function validateProvisioningProfileFile(profilePath, policy, now = new Date()) {
  const meta = decodeProvisioningProfileMetadata(profilePath);
  validateProvisioningProfileMetadata(meta, policy, now);
  return meta;
}

export function sha256File(filePath) {
  const hash = crypto.createHash("sha256");
  hash.update(fs.readFileSync(filePath));
  return hash.digest("hex");
}

function readCodesignMeta(targetPath) {
  const res = spawnSync("/usr/bin/codesign", ["-dvv", targetPath], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  });
  if (res.status !== 0) {
    throw new Error(`codesign -dvv failed for ${targetPath}`);
  }
  const stderr = res.stderr || "";
  const identifier = /^Identifier=(.+)$/m.exec(stderr)?.[1]?.trim() ?? "";
  const teamId = /^TeamIdentifier=(.+)$/m.exec(stderr)?.[1]?.trim() ?? "";
  const authorities = Array.from(stderr.matchAll(/^Authority=(.+)$/gm)).map((m) => m[1].trim());
  const signature = /^Signature=(.+)$/m.exec(stderr)?.[1]?.trim() ?? "";
  return { identifier, teamId, authorities, signature };
}

function readCodesignEntitlements(targetPath) {
  const raw = execFileSync(
    "/usr/bin/codesign",
    ["-d", "--entitlements", "-", "--xml", targetPath],
    { stdio: ["ignore", "pipe", "ignore"] },
  );
  if (!raw || raw.toString("utf8").trim().length === 0) {
    return {};
  }
  const json = execFileSync(
    "/usr/bin/python3",
    [
      "-c",
      `import json, plistlib, sys
raw = sys.stdin.buffer.read()
data = plistlib.loads(raw) if raw.strip() else {}
sys.stdout.write(json.dumps(data))`,
    ],
    { input: raw, encoding: "utf8", stdio: ["pipe", "pipe", "ignore"] },
  );
  return JSON.parse(json);
}

function isRestrictedKey(key) {
  return RESTRICTED_PREFIXES.some((prefix) => key.startsWith(prefix));
}

export function assertLeafCertificateInProfile(leafSha256, profileMeta, label = "signed bundle") {
  if (typeof leafSha256 !== "string" || !/^[0-9a-f]{64}$/.test(leafSha256)) {
    throw new Error(`Invalid leaf signing certificate digest for ${label}`);
  }
  const allowed = profileMeta?.developerCertificateSha256s;
  if (!Array.isArray(allowed) || allowed.length === 0) {
    throw new Error("Provisioning profile has no DeveloperCertificates digests to verify signer against");
  }
  if (!allowed.includes(leafSha256)) {
    throw new Error(
      `Signing leaf certificate for ${label} is not authorized by the embedded provisioning profile`,
    );
  }
}

export function extractSignedLeafCertificateSha256(targetPath) {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "quill-cert-verify-"));
  try {
    const prefix = path.join(tmpDir, "cert-");
    const res = spawnSync("/usr/bin/codesign", ["-d", `--extract-certificates=${prefix}`, targetPath], {
      stdio: ["ignore", "ignore", "ignore"],
    });
    if (res.status !== 0) {
      throw new Error(`Failed to extract signing certificate chain from ${targetPath}`);
    }
    const leafPath = `${prefix}0`;
    if (!fs.existsSync(leafPath) || fs.statSync(leafPath).size === 0) {
      throw new Error(`Missing extracted leaf signing certificate for ${targetPath}`);
    }
    return sha256File(leafPath);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

export function verifySignedMacBundle({
  appDir,
  variant = "standard",
  sourceProfilePath,
}) {
  const policy =
    variant === "macos_sync_test"
      ? SYNC_TEST_PROFILE_POLICY
      : variant === "macos_nightly_icloud"
        ? MACOS_NIGHTLY_ICLOUD_PROFILE_POLICY
        : STANDARD_PROFILE_POLICY;

  execFileSync("/usr/bin/codesign", ["--verify", "--deep", "--strict", "--verbose=2", appDir], {
    stdio: ["ignore", "ignore", "pipe"],
  });

  const helperPrefix = `${policy.productName} Helper`;
  const frameworksDir = path.join(appDir, "Contents", "Frameworks");
  const helpers = fs.existsSync(frameworksDir)
    ? fs
        .readdirSync(frameworksDir)
        .filter((entry) => entry.startsWith(helperPrefix) && entry.endsWith(".app"))
        .sort()
        .map((entry) => path.join(frameworksDir, entry))
    : [];
  if (helpers.length < 4) {
    throw new Error(
      `Expected at least 4 "${helperPrefix}*.app" bundles under ${frameworksDir}, found ${helpers.length}`,
    );
  }

  const nativeBinaries = [
    path.join(appDir, "Contents", "Resources", "quill-mcp"),
    path.join(appDir, "Contents", "Resources", "libpdfium.dylib"),
    path.join(appDir, "Contents", "Resources", "quill-node", "index.node"),
  ];

  const mainMeta = readCodesignMeta(appDir);
  if (mainMeta.identifier !== policy.bundleId) {
    throw new Error(
      `Signed main app Identifier mismatch: expected ${policy.bundleId}, got ${mainMeta.identifier}`,
    );
  }
  if (mainMeta.teamId !== policy.teamId) {
    throw new Error(
      `Signed main app TeamIdentifier mismatch: expected ${policy.teamId}, got ${mainMeta.teamId}`,
    );
  }
  if (
    mainMeta.signature === "adhoc" ||
    !mainMeta.authorities.some((a) => a.startsWith("Developer ID Application:"))
  ) {
    throw new Error("Signed main app must use a Developer ID Application signing identity");
  }

  for (const target of [...helpers, ...nativeBinaries]) {
    const meta = readCodesignMeta(target);
    if (meta.teamId !== policy.teamId) {
      throw new Error(
        `TeamIdentifier mismatch on ${target}: expected ${policy.teamId}, got ${meta.teamId}`,
      );
    }
    if (
      meta.signature === "adhoc" ||
      !meta.authorities.some((a) => a.startsWith("Developer ID Application:"))
    ) {
      throw new Error(`Target ${target} must use a Developer ID Application signing identity`);
    }
  }

  const mainEntitlements = readCodesignEntitlements(appDir);
  const actualRestricted = Object.fromEntries(
    Object.entries(mainEntitlements)
      .filter(([k]) => isRestrictedKey(k))
      .sort(([a], [b]) => a.localeCompare(b)),
  );
  const expectedRestricted = {
    "com.apple.application-identifier": `${policy.teamId}.${policy.bundleId}`,
    "com.apple.developer.icloud-container-environment": "Production",
    "com.apple.developer.icloud-container-identifiers": [policy.icloudContainerId],
    "com.apple.developer.icloud-services": ["CloudDocuments"],
    "com.apple.developer.team-identifier": policy.teamId,
    "com.apple.developer.ubiquity-container-identifiers": [policy.icloudContainerId],
  };

  if (JSON.stringify(actualRestricted) !== JSON.stringify(expectedRestricted)) {
    throw new Error(
      `Main app restricted entitlements mismatch: expected ${JSON.stringify(expectedRestricted)}, got ${JSON.stringify(actualRestricted)}`,
    );
  }

  for (const target of [...helpers, ...nativeBinaries]) {
    const ent = readCodesignEntitlements(target);
    const forbidden = Object.keys(ent).filter(isRestrictedKey);
    if (forbidden.length > 0) {
      throw new Error(
        `Isolated target ${target} must not carry restricted entitlements: ${forbidden.join(", ")}`,
      );
    }
  }

  const embeddedProfilePath = path.join(appDir, "Contents", "embedded.provisionprofile");
  const profileMeta = validateProvisioningProfileFile(embeddedProfilePath, policy);
  if (sourceProfilePath) {
    if (sha256File(embeddedProfilePath) !== sha256File(sourceProfilePath)) {
      throw new Error("Embedded provisioning profile does not byte-match the validated source profile");
    }
  }

  // Verify the actual leaf Developer ID certificate signing the main app,
  // every helper, and every bundled native binary is an explicit member of
  // the embedded provisioning profile's DeveloperCertificates DER list.
  const mainLeafSha = extractSignedLeafCertificateSha256(appDir);
  assertLeafCertificateInProfile(mainLeafSha, profileMeta, appDir);
  for (const target of [...helpers, ...nativeBinaries]) {
    const targetLeafSha = extractSignedLeafCertificateSha256(target);
    assertLeafCertificateInProfile(targetLeafSha, profileMeta, target);
  }

  for (const helper of helpers) {
    const helperProfile = path.join(helper, "Contents", "embedded.provisionprofile");
    if (fs.existsSync(helperProfile)) {
      throw new Error(`Helper bundle must not contain an embedded provisioning profile: ${helperProfile}`);
    }
  }

  return {
    bundleId: mainMeta.identifier,
    teamId: mainMeta.teamId,
    helperCount: helpers.length,
    restrictedEntitlements: actualRestricted,
  };
}
