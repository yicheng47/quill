import fs from "node:fs";
import path from "node:path";
import type { Configuration } from "electron-builder";
import {
  isStrictNightlyVersion,
  resolveMacBundleVersion,
  resolveMacNightlySigningConfig,
  stageNightlyMacNativeResourcesIntoPack,
} from "./electron/packaging/artifacts";

if (process.platform !== "darwin") {
  throw new Error("electron-builder.nightly-mac.ts is macOS-only");
}

const pkgJson = JSON.parse(
  fs.readFileSync(path.resolve(process.cwd(), "package.json"), "utf8"),
) as { version: string };

if (!isStrictNightlyVersion(pkgJson.version)) {
  throw new Error(
    `electron-builder.nightly-mac.ts requires a strict nightly package version (X.Y.Z-nightly.YYYYMMDDHHMM), got ${pkgJson.version}`,
  );
}

const macSigning = resolveMacNightlySigningConfig(process.cwd(), process.env, {
  allowUnsignedDebugPack: process.env.QUILL_PACK_ALLOW_DEBUG === "1",
});

const config: Configuration = {
  appId: "com.wycstudios.quill",
  productName: "Quill",
  extraMetadata: {
    productName: "Quill",
  },
  copyright: "Copyright © 2026 wyc studios",
  directories: {
    buildResources: "build",
    output: "dist-electron",
  },
  asar: true,
  files: [
    {
      from: "out-nightly-mac",
      to: "out",
      filter: [
        "**/*",
        "!native/**",
        "!renderer/foliate-js/.git*",
        "!renderer/foliate-js/.github/**",
        "!renderer/foliate-js/vendor/pdfjs/**",
      ],
    },
    "!out/**",
    "!out-sync-test/**",
    "!node_modules/pdfjs-dist/**",
    "!node_modules/@napi-rs/**",
    "!node_modules/@emnapi/**",
    "package.json",
  ],
  publish: [
    {
      provider: "github",
      owner: "yicheng47",
      repo: "quill",
    },
  ],
  // Keep latest-mac.yml filename even on -nightly. builds.
  detectUpdateChannel: false,
  fileAssociations: [
    {
      ext: "epub",
      name: "EPUB Ebook",
      description: "EPUB Ebook",
      mimeType: "application/epub+zip",
      role: "Viewer",
    },
    {
      ext: "pdf",
      name: "PDF Document",
      description: "PDF Document",
      mimeType: "application/pdf",
      role: "Viewer",
    },
  ],
  mac: {
    icon: "build/icons/icon.icns",
    target: ["dmg", "zip"],
    artifactName: "${productName}-${version}-${arch}-mac.${ext}",
    bundleShortVersion: pkgJson.version,
    bundleVersion: resolveMacBundleVersion(pkgJson.version),
    darkModeSupport: true,
    hardenedRuntime: true,
    gatekeeperAssess: false,
    strictVerify: true,
    entitlements: macSigning.entitlements,
    entitlementsInherit: macSigning.entitlementsInherit,
    ...(macSigning.provisioningProfile
      ? { provisioningProfile: macSigning.provisioningProfile }
      : {}),
    binaries: [
      "Contents/Resources/quill-mcp",
      "Contents/Resources/libpdfium.dylib",
      "Contents/Resources/quill-node/index.node",
    ],
  },
  dmg: {
    icon: "build/icons/icon.icns",
    artifactName: "${productName}-${version}-${arch}.${ext}",
  },
  afterPack: stageNightlyMacNativeResourcesIntoPack,
};

export default config;
