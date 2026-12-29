import path from "node:path";
import { defineConfig, mergeConfig } from "electron-vite";
import type { UserConfig as ViteUserConfig } from "vite";
import viteConfig from "./vite.config";

if (process.platform !== "darwin") {
  throw new Error("electron.vite.nightly-mac.config.ts is macOS-only");
}

const { plugins, clearScreen, server } = viteConfig as ViteUserConfig;
const sharedRenderer: ViteUserConfig = { plugins, clearScreen, server };

export default defineConfig({
  main: {
    define: {
      __QUILL_APP_VARIANT__: JSON.stringify("macos_nightly_icloud"),
      __QUILL_EXPECTED_PRODUCT_NAME__: JSON.stringify("Quill"),
      __QUILL_EXPECTED_BUNDLE_ID__: JSON.stringify("com.wycstudios.quill"),
      __QUILL_EXPECTED_ICLOUD_CONTAINER_ID__: JSON.stringify("iCloud.com.wycstudios.quill"),
      __QUILL_EXPECTED_TEAM_ID__: JSON.stringify("49B2V2W538"),
    },
    build: {
      outDir: "out-nightly-mac/main",
      externalizeDeps: {
        include: ["electron-updater"],
      },
      rollupOptions: {
        input: path.resolve(__dirname, "electron/main/index.ts"),
      },
    },
  },
  preload: {
    build: {
      outDir: "out-nightly-mac/preload",
      externalizeDeps: true,
      rollupOptions: {
        input: path.resolve(__dirname, "electron/preload/index.ts"),
        output: {
          format: "cjs",
          entryFileNames: "[name].cjs",
        },
      },
    },
  },
  renderer: mergeConfig(sharedRenderer, {
    root: ".",
    define: {
      // Standard Quill UI (no test badge); sync visibility comes solely from native quill-core.
      __QUILL_APP_VARIANT__: JSON.stringify("standard"),
    },
    plugins: [
      {
        name: "quill-app-base",
        enforce: "post",
        // electron-vite forces "./" in production; reader routes need origin-relative assets.
        config: () => ({ base: "/" }),
      },
    ],
    build: {
      outDir: "out-nightly-mac/renderer",
      rollupOptions: {
        input: path.resolve(__dirname, "index.html"),
      },
    },
  }),
});
