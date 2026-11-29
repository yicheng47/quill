# 344 M1 — Direct PDF.js Viewer & QuadPoints Anchors

**Starting point.** Issues [#344](https://github.com/yicheng47/quill/issues/344), [#282](https://github.com/yicheng47/quill/issues/282), and core [#364](https://github.com/yicheng47/quill/issues/364). Work only in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-344-direct-pdfjs-reader` on branch `feat/344-direct-pdfjs-reader`, based on `origin/main` `ab31e0d`. Never touch the root checkout. Read the [spec](../../features/344-pdf-render-upgrade.md) and [AGENTS.md](../../../AGENTS.md) first.

**Problem and outcome.** Leave `public/foliate-js` strictly for EPUB and other non-PDF formats, and move PDF rendering in `src/pages/Reader.tsx` onto a direct `pdfjs-dist` (`6.5.438`) viewer (`src/reader/pdf/`) with range-streamed loading, lazy page-size probing, bounded canvas pixels, task cancellation, real scroll virtualization/teardown, native cross-page selection, and versioned PDF user-space `QuadPoints` locators (`pdf:v1:`) stored in existing `current_cfi` / `cfi_range` / `cfi` columns.

**Read first.**

- Reader & helpers: `src/pages/Reader.tsx`, `src/pages/Reader.test.tsx`, `src/lib/highlightPalette.ts`, `src/lib/fadingScrollbars.ts`, `src/utils/highlightSort.ts`, `src/utils/savedItemPages.ts`, `src/utils/aiStream.ts`, `src/components/BookmarksPanel.tsx`, `src/components/ReaderBottomPills.tsx`.
- Build & packaging: `package.json`, `vite.config.ts`, `electron.vite.config.ts`, `electron-builder.ts`, `electron/main/protocols.ts`, `scripts/validate-pack.mjs`.

## Deliverables & Boundaries

**Boundaries:** Zero edits to `public/foliate-js/`, `crates/quill-core/migrations/`, or `crates/quill-core/src/`. No new UI surfaces (reuse all existing Dawn/Nocturne Reader chrome, overlays, pills, islands, context menu, and highlight toolbar).

1. **PDF.js dependency & asset bundling:** Pin `pdfjs-dist` `6.5.438` in `package.json`. Import its worker via Vite `?url` (`pdfjs-dist/build/pdf.worker.min.mjs?url`). Add a lightweight Vite plugin shared by `vite.config.ts` and `electron.vite.config.ts` that serves `/pdfjs-assets/{cmaps,standard_fonts,wasm,iccs}/*` from `node_modules/pdfjs-dist/` in dev and copies them into `out/renderer/pdfjs-assets/` on build (packed cleanly inside `app.asar`, no `app.asar.unpacked`). Exclude `!out/renderer/foliate-js/vendor/pdfjs/**` in `electron-builder.ts`.
2. **PDF locator & `QuadPoints` helpers:** Add `src/lib/pdfLocator.ts` implementing `pdf:v1:p<page>` (page-only) and `pdf:v1:p<start>[-<end>];r=<page>:<x1>,<y1>,<x2>,<y2>|...` (line-coalesced PDF user-space rects, 2-decimal precision, top-to-bottom order), `pdfRectToQuadPoints`, and legacy `epubcfi(/6/...)` / `page:<idx>` parsing. Update `src/utils/highlightSort.ts` (`extractPdfPageIndex`, within-page `y2`-desc / `x1`-asc sorting) and `src/utils/savedItemPages.ts` (`resolvePdfPageFromCfi`) with thorough unit tests.
3. **Transport, render scheduler & legacy fallback:** Add `src/reader/pdf/pdfjs.ts`, `src/reader/pdf/pdfTransport.ts` (`PDFDataRangeTransport` over `quill-file://` `206` byte ranges with `200` full-buffer fallback and `AbortController` cleanup), `src/reader/pdf/pdfRenderScheduler.ts` (`MAX_CANVAS_PIXELS = 8_388_608`, `MAX_CANVAS_DIM = 4096`, max 2 concurrent renders, visible-first priority, `RenderTask.cancel()` + generation guards, `PDFPageProxy` LRU of 24 calling `page.cleanup()` on eviction), and `src/reader/pdf/pdfTextMatch.ts` (best-effort text-layer match for legacy `epubcfi` highlights with `text_content`), all unit-tested.
4. **Direct `PdfViewer` & `Reader.tsx` adapter integration:** Extract `src/reader/types.ts` (`ReaderViewerHandle`) and build `src/reader/pdf/PdfPageView.tsx` + `src/reader/pdf/PdfViewer.tsx`:
   - Scroll and paginated modes, single and two-page spreads, fit-width and `50–300%` numeric zoom (`fitPercent`, `reader-zoom-${bookId}`, `Cmd/Ctrl +/-/0`, `resize-dragging` suppression).
   - Lazy page-size probing (page 1 + start page immediately; rest hydrated incrementally without shifting the visible scroll anchor).
   - Scroll-driven virtualization sweep (`+/-1.0` viewport mount, `+/-1.75` unmount) that cancels tasks, zeroes `canvas.width = 0; canvas.height = 0`, detaches page DOM layers, and calls `page.cleanup()`.
   - Double-buffered swap-on-complete canvas rendering (previous canvas CSS-scaled during zoom, zero white flash, unchanged-scale skip) and CSS `--scale-factor` / `TextLayer.update` scaling without re-streaming text on zoom.
   - Official `TextLayer` + scoped `pdf_viewer.css` styles with native cross-page selection, `AnnotationLayer` with internal-link jump + history stack (`canGoBack` / `Back to p. N`) and safe external-link handling, SVG highlight overlay via `viewport.convertToViewportRectangle` + `resolveHighlightAppearance`, click-to-edit `HighlightToolbar`, temporary jump-flash annotations, `pdf.getOutline()` TOC, Quill fading scrollbars, and existing `getPdfOverlays(theme)` + `brightness`.
   - Wire `book.format === "pdf"` to `PdfViewer` in `src/pages/Reader.tsx` while keeping `<foliate-view>` untouched for EPUB and other formats. Add/update unit tests in `PdfViewer.test.tsx` and `Reader.test.tsx`.

**Non-goals:** In-book search UI (`#344` Phase 3), image-safe PDF theme toggle (`#344` Phase 2), embedded PDF binary annotation read/write/export (`#364`), `public/foliate-js` edits, Rust/SQLite changes.

## Validation & Handoffs

- **Automated (`coder`):** `make typecheck`, `make lint`, `npm test`, `npm run electron:build`, unpacked pack check (`CSC_IDENTITY_AUTO_DISCOVERY=false QUILL_PACK_ALLOW_DEBUG=1 npx electron-builder --mac --dir --publish never && node scripts/validate-pack.mjs`, also verifying `out/renderer/pdfjs-assets` and no `app.asar.unpacked`), and `git status` confirming zero changes under `public/foliate-js/` and `crates/`. Hand clean commits to `reviewer` before pushing.
- **Review (`reviewer`):** Audit `pdfLocator.ts`, range transport error/abort paths, render cancellation/LRU cleanup, virtualization teardown, cross-page selection/highlight geometry, legacy `epubcfi` fallback, EPUB non-regression, and Vite/Electron packaging. Name live checks in clean review; apply `reviewed` on final PR head.
- **Live QA (`qa`, macOS, `make dev` on `com.wycstudios.quill-dev`, never touching installed Quill):** Run **RDR-04**, **RDR-05**, **RDR-06 (PDF + EPUB)**, **RDR-07**, **RDR-09**, **RDR-10**, **P-1**, **P-2**, **P-3**, and **RDR-01** from the spec using `~/QuillTestCorpus/` (`01`, `05`, `06`, `07`). Compare `RDR-10` time-to-first-page and renderer memory before/after scrolling 50+ pages, zooming to 250%, and closing the reader window. Back up and restore `~/Library/Application Support/com.wycstudios.quill-dev` before mutating. Check port 1430 before launch. Save screenshots outside the repo and record the run in `docs/tests/runs/344-m1-direct-pdfjs-reader-mac.md`.

## Authorization

`neon trio`, approved by Jason on 2026-11-29. Authorized to commit on `feat/344-direct-pdfjs-reader` (folding this brief into an implementation commit and review/QA fixes into the commits they correct), push, open a PR against `main` (`Part of #344`, `Closes #282`, `Part of #364`) with `risk-high`, `needs-live-test` (removed by `qa` after required checks pass), and `reviewed` (added by `reviewer` on the final head), drive CI green on macOS and Windows, and stop. Jason merges.
