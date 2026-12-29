import path from "node:path";
import { defineConfig, mergeConfig } from "electron-vite";
import type { UserConfig as ViteUserConfig } from "vite";
import viteConfig from "./vite.config";

if (process.platform !== "darwin") {
  throw new Error("electron.vite.sync-test.config.ts is macOS-only");
}

const { plugins, clearScreen, server } = viteConfig as ViteUserConfig;
const sharedRenderer: ViteUserConfig = { plugins, clearScreen, server };

export default defineConfig({
  main: {
    define: {
      __QUILL_APP_VARIANT__: JSON.stringify("macos_sync_test"),
      __QUILL_EXPECTED_PRODUCT_NAME__: JSON.stringify("Quill Sync Test"),
      __QUILL_EXPECTED_BUNDLE_ID__: JSON.stringify("com.wycstudios.quill.test"),
      __QUILL_EXPECTED_ICLOUD_CONTAINER_ID__: JSON.stringify("iCloud.com.wycstudios.quill.test"),
      __QUILL_EXPECTED_TEAM_ID__: JSON.stringify("49B2V2W538"),
    },
    build: {
      outDir: "out-sync-test/main",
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
      outDir: "out-sync-test/preload",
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
      __QUILL_APP_VARIANT__: JSON.stringify("macos_sync_test"),
    },
    plugins: [
      {
        name: "quill-sync-test-app-base",
        enforce: "post",
        config: () => ({ base: "/" }),
        transformIndexHtml(html: string) {
          return html.replace(/<title>Quill<\/title>/, "<title>Quill Sync Test</title>");
        },
      },
    ],
    build: {
      outDir: "out-sync-test/renderer",
      rollupOptions: {
        input: path.resolve(__dirname, "index.html"),
      },
    },
  }),
});
