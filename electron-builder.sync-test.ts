import fs from "node:fs";
import path from "node:path";
import type { Configuration } from "electron-builder";
import {
  SYNC_TEST_APP_ID,
  SYNC_TEST_PRODUCT_NAME,
  resolveMacBundleVersion,
  resolveMacSyncTestSigningConfig,
  stageSyncTestNativeResourcesIntoPack,
} from "./electron/packaging/artifacts";

if (process.platform !== "darwin") {
  throw new Error("electron-builder.sync-test.ts is macOS-only");
}

const pkgJson = JSON.parse(
  fs.readFileSync(path.resolve(process.cwd(), "package.json"), "utf8"),
) as { version: string };
const macSigning = resolveMacSyncTestSigningConfig(process.cwd());

const config: Configuration = {
  appId: SYNC_TEST_APP_ID,
  productName: SYNC_TEST_PRODUCT_NAME,
  extraMetadata: {
    productName: SYNC_TEST_PRODUCT_NAME,
  },
  copyright: "Copyright © 2026 wyc studios",
  directories: {
    buildResources: "build",
    output: "dist-electron-sync-test",
  },
  asar: true,
  files: [
    {
      from: "out-sync-test",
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
    "!node_modules/pdfjs-dist/**",
    "!node_modules/@napi-rs/**",
    "!node_modules/@emnapi/**",
    "package.json",
  ],
  publish: null,
  detectUpdateChannel: false,
  // Explicitly omit file associations so Quill Sync Test.app never claims
  // `.epub` or `.pdf` default handlers from installed Quill.app.
  fileAssociations: [],
  mac: {
    icon: "build/icons/sync-test.icns",
    target: ["dir"],
    bundleShortVersion: pkgJson.version,
    bundleVersion: resolveMacBundleVersion(pkgJson.version),
    darkModeSupport: true,
    hardenedRuntime: true,
    gatekeeperAssess: false,
    strictVerify: true,
    notarize: false,
    entitlements: macSigning.entitlements,
    entitlementsInherit: macSigning.entitlementsInherit,
    provisioningProfile: macSigning.provisioningProfile,
    binaries: [
      "Contents/Resources/quill-mcp",
      "Contents/Resources/libpdfium.dylib",
      "Contents/Resources/quill-node/index.node",
    ],
  },
  afterPack: stageSyncTestNativeResourcesIntoPack,
};

export default config;
