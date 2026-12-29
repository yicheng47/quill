import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { MacUpdater } from "electron-updater/out/MacUpdater";
import { assertBinaryArch, detectBinaryArchs } from "../../scripts/binary-arch.mjs";
import { mergeMacUpdateYml, verifyMergedMacUpdateYml } from "../../scripts/merge-mac-update-yml.mjs";
import {
  MAC_BASE_ENTITLEMENTS_PATH,
  MAC_ICLOUD_ENTITLEMENTS_PATH,
  MAC_INHERIT_ENTITLEMENTS_PATH,
  MAC_SYNC_TEST_ENTITLEMENTS_PATH,
  PROVISIONING_PROFILE_PATH,
  SYNC_TEST_PROVISIONING_PROFILE_PATH,
  isMacSigningDisabled,
  isStrictNightlyVersion,
  resolveMacBundleVersion,
  resolveMacNightlySigningConfig,
  resolveMacSigningConfig,
  resolveMacSyncTestSigningConfig,
  resolveNativeBundleSources,
  resolveNightlyMacNativeBundleSources,
  resolveSyncTestNativeBundleSources,
} from "./artifacts";
import {
  MACOS_NIGHTLY_ICLOUD_PROFILE_POLICY,
  NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER,
  NIGHTLY_ICLOUD_MAIN_BUNDLE_MARKER,
  STANDARD_BINARY_IDENTITY_MARKER,
  STANDARD_MAIN_BUNDLE_MARKER,
  STANDARD_PROFILE_POLICY,
  SYNC_TEST_BINARY_IDENTITY_MARKER,
  SYNC_TEST_MAIN_BUNDLE_MARKER,
  SYNC_TEST_PROFILE_POLICY,
  assertBinaryBuildVariant,
  assertLeafCertificateInProfile,
  assertMainBundleContentVariant,
  validateProvisioningProfileMetadata,
} from "../../scripts/sync-test-profile.mjs";

const tempDirs: string[] = [];

function makeTempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "quill-pack-test-"));
  tempDirs.push(dir);
  return dir;
}

function makeMachoHeader(cpuType: number): Buffer {
  const buf = Buffer.alloc(32);
  buf.writeUInt32LE(0xfeedfacf, 0);
  buf.writeUInt32LE(cpuType, 4);
  return buf;
}

function makePeHeader(machine: number): Buffer {
  const buf = Buffer.alloc(128);
  buf[0] = 0x4d; // M
  buf[1] = 0x5a; // Z
  buf.writeUInt32LE(0x40, 0x3c);
  buf.write("PE\0\0", 0x40, "ascii");
  buf.writeUInt16LE(machine, 0x44);
  return buf;
}

afterEach(() => {
  while (tempDirs.length > 0) {
    fs.rmSync(tempDirs.pop()!, { recursive: true, force: true });
  }
});

describe("binary-arch", () => {
  it("detects thin Mach-O arm64/x64 and Windows PE x64 headers", () => {
    expect(detectBinaryArchs(makeMachoHeader(0x0100000c))).toEqual(["arm64"]);
    expect(detectBinaryArchs(makeMachoHeader(0x01000007))).toEqual(["x64"]);
    expect(detectBinaryArchs(makePeHeader(0x8664))).toEqual(["x64"]);
  });

  it("rejects mismatched binary architectures", () => {
    const dir = makeTempDir();
    const arm64File = path.join(dir, "libpdfium.dylib");
    fs.writeFileSync(arm64File, makeMachoHeader(0x0100000c));

    expect(assertBinaryArch(arm64File, "arm64")).toEqual(["arm64"]);
    expect(() => assertBinaryArch(arm64File, "x64")).toThrow(/Binary architecture mismatch/);
  });
});

describe("resolveNativeBundleSources", () => {
  it("resolves target-specific x64 macOS artifacts and rejects arm64 cross-contamination", () => {
    const repo = makeTempDir();
    const x64Node = path.join(repo, "out", "native", "x86_64-apple-darwin", "index.node");
    const x64Mcp = path.join(repo, "target", "x86_64-apple-darwin", "release", "quill-mcp");
    const x64Pdfium = path.join(
      repo,
      "crates",
      "quill-core",
      "binaries",
      "macos-x86_64",
      "libpdfium.dylib",
    );
    const arm64Pdfium = path.join(
      repo,
      "crates",
      "quill-core",
      "binaries",
      "macos",
      "libpdfium.dylib",
    );
    const dictDb = path.join(repo, "crates", "quill-core", "resources", "dict.db");

    for (const p of [x64Node, x64Mcp, x64Pdfium, arm64Pdfium, dictDb]) {
      fs.mkdirSync(path.dirname(p), { recursive: true });
    }
    fs.writeFileSync(x64Node, makeMachoHeader(0x01000007));
    fs.writeFileSync(x64Mcp, makeMachoHeader(0x01000007));
    fs.writeFileSync(x64Pdfium, makeMachoHeader(0x01000007));
    // Even if `binaries/macos/libpdfium.dylib` holds arm64 from a prior build, x64 must ignore it.
    fs.writeFileSync(arm64Pdfium, makeMachoHeader(0x0100000c));
    fs.writeFileSync(dictDb, "SQLite format 3\0");

    const resolved = resolveNativeBundleSources(repo, "darwin", "x64", {
      hostPlatform: "darwin",
      hostArch: "arm64",
    });
    expect(resolved.nodeAddon).toBe(x64Node);
    expect(resolved.mcpBinary).toBe(x64Mcp);
    expect(resolved.pdfiumLib).toBe(x64Pdfium);
    expect(resolved.dictDb).toBe(dictDb);

    // If `macos-x86_64/libpdfium.dylib` is overwritten by arm64, resolution fails loudly.
    fs.writeFileSync(x64Pdfium, makeMachoHeader(0x0100000c));
    expect(() =>
      resolveNativeBundleSources(repo, "darwin", "x64", {
        hostPlatform: "darwin",
        hostArch: "arm64",
      }),
    ).toThrow(/Binary architecture mismatch/);
  });

  it("never falls back to host target/release/quill-mcp on macOS x64 cross-builds", () => {
    const repo = makeTempDir();
    const hostReleaseMcp = path.join(repo, "target", "release", "quill-mcp");
    const x64Node = path.join(repo, "crates", "quill-node", "index.node");
    const x64Pdfium = path.join(
      repo,
      "crates",
      "quill-core",
      "binaries",
      "macos-x86_64",
      "libpdfium.dylib",
    );
    for (const p of [hostReleaseMcp, x64Node, x64Pdfium]) {
      fs.mkdirSync(path.dirname(p), { recursive: true });
    }
    fs.writeFileSync(hostReleaseMcp, makeMachoHeader(0x0100000c));
    fs.writeFileSync(x64Node, makeMachoHeader(0x01000007));
    fs.writeFileSync(x64Pdfium, makeMachoHeader(0x01000007));

    expect(() =>
      resolveNativeBundleSources(repo, "darwin", "x64", {
        hostPlatform: "darwin",
        hostArch: "arm64",
      }),
    ).toThrow(/Missing quill-mcp binary for x86_64-apple-darwin/);
  });

  it("allows dict-test.db fallback only when allowDebugFallback is true", () => {
    const repo = makeTempDir();
    const arm64Node = path.join(repo, "crates", "quill-node", "index.node");
    const arm64Mcp = path.join(repo, "target", "release", "quill-mcp");
    const arm64Pdfium = path.join(
      repo,
      "crates",
      "quill-core",
      "binaries",
      "macos-aarch64",
      "libpdfium.dylib",
    );
    const dictTestDb = path.join(repo, "crates", "quill-core", "resources", "dict-test.db");

    for (const p of [arm64Node, arm64Mcp, arm64Pdfium, dictTestDb]) {
      fs.mkdirSync(path.dirname(p), { recursive: true });
    }
    fs.writeFileSync(arm64Node, makeMachoHeader(0x0100000c));
    fs.writeFileSync(arm64Mcp, makeMachoHeader(0x0100000c));
    fs.writeFileSync(arm64Pdfium, makeMachoHeader(0x0100000c));
    fs.writeFileSync(dictTestDb, "fixture");

    expect(() =>
      resolveNativeBundleSources(repo, "darwin", "arm64", {
        hostPlatform: "darwin",
        hostArch: "arm64",
      }),
    ).toThrow(/Missing built-in dictionary database/);

    const resolved = resolveNativeBundleSources(repo, "darwin", "arm64", {
      hostPlatform: "darwin",
      hostArch: "arm64",
      allowDebugFallback: true,
    });
    expect(resolved.dictDb).toBe(dictTestDb);
  });
});

class TestableMacUpdater extends MacUpdater {
  static filterByArch = MacUpdater.filterFilesForArch;
}

describe("mergeMacUpdateYml", () => {
  const arm64Yml = `version: 2.0.0-nightly.202611171930
files:
  - url: Quill-2.0.0-nightly.202611171930-arm64-mac.zip
    sha512: arm64ZipSha
    size: 100
  - url: Quill-2.0.0-nightly.202611171930-arm64.dmg
    sha512: arm64DmgSha
    size: 110
path: Quill-2.0.0-nightly.202611171930-arm64-mac.zip
sha512: arm64ZipSha
releaseDate: '2026-11-17T19:30:00.000Z'
`;

  const x64Yml = `version: 2.0.0-nightly.202611171930
files:
  - url: Quill-2.0.0-nightly.202611171930-x64-mac.zip
    sha512: x64ZipSha
    size: 200
  - url: Quill-2.0.0-nightly.202611171930-x64.dmg
    sha512: x64DmgSha
    size: 210
path: Quill-2.0.0-nightly.202611171930-x64-mac.zip
sha512: x64ZipSha
releaseDate: '2026-11-17T19:31:00.000Z'
`;

  it("merges arm64 and x64 latest-mac.yml with zips first and MacUpdater arch compatibility", () => {
    const mergedText = mergeMacUpdateYml(arm64Yml, x64Yml);
    const merged = verifyMergedMacUpdateYml(mergedText, "2.0.0-nightly.202611171930");

    expect(merged.files.map((f) => f.url)).toEqual([
      "Quill-2.0.0-nightly.202611171930-x64-mac.zip",
      "Quill-2.0.0-nightly.202611171930-arm64-mac.zip",
      "Quill-2.0.0-nightly.202611171930-x64.dmg",
      "Quill-2.0.0-nightly.202611171930-arm64.dmg",
    ]);
    expect(merged.path).toBe("Quill-2.0.0-nightly.202611171930-x64-mac.zip");
    expect(merged.sha512).toBe("x64ZipSha");
    expect(merged.releaseDate).toBe("2026-11-17T19:31:00.000Z");

    const resolved = merged.files.map((info) => ({
      url: new URL(`https://example.com/${info.url}`),
      info,
    }));
    expect(TestableMacUpdater.filterByArch(resolved, true).map((f) => f.info.url)).toEqual([
      "Quill-2.0.0-nightly.202611171930-arm64-mac.zip",
      "Quill-2.0.0-nightly.202611171930-arm64.dmg",
    ]);
    expect(TestableMacUpdater.filterByArch(resolved, false).map((f) => f.info.url)).toEqual([
      "Quill-2.0.0-nightly.202611171930-x64-mac.zip",
      "Quill-2.0.0-nightly.202611171930-x64.dmg",
    ]);
  });

  it("rejects mismatched versions when merging", () => {
    const other = x64Yml.replaceAll("2.0.0-nightly.202611171930", "2.0.0-nightly.202611171935");
    expect(() => mergeMacUpdateYml(arm64Yml, other)).toThrow(/mismatched versions/);
  });
});

describe("resolveMacBundleVersion", () => {
  it("keeps 1-to-3-component numeric CFBundleVersion across stable, rc, and nightly semver strings", () => {
    const cases: Array<[string, string]> = [
      ["2.0.0", "2.0.0"],
      ["2.0.0-rc.1", "2.0.0"],
      ["2.0.0-nightly.202611171145", "20261117.1145"],
    ];
    for (const [semver, expected] of cases) {
      const actual = resolveMacBundleVersion(semver);
      expect(actual).toBe(expected);
      expect(actual).toMatch(/^\d+(?:\.\d+){0,2}$/);
      expect(actual.length).toBeLessThanOrEqual(18);
    }
  });
});

describe("resolveMacSigningConfig", () => {
  it("uses base entitlements and omits provisioning profile when profile is absent", () => {
    const repo = makeTempDir();
    const resolved = resolveMacSigningConfig(repo, {});
    expect(resolved).toEqual({
      entitlements: MAC_BASE_ENTITLEMENTS_PATH,
      entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
      useIcloudEntitlements: false,
    });
    expect(resolved.provisioningProfile).toBeUndefined();
  });

  it("uses iCloud entitlements and embeds provisioning profile when non-empty profile is present and signing is enabled", () => {
    const repo = makeTempDir();
    const profilePath = path.join(repo, PROVISIONING_PROFILE_PATH);
    fs.mkdirSync(path.dirname(profilePath), { recursive: true });
    fs.writeFileSync(profilePath, "stub-profile-bytes");

    const resolved = resolveMacSigningConfig(repo, {});
    expect(resolved).toEqual({
      entitlements: MAC_ICLOUD_ENTITLEMENTS_PATH,
      entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
      provisioningProfile: PROVISIONING_PROFILE_PATH,
      useIcloudEntitlements: true,
    });
  });

  it("ignores empty provisioning profile files", () => {
    const repo = makeTempDir();
    const profilePath = path.join(repo, PROVISIONING_PROFILE_PATH);
    fs.mkdirSync(path.dirname(profilePath), { recursive: true });
    fs.writeFileSync(profilePath, "");

    const resolved = resolveMacSigningConfig(repo, {});
    expect(resolved.useIcloudEntitlements).toBe(false);
    expect(resolved.entitlements).toBe(MAC_BASE_ENTITLEMENTS_PATH);
    expect(resolved.provisioningProfile).toBeUndefined();
  });

  it("falls back to base entitlements without profile when unsigned packaging is requested", () => {
    const repo = makeTempDir();
    const profilePath = path.join(repo, PROVISIONING_PROFILE_PATH);
    fs.mkdirSync(path.dirname(profilePath), { recursive: true });
    fs.writeFileSync(profilePath, "stub-profile-bytes");

    expect(isMacSigningDisabled({ CSC_IDENTITY_AUTO_DISCOVERY: "false" })).toBe(true);
    const unsigned = resolveMacSigningConfig(repo, { CSC_IDENTITY_AUTO_DISCOVERY: "false" });
    expect(unsigned).toEqual({
      entitlements: MAC_BASE_ENTITLEMENTS_PATH,
      entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
      useIcloudEntitlements: false,
    });

    // Explicit CSC_LINK or CSC_NAME still enables signed packaging even when auto-discovery is off.
    expect(
      isMacSigningDisabled({
        CSC_IDENTITY_AUTO_DISCOVERY: "false",
        CSC_LINK: "/tmp/cert.p12",
      }),
    ).toBe(false);
    const explicitCert = resolveMacSigningConfig(repo, {
      CSC_IDENTITY_AUTO_DISCOVERY: "false",
      CSC_LINK: "/tmp/cert.p12",
    });
    expect(explicitCert.useIcloudEntitlements).toBe(true);
    expect(explicitCert.entitlements).toBe(MAC_ICLOUD_ENTITLEMENTS_PATH);
    expect(explicitCert.provisioningProfile).toBe(PROVISIONING_PROFILE_PATH);
  });

  it("keeps restricted iCloud entitlements scoped only to build/entitlements.mac.icloud.plist", () => {
    const repoRoot = path.resolve(__dirname, "..", "..");
    const basePlist = fs.readFileSync(path.join(repoRoot, MAC_BASE_ENTITLEMENTS_PATH), "utf8");
    const inheritPlist = fs.readFileSync(path.join(repoRoot, MAC_INHERIT_ENTITLEMENTS_PATH), "utf8");
    const icloudPlist = fs.readFileSync(path.join(repoRoot, MAC_ICLOUD_ENTITLEMENTS_PATH), "utf8");

    const restrictedPattern =
      /com\.apple\.developer\.(icloud|ubiquity|team-identifier)|com\.apple\.application-identifier/;
    expect(basePlist).not.toMatch(restrictedPattern);
    expect(inheritPlist).not.toMatch(restrictedPattern);

    for (const required of [
      "com.apple.application-identifier",
      "49B2V2W538.com.wycstudios.quill",
      "com.apple.developer.team-identifier",
      "com.apple.developer.icloud-services",
      "CloudDocuments",
      "com.apple.developer.icloud-container-identifiers",
      "com.apple.developer.ubiquity-container-identifiers",
      "iCloud.com.wycstudios.quill",
      "com.apple.developer.icloud-container-environment",
      "Production",
      "com.apple.security.cs.allow-jit",
      "com.apple.security.cs.allow-unsigned-executable-memory",
    ]) {
      expect(icloudPlist).toContain(required);
    }
    expect(icloudPlist).not.toContain("<string>*</string>");
  });

  it("keeps PR CI secret-free and validates stage-only profile and helper isolation in nightly and release workflows", () => {
    const repoRoot = path.resolve(__dirname, "..", "..");
    const ciWorkflow = fs.readFileSync(
      path.join(repoRoot, ".github", "workflows", "ci.yaml"),
      "utf8",
    );
    expect(ciWorkflow).not.toMatch(/\bsecrets\./);
    expect(ciWorkflow).toContain('CSC_IDENTITY_AUTO_DISCOVERY: "false"');
    expect(ciWorkflow).toContain("probeIcloudContainer");
    expect(ciWorkflow).toContain("probeIcloudContainerSync");
    expect(ciWorkflow).toContain("validate-pack.mjs --platform darwin");
    expect(ciWorkflow).toContain("validate-pack.mjs --platform win32");
    expect(ciWorkflow).not.toContain("--expect-provisioning-profile true");

    for (const workflowFile of ["nightly.yml", "release.yml"]) {
      const content = fs.readFileSync(
        path.join(repoRoot, ".github", "workflows", workflowFile),
        "utf8",
      );
      expect(content).toContain("PROVISIONING_PROFILE: ${{ secrets.PROVISIONING_PROFILE }}");
      expect(content).toContain("base64 --decode > build/embedded.provisionprofile");
      expect(content).toContain("--expect-provisioning-profile true");
      expect(content).toContain('codesign --verify --deep --strict --verbose=2 "$app"');
      expect(content).toContain('spctl -a -t exec -vv "$app"');
      expect(content).toContain('xcrun stapler validate "$app"');
      expect(content).toContain('"com.apple.developer.icloud-services": ["CloudDocuments"]');
      expect(content).toContain(
        '"com.apple.developer.ubiquity-container-identifiers": ["iCloud.com.wycstudios.quill"]',
      );
      expect(content).toContain(
        '"com.apple.developer.icloud-container-identifiers": ["iCloud.com.wycstudios.quill"]',
      );
      expect(content).toContain('"com.apple.developer.icloud-container-environment": "Production"');
      expect(content).toContain("if actual_restricted != expected:");
      expect(content).toContain('Quill Helper*.app');
      expect(content).toContain("quill-mcp");
      expect(content).toContain("libpdfium.dylib");
      expect(content).toContain("index.node");
      expect(content).toContain('rm -f "$RUNNER_TEMP/apple-cert.p12" build/embedded.provisionprofile');
    }
  });
});

describe("Quill Sync Test packaging, profile, entitlements, and cross-contamination guards", () => {
  const futureDate = "2028-01-01T00:00:00.000Z";
  const now = new Date("2026-12-28T15:00:00.000Z");

  function validSyncTestProfileMeta() {
    return {
      expirationDate: futureDate,
      platforms: ["OSX"],
      developerCertificateCount: 1,
      entitlements: {
        "com.apple.application-identifier": "49B2V2W538.com.wycstudios.quill.test",
        "com.apple.developer.team-identifier": "49B2V2W538",
        "com.apple.developer.icloud-services": "*",
        "com.apple.developer.icloud-container-identifiers": ["iCloud.com.wycstudios.quill.test"],
        "com.apple.developer.ubiquity-container-identifiers": ["iCloud.com.wycstudios.quill.test"],
        "com.apple.developer.icloud-container-environment": "Production",
      },
    };
  }

  it("validates exact sync-test provisioning profile policy and rejects expired, production, wildcard, or mis-scoped profiles", () => {
    expect(() =>
      validateProvisioningProfileMetadata(validSyncTestProfileMeta(), SYNC_TEST_PROFILE_POLICY, now),
    ).not.toThrow();

    // Explicit array forms for services and environment also pass.
    const explicitArrays = validSyncTestProfileMeta();
    explicitArrays.entitlements["com.apple.developer.icloud-services"] = [
      "CloudDocuments",
    ] as unknown as string;
    explicitArrays.entitlements["com.apple.developer.icloud-container-environment"] = [
      "Production",
    ] as unknown as string;
    expect(() =>
      validateProvisioningProfileMetadata(explicitArrays, SYNC_TEST_PROFILE_POLICY, now),
    ).not.toThrow();

    // Production profile must be rejected for sync-test policy.
    const prodProfile = validSyncTestProfileMeta();
    prodProfile.entitlements["com.apple.application-identifier"] = "49B2V2W538.com.wycstudios.quill";
    prodProfile.entitlements["com.apple.developer.icloud-container-identifiers"] = [
      "iCloud.com.wycstudios.quill",
    ];
    prodProfile.entitlements["com.apple.developer.ubiquity-container-identifiers"] = [
      "iCloud.com.wycstudios.quill",
    ];
    expect(() =>
      validateProvisioningProfileMetadata(prodProfile, SYNC_TEST_PROFILE_POLICY, now),
    ).toThrow(/application-identifier mismatch/);
    expect(() =>
      validateProvisioningProfileMetadata(prodProfile, STANDARD_PROFILE_POLICY, now),
    ).not.toThrow();

    // Expired profile rejected.
    const expired = validSyncTestProfileMeta();
    expired.expirationDate = "2020-01-01T00:00:00.000Z";
    expect(() =>
      validateProvisioningProfileMetadata(expired, SYNC_TEST_PROFILE_POLICY, now),
    ).toThrow(/expired/);

    // Non-OSX profile rejected.
    const iosOnly = validSyncTestProfileMeta();
    iosOnly.platforms = ["iOS"];
    expect(() =>
      validateProvisioningProfileMetadata(iosOnly, SYNC_TEST_PROFILE_POLICY, now),
    ).toThrow(/macOS/);

    // Missing developer certificates rejected.
    const noCerts = validSyncTestProfileMeta();
    noCerts.developerCertificateCount = 0;
    expect(() =>
      validateProvisioningProfileMetadata(noCerts, SYNC_TEST_PROFILE_POLICY, now),
    ).toThrow(/DeveloperCertificates/);

    // Wildcard container rejected.
    const wildcardContainer = validSyncTestProfileMeta();
    wildcardContainer.entitlements["com.apple.developer.icloud-container-identifiers"] = ["*"];
    expect(() =>
      validateProvisioningProfileMetadata(wildcardContainer, SYNC_TEST_PROFILE_POLICY, now),
    ).toThrow(/icloud-container-identifiers/);

    // Extra production container alongside test container rejected.
    const dualContainers = validSyncTestProfileMeta();
    dualContainers.entitlements["com.apple.developer.ubiquity-container-identifiers"] = [
      "iCloud.com.wycstudios.quill.test",
      "iCloud.com.wycstudios.quill",
    ];
    expect(() =>
      validateProvisioningProfileMetadata(dualContainers, SYNC_TEST_PROFILE_POLICY, now),
    ).toThrow(/ubiquity-container-identifiers/);

    // Development-only environment rejected.
    const devEnv = validSyncTestProfileMeta();
    devEnv.entitlements["com.apple.developer.icloud-container-environment"] = "Development";
    expect(() =>
      validateProvisioningProfileMetadata(devEnv, SYNC_TEST_PROFILE_POLICY, now),
    ).toThrow(/Production/);

    // Wrong iCloud service rejected.
    const badServices = validSyncTestProfileMeta();
    badServices.entitlements["com.apple.developer.icloud-services"] = [
      "CloudKit",
    ] as unknown as string;
    expect(() =>
      validateProvisioningProfileMetadata(badServices, SYNC_TEST_PROFILE_POLICY, now),
    ).toThrow(/CloudDocuments/);
  });

  it("keeps sync-test entitlements strictly scoped to com.wycstudios.quill.test and isolated from ordinary configs", () => {
    const repoRoot = path.resolve(__dirname, "..", "..");
    const testPlist = fs.readFileSync(
      path.join(repoRoot, MAC_SYNC_TEST_ENTITLEMENTS_PATH),
      "utf8",
    );
    for (const required of [
      "com.apple.application-identifier",
      "49B2V2W538.com.wycstudios.quill.test",
      "com.apple.developer.team-identifier",
      "49B2V2W538",
      "com.apple.developer.icloud-services",
      "CloudDocuments",
      "com.apple.developer.icloud-container-identifiers",
      "com.apple.developer.ubiquity-container-identifiers",
      "iCloud.com.wycstudios.quill.test",
      "com.apple.developer.icloud-container-environment",
      "Production",
      "com.apple.security.cs.allow-jit",
      "com.apple.security.cs.allow-unsigned-executable-memory",
    ]) {
      expect(testPlist).toContain(required);
    }
    expect(testPlist).not.toContain("<string>iCloud.com.wycstudios.quill</string>");
    expect(testPlist).not.toContain("<string>49B2V2W538.com.wycstudios.quill</string>");
    expect(testPlist).not.toContain("<string>*</string>");

    // Ordinary builder and Vite configs must never pick sync-test assets or identities.
    const ordinaryBuilder = fs.readFileSync(path.join(repoRoot, "electron-builder.ts"), "utf8");
    const ordinaryVite = fs.readFileSync(path.join(repoRoot, "electron.vite.config.ts"), "utf8");
    for (const content of [ordinaryBuilder, ordinaryVite]) {
      expect(content).not.toContain("com.wycstudios.quill.test");
      expect(content).not.toContain("iCloud.com.wycstudios.quill.test");
      expect(content).not.toContain("macos_sync_test");
      expect(content).not.toContain("out-sync-test");
      expect(content).not.toContain("dist-electron-sync-test");
      expect(content).not.toContain("embedded.sync-test.provisionprofile");
      expect(content).not.toContain("sync-test.icns");
    }
    expect(ordinaryBuilder).toContain('icon: "build/icons/icon.icns"');
    expect(ordinaryVite).toContain('__QUILL_APP_VARIANT__: JSON.stringify("standard")');

    // Sync-test builder must use dedicated baked sync-test.icns, set extraMetadata.productName,
    // disable publish and fileAssociations, and target isolated dirs.
    const syncTestBuilder = fs.readFileSync(
      path.join(repoRoot, "electron-builder.sync-test.ts"),
      "utf8",
    );
    const syncTestVite = fs.readFileSync(
      path.join(repoRoot, "electron.vite.sync-test.config.ts"),
      "utf8",
    );
    expect(syncTestBuilder).toContain("extraMetadata:");
    expect(syncTestBuilder).toContain("productName: SYNC_TEST_PRODUCT_NAME");
    expect(syncTestBuilder).toContain('icon: "build/icons/sync-test.icns"');
    expect(syncTestBuilder).not.toContain("build/icons/icon.icns");
    expect(syncTestBuilder).toContain("publish: null");
    expect(syncTestBuilder).toContain("fileAssociations: []");
    expect(syncTestBuilder).toContain('output: "dist-electron-sync-test"');
    expect(syncTestBuilder).toContain('from: "out-sync-test"');
    expect(syncTestBuilder).toContain('"!out/**"');
    expect(ordinaryBuilder).not.toContain("extraMetadata");
    expect(
      syncTestVite.match(/__QUILL_APP_VARIANT__:\s*JSON\.stringify\("macos_sync_test"\)/g)?.length,
    ).toBe(2);

    // Baked sync-test icon must exist, be a valid ICNS file, and differ from untouched production icon.icns.
    const prodIconBuf = fs.readFileSync(path.join(repoRoot, "build", "icons", "icon.icns"));
    const syncTestIconBuf = fs.readFileSync(path.join(repoRoot, "build", "icons", "sync-test.icns"));
    expect(prodIconBuf.subarray(0, 4).toString("ascii")).toBe("icns");
    expect(syncTestIconBuf.subarray(0, 4).toString("ascii")).toBe("icns");
    expect(syncTestIconBuf.equals(prodIconBuf)).toBe(false);

    // No runtime Dock notification badge should be used for distinguishing the test app.
    const electronMainFiles = fs
      .readdirSync(path.join(repoRoot, "electron", "main"))
      .filter((f) => f.endsWith(".ts") && !f.endsWith(".test.ts"));
    for (const file of electronMainFiles) {
      const src = fs.readFileSync(path.join(repoRoot, "electron", "main", file), "utf8");
      expect(src).not.toContain("setBadge");
    }

    // Build script must stage provisioning profile exclusively (wx) and clean up only what it created.
    const buildScript = fs.readFileSync(
      path.join(repoRoot, "scripts", "build-sync-test-mac.mjs"),
      "utf8",
    );
    expect(buildScript).toContain('flag: "wx"');
    expect(buildScript).toContain("if (createdStagedProfile)");
    expect(buildScript).toContain("CODEX_HOME=");
    expect(buildScript).toContain("CODEX_SQLITE_HOME=");
    expect(buildScript).toContain("sync-test.icns");
  });

  it("verifies signing leaf certificate membership against profile DeveloperCertificates digests", () => {
    const allowedDigest = "a".repeat(64);
    const otherSameTeamDigest = "b".repeat(64);
    const meta = {
      ...validSyncTestProfileMeta(),
      developerCertificateSha256s: [allowedDigest],
    };
    expect(() => assertLeafCertificateInProfile(allowedDigest, meta, "Quill Sync Test.app")).not.toThrow();
    expect(() =>
      assertLeafCertificateInProfile(otherSameTeamDigest, meta, "Quill Sync Test.app"),
    ).toThrow(/not authorized by the embedded provisioning profile/);
    expect(() =>
      assertLeafCertificateInProfile(allowedDigest, validSyncTestProfileMeta(), "Quill Sync Test.app"),
    ).toThrow(/no DeveloperCertificates digests/);
    expect(() => assertLeafCertificateInProfile("not-a-sha256", meta, "Quill Sync Test.app")).toThrow(
      /Invalid leaf signing certificate digest/,
    );
  });

  it("isolates ordinary and sync-test signing profiles and refuses unsigned, missing, or symlinked test profiles", () => {
    const repo = makeTempDir();
    const syncProfilePath = path.join(repo, SYNC_TEST_PROVISIONING_PROFILE_PATH);
    const prodProfilePath = path.join(repo, PROVISIONING_PROFILE_PATH);
    fs.mkdirSync(path.dirname(syncProfilePath), { recursive: true });

    // Even when ONLY sync-test profile is staged, ordinary resolveMacSigningConfig ignores it completely.
    fs.writeFileSync(syncProfilePath, "sync-test-profile");
    const ordinary = resolveMacSigningConfig(repo, {});
    expect(ordinary.useIcloudEntitlements).toBe(false);
    expect(ordinary.entitlements).toBe(MAC_BASE_ENTITLEMENTS_PATH);
    expect(ordinary.provisioningProfile).toBeUndefined();

    // Sync-test refuses non-darwin and refuses unsigned packaging.
    expect(() =>
      resolveMacSyncTestSigningConfig(repo, {}, { platform: "win32", validateProfile: () => {} }),
    ).toThrow(/macOS only/);
    expect(() =>
      resolveMacSyncTestSigningConfig(
        repo,
        { CSC_IDENTITY_AUTO_DISCOVERY: "false" },
        { platform: "darwin", validateProfile: () => {} },
      ),
    ).toThrow(/requires local Developer ID signing/);

    // Valid staged sync-test profile succeeds.
    const valid = resolveMacSyncTestSigningConfig(
      repo,
      {},
      { platform: "darwin", validateProfile: () => {} },
    );
    expect(valid).toEqual({
      entitlements: MAC_SYNC_TEST_ENTITLEMENTS_PATH,
      entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
      provisioningProfile: SYNC_TEST_PROVISIONING_PROFILE_PATH,
      useIcloudEntitlements: true,
    });

    // Validation failure fails closed.
    expect(() =>
      resolveMacSyncTestSigningConfig(
        repo,
        {},
        {
          platform: "darwin",
          validateProfile: () => {
            throw new Error("bad test profile");
          },
        },
      ),
    ).toThrow(/bad test profile/);

    // Even when ordinary prod profile is present, missing sync-test profile fails closed (never falls back to prod).
    fs.rmSync(syncProfilePath);
    fs.writeFileSync(prodProfilePath, "prod-profile");
    expect(() =>
      resolveMacSyncTestSigningConfig(repo, {}, { platform: "darwin", validateProfile: () => {} }),
    ).toThrow(/Missing staged sync-test provisioning profile/);

    // Symlinked sync-test profile fails closed.
    fs.symlinkSync(prodProfilePath, syncProfilePath);
    expect(() =>
      resolveMacSyncTestSigningConfig(repo, {}, { platform: "darwin", validateProfile: () => {} }),
    ).toThrow(/Invalid staged sync-test provisioning profile/);
  });

  it("blocks stale native artifacts and cross-contamination between standard and sync-test builds", () => {
    const repo = makeTempDir();
    const makeMarkedArm64 = (marker: string) =>
      Buffer.concat([makeMachoHeader(0x0100000c), Buffer.from(marker, "utf8")]);

    const stdNode = path.join(repo, "crates", "quill-node", "index.node");
    const stdMcp = path.join(repo, "target", "release", "quill-mcp");
    const testNode = path.join(
      repo,
      "out-sync-test",
      "native",
      "aarch64-apple-darwin",
      "index.node",
    );
    const testMcp = path.join(
      repo,
      "out-sync-test",
      "native",
      "aarch64-apple-darwin",
      "quill-mcp",
    );
    const pdfium = path.join(
      repo,
      "crates",
      "quill-core",
      "binaries",
      "macos-aarch64",
      "libpdfium.dylib",
    );
    const dictTestDb = path.join(repo, "crates", "quill-core", "resources", "dict-test.db");

    for (const p of [stdNode, stdMcp, testNode, testMcp, pdfium, dictTestDb]) {
      fs.mkdirSync(path.dirname(p), { recursive: true });
    }
    fs.writeFileSync(stdNode, makeMarkedArm64(STANDARD_BINARY_IDENTITY_MARKER));
    fs.writeFileSync(stdMcp, makeMarkedArm64(STANDARD_BINARY_IDENTITY_MARKER));
    fs.writeFileSync(testNode, makeMarkedArm64(SYNC_TEST_BINARY_IDENTITY_MARKER));
    fs.writeFileSync(testMcp, makeMarkedArm64(SYNC_TEST_BINARY_IDENTITY_MARKER));
    fs.writeFileSync(pdfium, makeMachoHeader(0x0100000c));
    fs.writeFileSync(dictTestDb, "fixture");

    // Both standard and sync-test resolve cleanly side-by-side without contaminating each other.
    const resolvedStd = resolveNativeBundleSources(repo, "darwin", "arm64", {
      hostPlatform: "darwin",
      hostArch: "arm64",
      allowDebugFallback: true,
      verifyBuildVariant: "standard",
    });
    expect(resolvedStd.nodeAddon).toBe(stdNode);
    expect(resolvedStd.mcpBinary).toBe(stdMcp);

    const resolvedTest = resolveSyncTestNativeBundleSources(repo, "darwin", "arm64");
    expect(resolvedTest.nodeAddon).toBe(testNode);
    expect(resolvedTest.mcpBinary).toBe(testMcp);

    // Sync-test rejects Windows.
    expect(() => resolveSyncTestNativeBundleSources(repo, "win32", "x64")).toThrow(/macOS-only/);

    // Stale sync-test addon left in crates/quill-node/index.node must fail ordinary build!
    fs.writeFileSync(stdNode, makeMarkedArm64(SYNC_TEST_BINARY_IDENTITY_MARKER));
    expect(() =>
      resolveNativeBundleSources(repo, "darwin", "arm64", {
        hostPlatform: "darwin",
        hostArch: "arm64",
        allowDebugFallback: true,
        verifyBuildVariant: "standard",
      }),
    ).toThrow(/cross-contamination/);
    fs.writeFileSync(stdNode, makeMarkedArm64(STANDARD_BINARY_IDENTITY_MARKER));

    // Stale standard quill-mcp in out-sync-test must fail sync-test build!
    fs.writeFileSync(testMcp, makeMarkedArm64(STANDARD_BINARY_IDENTITY_MARKER));
    expect(() => resolveSyncTestNativeBundleSources(repo, "darwin", "arm64")).toThrow(
      /cross-contamination/,
    );

    // Missing out-sync-test addon must never fall back to crates/quill-node/index.node!
    fs.rmSync(testNode);
    expect(() => resolveSyncTestNativeBundleSources(repo, "darwin", "arm64")).toThrow(
      /Missing isolated sync-test quill-node addon/,
    );

    // Missing marker altogether also fails closed.
    const unmarked = path.join(repo, "unmarked.node");
    fs.writeFileSync(unmarked, makeMachoHeader(0x0100000c));
    expect(() => assertBinaryBuildVariant(unmarked, "standard")).toThrow(/missing expected/);
    expect(() => assertBinaryBuildVariant(unmarked, "macos_sync_test")).toThrow(/missing expected/);

    // Main bundle JS content checks distinguish standard vs sync-test.
    expect(() =>
      assertMainBundleContentVariant(
        'const v = "macos_sync_test"; const b = "com.wycstudios.quill.test"; const c = "iCloud.com.wycstudios.quill.test"; const p = "Quill Sync Test";',
        "macos_sync_test",
      ),
    ).not.toThrow();
    expect(() =>
      assertMainBundleContentVariant('const v = "standard"; const b = "com.wycstudios.quill";', "macos_sync_test"),
    ).toThrow(/missing expected sync-test identity token/);
    expect(() =>
      assertMainBundleContentVariant('const v = "standard"; const b = "com.wycstudios.quill";', "standard"),
    ).not.toThrow();
    expect(() =>
      assertMainBundleContentVariant('const x = { variant: "macos_sync_test" };', "standard"),
    ).toThrow(/non-standard variant/);
  });
});

describe("Regular Mac Nightly iCloud opt-in packaging, isolation, and refusal guards", () => {
  const futureDate = "2028-01-01T00:00:00.000Z";
  const now = new Date("2026-12-29T08:00:00.000Z");

  function validProdProfileMeta() {
    return {
      expirationDate: futureDate,
      platforms: ["OSX"],
      developerCertificateCount: 1,
      entitlements: {
        "com.apple.application-identifier": "49B2V2W538.com.wycstudios.quill",
        "com.apple.developer.team-identifier": "49B2V2W538",
        "com.apple.developer.icloud-services": "*",
        "com.apple.developer.icloud-container-identifiers": ["iCloud.com.wycstudios.quill"],
        "com.apple.developer.ubiquity-container-identifiers": ["iCloud.com.wycstudios.quill"],
        "com.apple.developer.icloud-container-environment": "Production",
      },
    };
  }

  it("enforces strict nightly semver format and rejects stable, RC, and malformed versions", () => {
    expect(isStrictNightlyVersion("2.0.0-nightly.202612290830")).toBe(true);
    expect(isStrictNightlyVersion("2.1.3-nightly.202701012359")).toBe(true);
    for (const rejected of [
      "2.0.0",
      "2.0.0-rc.1",
      "2.0.0-beta.1",
      "2.0.0-nightly",
      "2.0.0-nightly.20261229",
      "2.0.0-nightly.2026122908301",
      "v2.0.0-nightly.202612290830",
      "2.0.0-rc.1-nightly.202612290830",
    ]) {
      expect(isStrictNightlyVersion(rejected)).toBe(false);
    }
  });

  it("enforces signed production provisioning profile for Mac Nightly and refuses unsigned, missing, symlinked, or test profiles", () => {
    const repo = makeTempDir();
    const prodProfilePath = path.join(repo, PROVISIONING_PROFILE_PATH);
    const testProfilePath = path.join(repo, SYNC_TEST_PROVISIONING_PROFILE_PATH);
    fs.mkdirSync(path.dirname(prodProfilePath), { recursive: true });

    // Non-macOS refused.
    expect(() =>
      resolveMacNightlySigningConfig(repo, {}, { platform: "win32", validateProfile: () => {} }),
    ).toThrow(/macOS only/);

    // Unsigned refused by default even if a profile exists.
    fs.writeFileSync(prodProfilePath, "prod-profile");
    expect(() =>
      resolveMacNightlySigningConfig(
        repo,
        { CSC_IDENTITY_AUTO_DISCOVERY: "false" },
        { platform: "darwin", validateProfile: () => {} },
      ),
    ).toThrow(/requires Developer ID signing/);

    // Unsigned base-entitlements fallback ONLY when allowUnsignedDebugPack is explicitly set.
    expect(
      resolveMacNightlySigningConfig(
        repo,
        { CSC_IDENTITY_AUTO_DISCOVERY: "false" },
        { platform: "darwin", allowUnsignedDebugPack: true, validateProfile: () => {} },
      ),
    ).toEqual({
      entitlements: MAC_BASE_ENTITLEMENTS_PATH,
      entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
      useIcloudEntitlements: false,
    });

    // Signed with validated production profile succeeds.
    expect(
      resolveMacNightlySigningConfig(
        repo,
        {},
        { platform: "darwin", validateProfile: () => {} },
      ),
    ).toEqual({
      entitlements: MAC_ICLOUD_ENTITLEMENTS_PATH,
      entitlementsInherit: MAC_INHERIT_ENTITLEMENTS_PATH,
      provisioningProfile: PROVISIONING_PROFILE_PATH,
      useIcloudEntitlements: true,
    });

    // Missing production profile fails even when sync-test profile exists.
    fs.rmSync(prodProfilePath);
    fs.writeFileSync(testProfilePath, "sync-test-profile");
    expect(() =>
      resolveMacNightlySigningConfig(repo, {}, { platform: "darwin", validateProfile: () => {} }),
    ).toThrow(/Missing staged provisioning profile/);

    // Symlinked production profile fails closed.
    fs.symlinkSync(testProfilePath, prodProfilePath);
    expect(() =>
      resolveMacNightlySigningConfig(repo, {}, { platform: "darwin", validateProfile: () => {} }),
    ).toThrow(/Invalid staged provisioning profile/);

    // Production/Nightly profile policy accepts standard prod profile and rejects sync-test profile.
    expect(() =>
      validateProvisioningProfileMetadata(validProdProfileMeta(), MACOS_NIGHTLY_ICLOUD_PROFILE_POLICY, now),
    ).not.toThrow();
    const testMeta = validProdProfileMeta();
    testMeta.entitlements["com.apple.application-identifier"] = "49B2V2W538.com.wycstudios.quill.test";
    testMeta.entitlements["com.apple.developer.icloud-container-identifiers"] = [
      "iCloud.com.wycstudios.quill.test",
    ];
    testMeta.entitlements["com.apple.developer.ubiquity-container-identifiers"] = [
      "iCloud.com.wycstudios.quill.test",
    ];
    expect(() =>
      validateProvisioningProfileMetadata(testMeta, MACOS_NIGHTLY_ICLOUD_PROFILE_POLICY, now),
    ).toThrow(/application-identifier mismatch/);
  });

  it("isolates both arm64 and x64 Mac Nightly native artifacts and blocks stale or cross-variant contamination", () => {
    const repo = makeTempDir();
    const makeMarked = (cpuType: number, marker: string) =>
      Buffer.concat([makeMachoHeader(cpuType), Buffer.from(marker, "utf8")]);

    const arm64Cpu = 0x0100000c;
    const x64Cpu = 0x01000007;

    const pathsByArch = [
      { arch: "arm64" as const, target: "aarch64-apple-darwin", pdfDir: "macos-aarch64", cpu: arm64Cpu },
      { arch: "x64" as const, target: "x86_64-apple-darwin", pdfDir: "macos-x86_64", cpu: x64Cpu },
    ];

    const dictDb = path.join(repo, "crates", "quill-core", "resources", "dict.db");
    fs.mkdirSync(path.dirname(dictDb), { recursive: true });
    fs.writeFileSync(dictDb, "SQLite format 3\0");

    for (const entry of pathsByArch) {
      const nNode = path.join(repo, "out-nightly-mac", "native", entry.target, "index.node");
      const nMcp = path.join(repo, "out-nightly-mac", "native", entry.target, "quill-mcp");
      const pdf = path.join(repo, "crates", "quill-core", "binaries", entry.pdfDir, "libpdfium.dylib");
      for (const p of [nNode, nMcp, pdf]) {
        fs.mkdirSync(path.dirname(p), { recursive: true });
      }
      fs.writeFileSync(nNode, makeMarked(entry.cpu, NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER));
      fs.writeFileSync(nMcp, makeMarked(entry.cpu, NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER));
      fs.writeFileSync(pdf, makeMachoHeader(entry.cpu));

      const resolved = resolveNightlyMacNativeBundleSources(repo, "darwin", entry.arch, {
        envRustTarget: entry.target,
      });
      expect(resolved.nodeAddon).toBe(nNode);
      expect(resolved.mcpBinary).toBe(nMcp);
      expect(resolved.pdfiumLib).toBe(pdf);
      expect(resolved.dictDb).toBe(dictDb);
    }

    // Windows is rejected.
    expect(() => resolveNightlyMacNativeBundleSources(repo, "win32", "x64")).toThrow(/macOS-only/);

    // Arch swap (arm64 addon in x64 staging dir) is rejected.
    const x64Node = path.join(repo, "out-nightly-mac", "native", "x86_64-apple-darwin", "index.node");
    fs.writeFileSync(x64Node, makeMarked(arm64Cpu, NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER));
    expect(() => resolveNightlyMacNativeBundleSources(repo, "darwin", "x64")).toThrow(
      /Binary architecture mismatch/,
    );
    fs.writeFileSync(x64Node, makeMarked(x64Cpu, NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER));

    // Stale standard or sync-test addon/mcp inside out-nightly-mac is rejected.
    const armNode = path.join(repo, "out-nightly-mac", "native", "aarch64-apple-darwin", "index.node");
    const armMcp = path.join(repo, "out-nightly-mac", "native", "aarch64-apple-darwin", "quill-mcp");
    fs.writeFileSync(armNode, makeMarked(arm64Cpu, STANDARD_BINARY_IDENTITY_MARKER));
    expect(() => resolveNightlyMacNativeBundleSources(repo, "darwin", "arm64")).toThrow(
      /cross-contamination/,
    );
    fs.writeFileSync(armNode, makeMarked(arm64Cpu, NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER));

    fs.writeFileSync(armMcp, makeMarked(arm64Cpu, SYNC_TEST_BINARY_IDENTITY_MARKER));
    expect(() => resolveNightlyMacNativeBundleSources(repo, "darwin", "arm64")).toThrow(
      /cross-contamination/,
    );
    fs.writeFileSync(armMcp, makeMarked(arm64Cpu, NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER));

    // Missing out-nightly-mac addon never falls back to standard crates/quill-node/index.node!
    const stdNode = path.join(repo, "crates", "quill-node", "index.node");
    const stdMcp = path.join(repo, "target", "release", "quill-mcp");
    fs.mkdirSync(path.dirname(stdNode), { recursive: true });
    fs.mkdirSync(path.dirname(stdMcp), { recursive: true });
    fs.writeFileSync(stdNode, makeMarked(arm64Cpu, NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER));
    fs.writeFileSync(stdMcp, makeMarked(arm64Cpu, STANDARD_BINARY_IDENTITY_MARKER));

    // Standard build MUST reject a stale nightly addon left in crates/quill-node/index.node!
    expect(() =>
      resolveNativeBundleSources(repo, "darwin", "arm64", {
        hostPlatform: "darwin",
        hostArch: "arm64",
        verifyBuildVariant: "standard",
      }),
    ).toThrow(/cross-contamination/);

    fs.rmSync(armNode);
    expect(() => resolveNightlyMacNativeBundleSources(repo, "darwin", "arm64")).toThrow(
      /Missing isolated Mac Nightly quill-node addon/,
    );

    // Sync-test build MUST reject a stale nightly addon in out-sync-test!
    const syncTestNode = path.join(repo, "out-sync-test", "native", "aarch64-apple-darwin", "index.node");
    const syncTestMcp = path.join(repo, "out-sync-test", "native", "aarch64-apple-darwin", "quill-mcp");
    fs.mkdirSync(path.dirname(syncTestNode), { recursive: true });
    fs.writeFileSync(syncTestNode, makeMarked(arm64Cpu, NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER));
    fs.writeFileSync(syncTestMcp, makeMarked(arm64Cpu, SYNC_TEST_BINARY_IDENTITY_MARKER));
    expect(() => resolveSyncTestNativeBundleSources(repo, "darwin", "arm64")).toThrow(
      /cross-contamination/,
    );

    // Main bundle JS content checks distinguish all three variants cleanly.
    const nightlyJs = `const m="${NIGHTLY_ICLOUD_MAIN_BUNDLE_MARKER}"; const b="com.wycstudios.quill"; const c="iCloud.com.wycstudios.quill";`;
    const standardJs = `const m="${STANDARD_MAIN_BUNDLE_MARKER}"; const b="com.wycstudios.quill"; const c="iCloud.com.wycstudios.quill";`;
    const syncTestJs = `const m="${SYNC_TEST_MAIN_BUNDLE_MARKER}"; const v="macos_sync_test"; const b="com.wycstudios.quill.test"; const c="iCloud.com.wycstudios.quill.test"; const p="Quill Sync Test";`;

    expect(() => assertMainBundleContentVariant(nightlyJs, "macos_nightly_icloud")).not.toThrow();
    expect(() => assertMainBundleContentVariant(standardJs, "standard")).not.toThrow();
    expect(() => assertMainBundleContentVariant(syncTestJs, "macos_sync_test")).not.toThrow();

    expect(() => assertMainBundleContentVariant(standardJs, "macos_nightly_icloud")).toThrow();
    expect(() => assertMainBundleContentVariant(syncTestJs, "macos_nightly_icloud")).toThrow();
    expect(() => assertMainBundleContentVariant(nightlyJs, "standard")).toThrow();
    expect(() => assertMainBundleContentVariant(nightlyJs, "macos_sync_test")).toThrow();
  });

  it("wires Mac Nightly opt-in strictly to nightly.yml macOS job while keeping release.yml, ci.yaml, Windows Nightly, and standard configs locked off", () => {
    const repoRoot = path.resolve(__dirname, "..", "..");
    const nightlyYml = fs.readFileSync(path.join(repoRoot, ".github", "workflows", "nightly.yml"), "utf8");
    const releaseYml = fs.readFileSync(path.join(repoRoot, ".github", "workflows", "release.yml"), "utf8");
    const ciYaml = fs.readFileSync(path.join(repoRoot, ".github", "workflows", "ci.yaml"), "utf8");
    const ordinaryBuilder = fs.readFileSync(path.join(repoRoot, "electron-builder.ts"), "utf8");
    const ordinaryVite = fs.readFileSync(path.join(repoRoot, "electron.vite.config.ts"), "utf8");
    const nightlyBuilder = fs.readFileSync(path.join(repoRoot, "electron-builder.nightly-mac.ts"), "utf8");
    const nightlyVite = fs.readFileSync(path.join(repoRoot, "electron.vite.nightly-mac.config.ts"), "utf8");

    const macJobStart = nightlyYml.indexOf("  build-macos:");
    const winJobStart = nightlyYml.indexOf("  build-windows:");
    const publishJobStart = nightlyYml.indexOf("  publish:");
    expect(macJobStart).toBeGreaterThan(0);
    expect(winJobStart).toBeGreaterThan(macJobStart);
    expect(publishJobStart).toBeGreaterThan(winJobStart);

    const macNightlyJob = nightlyYml.slice(macJobStart, winJobStart);
    const winNightlyJob = nightlyYml.slice(winJobStart, publishJobStart);

    // Mac Nightly job enables the narrow build-time opt-in for both arm64 and x64.
    expect(macNightlyJob).toContain("arch: arm64");
    expect(macNightlyJob).toContain("arch: x64");
    expect(macNightlyJob).toContain("--features macos-nightly-icloud");
    expect(macNightlyJob).toContain("out-nightly-mac/native/${{ matrix.rust_target }}");
    expect(macNightlyJob).toContain("electron.vite.nightly-mac.config.ts");
    expect(macNightlyJob).toContain("electron-builder.nightly-mac.ts");
    expect(macNightlyJob).toContain(
      '--variant macos-nightly-icloud --platform darwin --arch "$arch" --require-app-update true --expect-provisioning-profile true --verify-signed true --source-profile build/embedded.provisionprofile',
    );

    // Windows Nightly, release.yml, ci.yaml, and ordinary configs NEVER enable macos-nightly-icloud!
    for (const locked of [winNightlyJob, releaseYml, ciYaml, ordinaryBuilder, ordinaryVite]) {
      expect(locked).not.toContain("macos-nightly-icloud");
      expect(locked).not.toContain("macos_nightly_icloud");
      expect(locked).not.toContain("electron.vite.nightly-mac.config.ts");
      expect(locked).not.toContain("electron-builder.nightly-mac.ts");
      expect(locked).not.toContain("out-nightly-mac");
    }

    // Nightly Mac builder & Vite configs preserve standard Quill identity/assets and never ship test assets.
    expect(nightlyBuilder).toContain('appId: "com.wycstudios.quill"');
    expect(nightlyBuilder).toContain('productName: "Quill"');
    expect(nightlyBuilder).toContain("extraMetadata:");
    expect(nightlyBuilder).toMatch(/extraMetadata:\s*\{\s*productName:\s*"Quill",?\s*\}/);
    expect(nightlyBuilder).toContain('icon: "build/icons/icon.icns"');
    expect(nightlyBuilder).toContain("isStrictNightlyVersion");
    expect(nightlyBuilder).toContain('from: "out-nightly-mac"');
    expect(nightlyBuilder).toContain('"!out/**"');
    expect(nightlyBuilder).toContain('"!out-sync-test/**"');
    expect(nightlyBuilder).not.toContain("sync-test.icns");
    expect(nightlyBuilder).not.toContain("com.wycstudios.quill.test");
    expect(nightlyBuilder).not.toContain("iCloud.com.wycstudios.quill.test");

    expect(nightlyVite).toContain('__QUILL_APP_VARIANT__: JSON.stringify("macos_nightly_icloud")');
    expect(nightlyVite).toContain('__QUILL_APP_VARIANT__: JSON.stringify("standard")');
    expect(nightlyVite).not.toContain("macos_sync_test");
    expect(nightlyVite).not.toContain("com.wycstudios.quill.test");
  });
});
