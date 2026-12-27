import console from "node:console";
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import yaml from "js-yaml";
import { assertBinaryArch } from "./binary-arch.mjs";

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

function readAsarFileList(asarPath) {
  const buf = fs.readFileSync(asarPath);
  const headerSize = buf.readUInt32LE(12);
  const header = JSON.parse(buf.subarray(16, 16 + headerSize).toString("utf8"));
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
const platform = args.platform ?? process.platform;
const arch = args.arch ?? (process.arch === "arm64" ? "arm64" : "x64");
const distDir = path.resolve(args.dist ?? "dist-electron");

if (!["darwin", "win32"].includes(platform)) {
  throw new Error(`Unsupported platform for pack validation: ${platform}`);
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
  const appDir = path.join(macOutDir, "Quill.app");
  if (!fs.existsSync(appDir)) {
    throw new Error(`Unpacked macOS app not found at ${appDir}`);
  }
  const contentsDir = path.join(appDir, "Contents");
  const resourcesDir = path.join(contentsDir, "Resources");

  const requiredFiles = [
    path.join(contentsDir, "MacOS", "Quill"),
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

  assertBinaryArch(path.join(contentsDir, "MacOS", "Quill"), arch);
  assertBinaryArch(path.join(resourcesDir, "quill-mcp"), arch);
  assertBinaryArch(path.join(resourcesDir, "libpdfium.dylib"), arch);
  assertBinaryArch(path.join(resourcesDir, "quill-node", "index.node"), arch);
  assertPdfjsPackLayout(resourcesDir);

  const infoPlist = fs.readFileSync(path.join(contentsDir, "Info.plist"), "utf8");
  for (const expected of ["com.wycstudios.quill", "epub", "pdf"]) {
    if (!infoPlist.includes(expected)) {
      throw new Error(`Info.plist missing expected entry "${expected}"`);
    }
  }

  const profilePath = path.join(contentsDir, "embedded.provisionprofile");
  const expectProfile = args["expect-provisioning-profile"] === "true";
  if (expectProfile) {
    if (!fs.existsSync(profilePath) || fs.statSync(profilePath).size === 0) {
      throw new Error(`Missing or empty embedded provisioning profile at ${profilePath}`);
    }
  } else if (fs.existsSync(profilePath)) {
    throw new Error(`Unexpected embedded provisioning profile found in unsigned/unprofiled bundle at ${profilePath}`);
  }

  const frameworksDir = path.join(contentsDir, "Frameworks");
  if (fs.existsSync(frameworksDir)) {
    for (const entry of fs.readdirSync(frameworksDir)) {
      if (!entry.startsWith("Quill Helper") || !entry.endsWith(".app")) continue;
      const helperProfile = path.join(frameworksDir, entry, "Contents", "embedded.provisionprofile");
      if (fs.existsSync(helperProfile)) {
        throw new Error(`Helper bundle must not contain an embedded provisioning profile: ${helperProfile}`);
      }
    }
  }

  const dictDbPath = path.join(resourcesDir, "dict.db");
  const appUpdateYmlPath = path.join(resourcesDir, "app-update.yml");
  if (args["require-app-update"] === "true") {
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

  console.log(`Validated macOS (${arch}) unpacked bundle at ${appDir}`);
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
  assertPdfjsPackLayout(resourcesDir);

  console.log(`Validated Windows (${arch}) unpacked bundle at ${winOutDir}`);
}
