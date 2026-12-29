import console from "node:console";
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import yaml from "js-yaml";
import { assertBinaryArch } from "./binary-arch.mjs";
import {
  MACOS_NIGHTLY_ICLOUD_PROFILE_POLICY,
  STANDARD_PROFILE_POLICY,
  SYNC_TEST_PROFILE_POLICY,
  assertBinaryBuildVariant,
  assertMainBundleContentVariant,
  sha256File,
  validateProvisioningProfileFile,
  verifySignedMacBundle,
} from "./sync-test-profile.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const PROD_MAC_ICON_PATH = path.join(REPO_ROOT, "build", "icons", "icon.icns");
const SYNC_TEST_MAC_ICON_PATH = path.join(REPO_ROOT, "build", "icons", "sync-test.icns");
const SYNC_TEST_LOGO_T_PATH = "M 76.5 76 H 91.5 V 80 H 86.3 V 92 H 81.7 V 80 H 76.5 Z";

function parseArgs(argv) {
  const parsed = {};
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg.startsWith("--")) {
      parsed[arg.slice(2)] = argv[i + 1];
      i += 1;
    }
  }
  return parsed;
}

function parseAsar(asarPath) {
  const buf = fs.readFileSync(asarPath);
  const headerPickleSize = buf.readUInt32LE(4);
  const headerStringSize = buf.readUInt32LE(12);
  const header = JSON.parse(buf.subarray(16, 16 + headerStringSize).toString("utf8"));
  const payloadOffset = 8 + headerPickleSize;
  return { buf, header, payloadOffset };
}

function readAsarFileList(asarPath) {
  const { header } = parseAsar(asarPath);
  const paths = [];
  function walk(node, prefix) {
    for (const [name, entry] of Object.entries(node.files || {})) {
      const next = prefix ? `${prefix}/${name}` : name;
      if (entry.files) {
        walk(entry, next);
      } else {
        paths.push(next);
      }
    }
  }
  walk(header, "");
  return paths;
}

function readAsarTextFile(asarPath, relPath) {
  const { buf, header, payloadOffset } = parseAsar(asarPath);
  let node = header;
  for (const part of relPath.split("/")) {
    node = node?.files?.[part];
    if (!node) {
      throw new Error(`Missing ${relPath} inside ${asarPath}`);
    }
  }
  if (typeof node.size !== "number" || typeof node.offset !== "string") {
    throw new Error(`Unexpected ASAR entry metadata for ${relPath}`);
  }
  const start = payloadOffset + Number.parseInt(node.offset, 10);
  return buf.subarray(start, start + node.size).toString("utf8");
}

function assertRendererBundleLogoVariant(asarPath, expectedVariant) {
  const files = readAsarFileList(asarPath).filter(
    (file) =>
      file.startsWith("out/renderer/assets/") &&
      file.endsWith(".js") &&
      !file.includes("pdf.worker"),
  );
  if (files.length === 0) {
    throw new Error(`No renderer JS assets found inside ${asarPath}`);
  }
  const combined = files.map((file) => readAsarTextFile(asarPath, file)).join("\n");
  const hasBadgeAttr = combined.includes("data-sync-test-badge");
  const hasBadgeTPath = combined.includes(SYNC_TEST_LOGO_T_PATH);
  if (expectedVariant === "macos_sync_test") {
    if (!hasBadgeAttr || !hasBadgeTPath) {
      throw new Error(
        `Quill Sync Test renderer bundle in ${asarPath} is missing expected sync-test QuillLogo badge`,
      );
    }
  } else if (hasBadgeAttr || hasBadgeTPath) {
    throw new Error(
      `Standard renderer bundle in ${asarPath} unexpectedly contains Quill Sync Test QuillLogo badge`,
    );
  }
}

function assertPdfjsPackLayout(resourcesDir) {
  const unpackedDir = path.join(resourcesDir, "app.asar.unpacked");
  if (fs.existsSync(unpackedDir)) {
    throw new Error(`Unexpected app.asar.unpacked directory found at ${unpackedDir}`);
  }

  const files = readAsarFileList(path.join(resourcesDir, "app.asar"));
  const requiredPrefixes = [
    "out/renderer/pdfjs-assets/cmaps/",
    "out/renderer/pdfjs-assets/standard_fonts/",
    "out/renderer/pdfjs-assets/wasm/",
    "out/renderer/pdfjs-assets/iccs/",
  ];
  for (const prefix of requiredPrefixes) {
    if (!files.some((file) => file.startsWith(prefix))) {
      throw new Error(`app.asar missing bundled PDF.js assets under ${prefix}`);
    }
  }
  if (!files.some((file) => /^out\/renderer\/assets\/pdf\.worker\.min.*\.mjs$/.test(file))) {
    throw new Error("app.asar missing bundled PDF.js worker module under out/renderer/assets/");
  }
  if (files.some((file) => file.startsWith("out/renderer/foliate-js/vendor/pdfjs/"))) {
    throw new Error("app.asar unexpectedly contains legacy foliate-js/vendor/pdfjs/ assets");
  }
}

const args = parseArgs(process.argv.slice(2));
const rawVariant = args.variant ?? "standard";
if (!["standard", "macos-nightly-icloud", "macos-sync-test"].includes(rawVariant)) {
  throw new Error(`Unsupported pack validation variant: ${rawVariant}`);
}
const variant =
  rawVariant === "macos-sync-test"
    ? "macos_sync_test"
    : rawVariant === "macos-nightly-icloud"
      ? "macos_nightly_icloud"
      : "standard";
const isSyncTest = variant === "macos_sync_test";
const isNightlyIcloud = variant === "macos_nightly_icloud";
const platform = args.platform ?? process.platform;
const arch = args.arch ?? (process.arch === "arm64" ? "arm64" : "x64");
const distDir = path.resolve(
  args.dist ?? (isSyncTest ? "dist-electron-sync-test" : "dist-electron"),
);

if (!["darwin", "win32"].includes(platform)) {
  throw new Error(`Unsupported platform for pack validation: ${platform}`);
}
if ((isSyncTest || isNightlyIcloud) && platform !== "darwin") {
  throw new Error(`${rawVariant} pack validation is macOS-only`);
}
if (!["arm64", "x64"].includes(arch)) {
  throw new Error(`Unsupported arch for pack validation: ${arch}`);
}

const forbiddenTauriUpdate = path.join(distDir, "latest.json");
if (fs.existsSync(forbiddenTauriUpdate)) {
  throw new Error(`Unexpected Tauri latest.json found in ${distDir}`);
}

if (platform === "darwin") {
  const macOutDir = arch === "arm64" ? path.join(distDir, "mac-arm64") : path.join(distDir, "mac");
  const productName = isSyncTest ? "Quill Sync Test" : "Quill";
  const appDir = path.join(macOutDir, `${productName}.app`);
  if (!fs.existsSync(appDir)) {
    throw new Error(`Unpacked macOS app not found at ${appDir}`);
  }
  const contentsDir = path.join(appDir, "Contents");
  const resourcesDir = path.join(contentsDir, "Resources");

  const requiredFiles = [
    path.join(contentsDir, "MacOS", productName),
    path.join(contentsDir, "Info.plist"),
    path.join(resourcesDir, "app.asar"),
    path.join(resourcesDir, "icon.icns"),
    path.join(resourcesDir, "quill-mcp"),
    path.join(resourcesDir, "libpdfium.dylib"),
    path.join(resourcesDir, "dict.db"),
    path.join(resourcesDir, "quill-node", "index.node"),
  ];
  for (const file of requiredFiles) {
    if (!fs.existsSync(file)) {
      throw new Error(`Missing expected packaged file: ${file}`);
    }
  }

  assertBinaryArch(path.join(contentsDir, "MacOS", productName), arch);
  assertBinaryArch(path.join(resourcesDir, "quill-mcp"), arch);
  assertBinaryArch(path.join(resourcesDir, "libpdfium.dylib"), arch);
  assertBinaryArch(path.join(resourcesDir, "quill-node", "index.node"), arch);
  assertBinaryBuildVariant(path.join(resourcesDir, "quill-mcp"), variant);
  assertBinaryBuildVariant(path.join(resourcesDir, "quill-node", "index.node"), variant);
  assertPdfjsPackLayout(resourcesDir);

  const mainBundleJs = readAsarTextFile(path.join(resourcesDir, "app.asar"), "out/main/index.js");
  assertMainBundleContentVariant(mainBundleJs, variant, "app.asar:out/main/index.js");
  assertRendererBundleLogoVariant(path.join(resourcesDir, "app.asar"), variant);

  const asarPkg = JSON.parse(
    readAsarTextFile(path.join(resourcesDir, "app.asar"), "package.json"),
  );
  if (isSyncTest) {
    if (asarPkg.productName !== "Quill Sync Test") {
      throw new Error(
        `app.asar:package.json productName mismatch for Quill Sync Test: expected "Quill Sync Test", got ${JSON.stringify(asarPkg.productName)}`,
      );
    }
  } else {
    if (asarPkg.productName === "Quill Sync Test") {
      throw new Error("Standard/Nightly app.asar:package.json must not declare Quill Sync Test productName");
    }
    if (isNightlyIcloud) {
      if (asarPkg.productName !== "Quill") {
        throw new Error(
          `Mac Nightly app.asar:package.json productName mismatch: expected "Quill", got ${JSON.stringify(asarPkg.productName)}`,
        );
      }
      if (
        typeof asarPkg.version !== "string" ||
        !/^\d+\.\d+\.\d+-nightly\.\d{12}$/.test(asarPkg.version)
      ) {
        throw new Error(
          `Mac Nightly app.asar:package.json must declare a strict nightly version, got ${JSON.stringify(asarPkg.version)}`,
        );
      }
    }
  }

  const infoPlist = fs.readFileSync(path.join(contentsDir, "Info.plist"), "utf8");
  if (!/<key>CFBundleIconFile<\/key>\s*<string>icon\.icns<\/string>/.test(infoPlist)) {
    throw new Error("Info.plist must declare CFBundleIconFile as icon.icns");
  }
  if (infoPlist.includes("<key>CFBundleIconName</key>")) {
    throw new Error("Info.plist must not declare CFBundleIconName when using baked icon.icns");
  }
  if (fs.existsSync(path.join(resourcesDir, "Assets.car"))) {
    throw new Error("Unexpected Assets.car found alongside baked icon.icns");
  }

  const packagedIconSha = sha256File(path.join(resourcesDir, "icon.icns"));
  const prodIconSha = sha256File(PROD_MAC_ICON_PATH);
  const syncTestIconSha = fs.existsSync(SYNC_TEST_MAC_ICON_PATH)
    ? sha256File(SYNC_TEST_MAC_ICON_PATH)
    : null;
  if (isSyncTest) {
    if (!syncTestIconSha) {
      throw new Error(`Missing dedicated sync-test icon source at ${SYNC_TEST_MAC_ICON_PATH}`);
    }
    if (syncTestIconSha === prodIconSha) {
      throw new Error("Dedicated build/icons/sync-test.icns must differ from production icon.icns");
    }
    if (packagedIconSha !== syncTestIconSha) {
      throw new Error(
        `Quill Sync Test Contents/Resources/icon.icns mismatch: expected ${syncTestIconSha}, got ${packagedIconSha}`,
      );
    }
    if (packagedIconSha === prodIconSha) {
      throw new Error("Quill Sync Test must not package production icon.icns");
    }
  } else {
    if (packagedIconSha !== prodIconSha) {
      throw new Error(
        `Standard Quill Contents/Resources/icon.icns mismatch: expected ${prodIconSha}, got ${packagedIconSha}`,
      );
    }
    if (syncTestIconSha && packagedIconSha === syncTestIconSha) {
      throw new Error("Standard Quill must not package sync-test.icns");
    }
  }

  if (isSyncTest) {
    for (const expected of [
      "<string>com.wycstudios.quill.test</string>",
      "<string>Quill Sync Test</string>",
    ]) {
      if (!infoPlist.includes(expected)) {
        throw new Error(`Info.plist missing expected sync-test entry ${expected}`);
      }
    }
    if (infoPlist.includes("<string>com.wycstudios.quill</string>")) {
      throw new Error("Quill Sync Test Info.plist must not reference production bundle ID");
    }
    if (infoPlist.includes("<key>CFBundleDocumentTypes</key>")) {
      throw new Error(
        "Quill Sync Test Info.plist must not register CFBundleDocumentTypes (prevents default handler takeover)",
      );
    }
  } else {
    for (const expected of ["com.wycstudios.quill", "epub", "pdf"]) {
      if (!infoPlist.includes(expected)) {
        throw new Error(`Info.plist missing expected entry "${expected}"`);
      }
    }
    if (infoPlist.includes("com.wycstudios.quill.test")) {
      throw new Error("Standard/Nightly Quill Info.plist must not reference sync-test bundle ID");
    }
    if (isNightlyIcloud) {
      const shortVersionMatch =
        /<key>CFBundleShortVersionString<\/key>\s*<string>([^<]+)<\/string>/.exec(infoPlist);
      const shortVersion = shortVersionMatch?.[1] ?? "";
      if (!/^\d+\.\d+\.\d+-nightly\.\d{12}$/.test(shortVersion)) {
        throw new Error(
          `Mac Nightly Info.plist CFBundleShortVersionString must match strict nightly format, got ${JSON.stringify(shortVersion)}`,
        );
      }
    }
  }

  const profilePath = path.join(contentsDir, "embedded.provisionprofile");
  const expectProfile = isSyncTest || args["expect-provisioning-profile"] === "true";
  if (expectProfile) {
    if (!fs.existsSync(profilePath) || fs.statSync(profilePath).size === 0) {
      throw new Error(`Missing or empty embedded provisioning profile at ${profilePath}`);
    }
    if (process.platform === "darwin") {
      validateProvisioningProfileFile(
        profilePath,
        isSyncTest
          ? SYNC_TEST_PROFILE_POLICY
          : isNightlyIcloud
            ? MACOS_NIGHTLY_ICLOUD_PROFILE_POLICY
            : STANDARD_PROFILE_POLICY,
      );
    }
  } else if (fs.existsSync(profilePath)) {
    throw new Error(`Unexpected embedded provisioning profile found in unsigned/unprofiled bundle at ${profilePath}`);
  }

  const helperPrefix = `${productName} Helper`;
  const frameworksDir = path.join(contentsDir, "Frameworks");
  if (fs.existsSync(frameworksDir)) {
    for (const entry of fs.readdirSync(frameworksDir)) {
      if (!entry.startsWith(helperPrefix) || !entry.endsWith(".app")) continue;
      const helperProfile = path.join(frameworksDir, entry, "Contents", "embedded.provisionprofile");
      if (fs.existsSync(helperProfile)) {
        throw new Error(`Helper bundle must not contain an embedded provisioning profile: ${helperProfile}`);
      }
    }
  }

  const dictDbPath = path.join(resourcesDir, "dict.db");
  const appUpdateYmlPath = path.join(resourcesDir, "app-update.yml");
  if (isSyncTest) {
    if (fs.existsSync(appUpdateYmlPath)) {
      throw new Error(`Quill Sync Test must not ship app-update.yml at ${appUpdateYmlPath}`);
    }
  } else if (args["require-app-update"] === "true") {
    const dictBytes = fs.statSync(dictDbPath).size;
    if (dictBytes < 1_000_000) {
      throw new Error(
        `Production bundle contains a stub/fixture dict.db (${dictBytes} bytes); expected full production dict.db`,
      );
    }
    if (!fs.existsSync(appUpdateYmlPath)) {
      throw new Error(`Missing ${appUpdateYmlPath}`);
    }
    const updateCfg = yaml.load(fs.readFileSync(appUpdateYmlPath, "utf8"));
    if (updateCfg?.provider !== "github" || updateCfg?.owner !== "yicheng47" || updateCfg?.repo !== "quill") {
      throw new Error(`Unexpected app-update.yml contents: ${JSON.stringify(updateCfg)}`);
    }
  }

  if (args["verify-signed"] === "true") {
    verifySignedMacBundle({
      appDir,
      variant,
      sourceProfilePath: args["source-profile"],
    });
  }

  console.log(`Validated macOS (${arch}, ${rawVariant}) unpacked bundle at ${appDir}`);
} else {
  const winOutDir = path.join(distDir, "win-unpacked");
  if (!fs.existsSync(winOutDir)) {
    throw new Error(`Unpacked Windows app not found at ${winOutDir}`);
  }
  const resourcesDir = path.join(winOutDir, "resources");

  const requiredFiles = [
    path.join(winOutDir, "Quill.exe"),
    path.join(resourcesDir, "app.asar"),
    path.join(resourcesDir, "quill-mcp.exe"),
    path.join(resourcesDir, "pdfium.dll"),
    path.join(resourcesDir, "dict.db"),
    path.join(resourcesDir, "quill-node", "index.node"),
  ];
  for (const file of requiredFiles) {
    if (!fs.existsSync(file)) {
      throw new Error(`Missing expected packaged file: ${file}`);
    }
  }

  if (args["require-app-update"] === "true") {
    const dictBytes = fs.statSync(path.join(resourcesDir, "dict.db")).size;
    if (dictBytes < 1_000_000) {
      throw new Error(
        `Production bundle contains a stub/fixture dict.db (${dictBytes} bytes); expected full production dict.db`,
      );
    }
  }

  assertBinaryArch(path.join(winOutDir, "Quill.exe"), "x64");
  assertBinaryArch(path.join(resourcesDir, "quill-mcp.exe"), "x64");
  assertBinaryArch(path.join(resourcesDir, "pdfium.dll"), "x64");
  assertBinaryArch(path.join(resourcesDir, "quill-node", "index.node"), "x64");
  assertBinaryBuildVariant(path.join(resourcesDir, "quill-mcp.exe"), "standard");
  assertBinaryBuildVariant(path.join(resourcesDir, "quill-node", "index.node"), "standard");
  assertPdfjsPackLayout(resourcesDir);

  const mainBundleJs = readAsarTextFile(path.join(resourcesDir, "app.asar"), "out/main/index.js");
  assertMainBundleContentVariant(mainBundleJs, "standard", "app.asar:out/main/index.js");
  assertRendererBundleLogoVariant(path.join(resourcesDir, "app.asar"), "standard");

  console.log(`Validated Windows (${arch}) unpacked bundle at ${winOutDir}`);
}
