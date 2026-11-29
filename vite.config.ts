/// <reference types="vitest/config" />
import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import type { IncomingMessage, ServerResponse } from "node:http";
import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

const PDFJS_ASSET_PREFIX = "/pdfjs-assets/";
const PDFJS_ASSET_DIRS = ["cmaps", "standard_fonts", "wasm", "iccs"] as const;
const PDFJS_ASSET_DIR_SET = new Set<string>(PDFJS_ASSET_DIRS);

const PDFJS_ASSET_MIME: Record<string, string> = {
  ".wasm": "application/wasm",
  ".js": "application/javascript; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".bcmap": "application/octet-stream",
  ".pfb": "application/octet-stream",
  ".ttf": "font/ttf",
  ".otf": "font/otf",
  ".icc": "application/octet-stream",
};

function resolvePdfjsPackageDir(): string {
  const require = createRequire(import.meta.url);
  return path.dirname(require.resolve("pdfjs-dist/package.json"));
}

function createPdfjsAssetMiddleware(pdfjsDir: string) {
  return (req: IncomingMessage, res: ServerResponse, next: () => void) => {
    if (!req.url || (req.method !== "GET" && req.method !== "HEAD")) {
      next();
      return;
    }

    let pathname: string;
    try {
      pathname = decodeURIComponent(new URL(req.url, "http://localhost").pathname);
    } catch {
      next();
      return;
    }

    if (!pathname.startsWith(PDFJS_ASSET_PREFIX)) {
      next();
      return;
    }

    const rel = pathname.slice(PDFJS_ASSET_PREFIX.length);
    const slashIdx = rel.indexOf("/");
    if (slashIdx <= 0) {
      next();
      return;
    }
    const bucket = rel.slice(0, slashIdx);
    const rest = rel.slice(slashIdx + 1);
    if (!PDFJS_ASSET_DIR_SET.has(bucket) || !rest) {
      next();
      return;
    }

    const bucketRoot = path.resolve(pdfjsDir, bucket);
    const candidate = path.resolve(bucketRoot, rest);
    if (candidate !== bucketRoot && !candidate.startsWith(bucketRoot + path.sep)) {
      next();
      return;
    }

    try {
      const stat = fs.statSync(candidate);
      if (!stat.isFile()) {
        next();
        return;
      }
      const ext = path.extname(candidate).toLowerCase();
      res.statusCode = 200;
      res.setHeader("Content-Type", PDFJS_ASSET_MIME[ext] ?? "application/octet-stream");
      res.setHeader("Content-Length", String(stat.size));
      if (req.method === "HEAD") {
        res.end();
        return;
      }
      fs.createReadStream(candidate).pipe(res);
    } catch {
      next();
    }
  };
}

function pdfjsStaticAssets(): Plugin {
  const pdfjsDir = resolvePdfjsPackageDir();
  let isBuild = false;
  let outDir = "";

  return {
    name: "quill-pdfjs-static-assets",
    configResolved(config) {
      isBuild = config.command === "build";
      outDir = path.resolve(config.root, config.build.outDir);
    },
    configureServer(server) {
      server.middlewares.use(createPdfjsAssetMiddleware(pdfjsDir));
    },
    configurePreviewServer(server) {
      server.middlewares.use(createPdfjsAssetMiddleware(pdfjsDir));
    },
    closeBundle() {
      if (!isBuild || !outDir) return;
      const destBase = path.join(outDir, "pdfjs-assets");
      for (const dir of PDFJS_ASSET_DIRS) {
        const src = path.join(pdfjsDir, dir);
        if (!fs.existsSync(src)) continue;
        const dest = path.join(destBase, dir);
        fs.mkdirSync(path.dirname(dest), { recursive: true });
        fs.cpSync(src, dest, { recursive: true, force: true });
      }
    },
  };
}

// https://vite.dev/config/
export default defineConfig({
  plugins: [react(), tailwindcss(), pdfjsStaticAssets()],

  clearScreen: false,
  server: {
    port: 1430,
    strictPort: true,
    watch: {
      ignored: [
        "**/crates/**",
        "**/electron/**",
        "**/target/**",
        "**/.worktrees/**",
      ],
    },
  },
  test: {
    // Vitest globs dot-directories, so without this a run would pick up
    // the tests of every worktree nested under `.worktrees/`.
    include: ["src/**/*.{test,spec}.{ts,tsx}", "electron/**/*.{test,spec}.ts"],
  },
});
