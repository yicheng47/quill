# 344 — PDF Render Upgrade (Stage 1: Direct PDF.js Viewer & QuadPoints Anchors)

GitHub issues: https://github.com/yicheng47/quill/issues/344, https://github.com/yicheng47/quill/issues/282, https://github.com/yicheng47/quill/issues/364

No new UI design is required for Stage 1: the Reader keeps its existing Dawn/Nocturne toolbar, bottom floating pills (page/spread label, zoom controls, jump-back), TOC island, Highlights/Bookmarks island, Vocab island, Ask Quill panel, context menu, highlight toolbar, and paper themes. Stage 2 follow-ups that introduce new UI (in-book search bar, per-book image-safe PDF theme toggle, embedded PDF annotation export) remain separate `needs-design` specs.

## Motivation

Auditing the current PDF path (`public/foliate-js/pdf.js`, `public/foliate-js/pdf-scroll.js`, `public/foliate-js/fixed-layout.js`, `src/pages/Reader.tsx`) surfaced structural and implementation bottlenecks that degrade large and zoomed PDFs:

- **Broken scroll teardown (memory leak).** `foliate-pdf-scroll` observes rows with `rootMargin: 200%` (`RENDER_BUFFER_VIEWPORTS = 2`) and only unmounts when `distance > 3 * rootHeight` (`UNLOAD_BUFFER_VIEWPORTS = 3`). When a row leaves the 200% margin during normal scrolling, its distance is ~2 viewport heights, so teardown fails and the `IntersectionObserver` never fires again for that row. Scrolled-past pages stay mounted forever, and zoom/resize re-renders every page ever visited.
- **Unbounded canvas memory and overlapping renders.** `pdf.js` renders every page at `zoom * devicePixelRatio` with no pixel cap (~17M px / ~70 MB per page at 3x on Retina), never cancels in-flight `RenderTask`s, leaves superseded `onZoom` promises unresolved, re-streams `TextLayer` and `AnnotationLayer` on every zoom, and pins every visited `PDFPageProxy` and `blob:` URL in an unbounded cache without calling `page.cleanup()` or `URL.revokeObjectURL()`.
- **Upfront open stall.** `Reader.tsx` downloads the entire PDF into a `Blob` before opening, and `PDFScroll.open()` fires `N` parallel `pdf.getPage()` IPC calls upfront (1,298 worker calls on the 1,298-page corpus PDF before page 1 renders).
- **Per-page `<iframe>` and DOM-CFI lock-in.** Wrapping each PDF page in an isolated `<iframe>` prevents cross-page text selection, forces Quill to maintain a forked selection barrier in `yicheng47/foliate-js`, and anchors highlights via fake EPUB CFIs (`epubcfi(/6/N!/...)`) into PDF.js's private `.textLayer` DOM tree, which breaks across PDF.js upgrades and is incompatible with native PDF annotations and Apple `PDFKit`.

With legacy iCloud sync removed (PR `#377`) and Quill Cloud (`#370`) not yet locking a sync schema, separating PDFs onto a direct `pdfjs-dist` viewer with PDF user-space `QuadPoints` anchors now avoids carrying fragile fake-CFI PDF anchors into Quill Cloud while leaving `foliate-js` cleanly scoped to EPUB and other formats.

## Scope

In scope (Stage 1):

- **Format split at the Reader boundary.** Leave `public/foliate-js` strictly for EPUB and other non-PDF formats (zero EPUB regressions, zero submodule edits). Route `book.format === "pdf"` in `src/pages/Reader.tsx` to a dedicated direct `pdfjs-dist` viewer (`src/reader/pdf/`) through a thin shared viewer adapter (`src/reader/types.ts`).
- **Direct `pdfjs-dist` upgrade & clean asset bundling.** Add exact-pinned `pdfjs-dist` (`6.5.438`, Node >= 22.13, Chromium 14x / Electron 45 compatible, includes `GHSA-hq66-cqwq-w95j` fix and modern `TextLayer`). Bundle its worker via Vite `?url` import and serve/copy its `cmaps/`, `standard_fonts/`, `wasm/` (and `iccs/` if present) via a lightweight Vite plugin into `out/renderer/pdfjs-assets/` inside `app.asar` (no `app.asar.unpacked`, no vendored binary blobs committed to git). Exclude `!out/renderer/foliate-js/vendor/pdfjs/**` in `electron-builder.ts` so packaged builds do not ship two copies of PDF.js.
- **Range-streamed PDF loading.** Stream PDFs over `quill-file://` via `PDFDataRangeTransport` (`Range: bytes=...`, `206 Partial Content`, already supported in `electron/main/protocols.ts`) with automatic fallback to full `ArrayBuffer` when a non-range `200` response is returned (e.g., unit tests or web mode).
- **Lazy page-size probing.** Probe page 1 (and the restored start page if different) immediately so rows mount and the initial page renders without waiting for all `N` pages. Hydrate remaining page sizes incrementally or on demand, adjusting `scrollTop` only when a row above the active scroll anchor changes height.
- **Render budget, cancellation, and real virtualization.**
  - Cap canvas backing pixels (`MAX_CANVAS_PIXELS = 8_388_608`, `MAX_CANVAS_DIM = 4096`) and CSS-stretch the canvas to its logical size above the cap, preserving full 2x Retina sharpness up to ~208% zoom on letter pages while bounding per-page canvas memory to ~33.5 MB.
  - Cancel stale `RenderTask`s on zoom, resize, mode/spread switch, and unmount, guarded by per-page monotonic generation counters.
  - Prioritize visible pages before offscreen prefetched pages with bounded render concurrency (max 2 concurrent page renders).
  - Double-buffer or swap-on-complete canvas renders while keeping the previous canvas CSS-scaled during zoom transitions (no white flash or clipped old canvas). Skip re-renders when effective scale is unchanged.
  - Scale `TextLayer` on zoom via CSS `--scale-factor` / `TextLayer.update` rather than re-streaming `page.streamTextContent()` from the worker on every zoom.
  - Virtualize scroll mode with a scroll-driven viewport sweep (mount within `+/-1.0` viewport height, unmount beyond `+/-1.75` viewport heights). On unmount, cancel active tasks, zero `canvas.width = 0; canvas.height = 0`, detach page DOM layers while keeping the sized placeholder, and call `page.cleanup()`. Release cached `PDFPageProxy` handles outside an LRU window (24 pages), and destroy the `PDFDocumentLoadingTask` and abort in-flight range fetches on close.
- **Full Reader parity for PDFs.**
  - Continuous scroll and paginated reading modes, single-page and two-page spreads (`pageColumns`), fit-width and numeric zoom (`50%–300%`) with per-book `reader-zoom-${bookId}` persistence, `fitPercent` reporting for `ReaderBottomPills`, `Cmd/Ctrl +/-/0` shortcuts, `ArrowLeft`/`ArrowRight`, and `resize-dragging` suppression during side-panel drag.
  - Native cross-page text selection across mounted pages in the shared document DOM, accurate selection behavior without empty-space jump (`RDR-05`), Quill fading scrollbars (`installFadingScrollbars`), and existing `getPdfOverlays(theme)` + `brightness` theming.
  - PDF outline (`pdf.getOutline()`) mapped into `TableOfContents`, internal PDF links with jump-back history (`canGoBack` / `Back to p. N`), external links opened safely outside the renderer, and real 1-based PDF page/spread reporting.
- **Versioned PDF locator & PDF user-space `QuadPoints` anchors (`#364` core).**
  - Store versioned `pdf:v1:` locators inside the existing `books.current_cfi`, `highlights.cfi_range`, `bookmarks.cfi`, `vocab_words.cfi`, and `chat_messages.cfi` columns (zero SQLite schema migration).
  - Render PDF highlights in PDF coordinate space (`viewport.convertToViewportRectangle`) using `resolveHighlightAppearance` from `src/lib/highlightPalette.ts`, supporting single-page and cross-page highlights, click-to-edit `HighlightToolbar` (recolor, Ask Quill, delete), temporary jump-flash annotations from Ask Quill / Vocab, and page sorting in `HighlightsView`.
  - Keep read/jump/display compatibility for existing local legacy PDF records (`epubcfi(/6/...)` and `page:N`): page navigation and `p. N` labels resolve directly, and legacy highlights render on page mount via best-effort normalized `text_content` matching against that page's text layer.

Out of scope (Stage 2 follow-ups):

- In-book search UI for PDF and EPUB (`#344` Phase 3, `needs-design`).
- Per-book or image-safe dark/sepia PDF theme toggle (`#344` Phase 2, `needs-design`).
- Reading or writing embedded PDF `/Subtype /Highlight` binary annotations / PDF export (`#364` write-back).
- Touching `public/foliate-js`, EPUB rendering, SQLite migrations (`001`–`014`), or Rust backend commands.

## Architecture & Data Contracts

### 1. PDF Locator Format (`src/lib/pdfLocator.ts`)

All PDF locators start with `pdf:v1:` and remain plain URL-safe strings stored in the existing opaque `cfi` / `cfi_range` columns:

- **Page-only locator** (`books.current_cfi`, `bookmarks.cfi`): `pdf:v1:p<page>` where `<page>` is a 1-based integer (`>= 1`). Keeping page-level granularity preserves `BookmarksPanel`'s `bookmarks.some((b) => b.cfi === currentCfi)` check across sub-page scrolling.
- **Range / highlight locator** (`highlights.cfi_range`, `vocab_words.cfi`, `chat_messages.cfi`): `pdf:v1:p<start>[-<end>];r=<page>:<x1>,<y1>,<x2>,<y2>|...|;<page2>:...`
  - `<start>` and optional `<end>` are 1-based page numbers (omitting `-<end>` when single-page).
  - Each rect `[x1, y1, x2, y2]` is in PDF user-space points (`x1 < x2`, `y1 < y2`), computed via `viewport.convertToPdfPoint(...)`, rounded to 2 decimal places (`0.01 pt`), and ordered top-to-bottom (`y2` descending) then left-to-right (`x1` ascending).
  - Before encoding, raw `Range.getClientRects()` per page are filtered for non-zero area and coalesced along shared lines (vertical overlap >= 50% and small horizontal gap <= `0.45 * lineHeight`) so a sentence encodes as a few crisp line rects rather than dozens of per-glyph spans.
  - Helper `pdfRectToQuadPoints([x1, y1, x2, y2])` produces standard ISO 32000 `QuadPoints` `[x1, y2, x2, y2, x1, y1, x2, y1]` for future PDF export and Apple `PDFKit` (`CGRect`) interop.
- **Legacy compatibility:** `parsePdfLocator(raw)` also parses legacy `epubcfi(/6/<evenStep>...)` and `page:<idx>` into `{ kind: "legacy", page }` (`page = Math.floor(step / 2)` for fake CFI, `idx + 1` for `page:<idx>`). `extractPdfPageIndex` (`src/utils/highlightSort.ts`) and `resolvePdfPageFromCfi` (`src/utils/savedItemPages.ts`) support both `pdf:v1:` and legacy formats. `compareCfiPositions` orders PDF highlights by start page ascending, then for two `pdf:v1` range locators on the same page by first-rect `y2` descending then `x1` ascending.

### 2. Reader Adapter Boundary (`src/reader/types.ts`)

Extract a minimal imperative viewer interface consumed by `src/pages/Reader.tsx` so Reader chrome stays unified across formats:

- `ReaderViewerHandle`: `goTo(target: string | number)`, `prev()`, `next()`, `history` (`canGoBack`, `canGoForward`, `back()`, `forward()`), `addAnnotation({ value, color, textContent? })`, `deleteAnnotation({ value })`, `redrawAnnotations()`, `deselect()`, `setResizeDragging(dragging: boolean)`, `setZoom?(zoom: number | "fit")`, `relayout?()`, `getPageCount(): number`, `close()`.
- `Reader.tsx` keeps the existing `<foliate-view>` initialization path for non-PDF books (wrapped in or adapted to `ReaderViewerHandle`, preserving existing EPUB unit test mocks) and mounts `<PdfViewer>` (`src/reader/pdf/PdfViewer.tsx`) when `book.format === "pdf"`.
- Both paths emit the same callbacks into `Reader.tsx`: `onReady({ chapters, pageCount, resolveSavedItemPages })`, `onRelocate({ cfi, fraction, pageInfo, spreadRange, chapterIndex, timeLeftMinutes })`, `onSelectionContextMenu(...)`, `onShowAnnotation(...)`, `onHistoryChange(...)`, `onLinkJump()`, `onError(err)`.

### 3. Direct PDF.js Viewer Components (`src/reader/pdf/`)

- **`pdfjs.ts`:** Configures `pdfjs-dist` (`6.5.438`), sets `GlobalWorkerOptions.workerSrc` from the Vite `?url` worker import, and exposes shared `getDocument` options (`cMapUrl`, `cMapPacked: true`, `standardFontDataUrl`, `wasmUrl`, `isEvalSupported: false`, `enableScripting: false`).
- **`pdfTransport.ts`:** `openPdfDocument(fileUrl, signal)` sends an initial `Range: bytes=0-65535` request against `quill-file://`. On `206` with `Content-Range`, constructs a `PDFDataRangeTransport` that serves subsequent chunks via `Range` fetches (abortable on close). On `200`, falls back cleanly to `getDocument({ data: new Uint8Array(buf) })`.
- **`pdfRenderScheduler.ts`:** Manages the per-book render queue (max 2 concurrent renders, visible pages sorted by distance from viewport center before prefetched pages), `MAX_CANVAS_PIXELS = 8_388_608` and `MAX_CANVAS_DIM = 4096` clamping, `RenderTask.cancel()` + generation guards, and `PDFPageProxy` LRU cache (capacity 24) calling `page.cleanup()` on eviction.
- **`pdfTextMatch.ts`:** Pure helper for best-effort normalized text-content matching against a page's `TextLayer` spans, used solely to visually render legacy `epubcfi(...)` PDF highlights that have saved `text_content`.
- **`PdfPageView.tsx` (or imperative page controller mounted inside `PdfViewer`):** Owns a single mounted page's DOM:
  - Double-buffered `<canvas>` swap (keeps previous rendered canvas stretched to CSS dimensions while a new zoom render runs, then swaps atomically and zeroes the old canvas).
  - Official `pdfjsLib.TextLayer` with scoped CSS from `pdfjs-dist/web/pdf_viewer.css` (setting `--scale-factor` / `--total-scale-factor` and updating on zoom without re-streaming text content unless unmounted).
  - SVG highlight overlay layer rendering `pdf:v1` rects (plus resolved legacy highlights and temporary jump-flash highlights) via `viewport.convertToViewportRectangle`, hit-tested on click to open `HighlightToolbar`.
  - Official `pdfjsLib.AnnotationLayer` with a safe `linkService` routing internal destinations to `PdfViewer.goToDestination` (pushing history) and external links through Electron's external link opening.
- **`PdfViewer.tsx`:** Owns the scroll/paginated container, row layout (single vs two-page spread), lazy page-size probing, rAF-throttled scroll virtualization (`+/-1.0` mount, `+/-1.75` unmount), scroll-anchor preservation across zoom/spread/resize, `fitPercent` calculation, `resize-dragging` guard, outline-to-`TocChapter` mapping, navigation history stack, cross-page selection extraction (`contextmenu` and `mouseup`), and keyboard shortcuts (`ArrowLeft`/`ArrowRight`, `Cmd/Ctrl [ / ]`, `Cmd/Ctrl +/-/0`).

## Implementation Phases

1. **Dependencies, Vite asset plugin & packaging.** Pin `pdfjs-dist@6.5.438`, wire `?url` worker + `pdfjsStaticAssets` Vite plugin (`cmaps/`, `standard_fonts/`, `wasm/`), exclude `out/renderer/foliate-js/vendor/pdfjs/**` in `electron-builder.ts`, and verify `npm run electron:build` + unpacked pack validation.
2. **PDF locator & highlight/page utilities.** Add `src/lib/pdfLocator.ts` (encoding, parsing, line-rect coalescing, `QuadPoints` conversion, legacy parsing) and update `src/utils/highlightSort.ts` and `src/utils/savedItemPages.ts` with comprehensive unit tests.
3. **PDF transport, render scheduler & text-match fallback.** Implement `src/reader/pdf/{pdfjs,pdfTransport,pdfRenderScheduler,pdfTextMatch}.ts` with unit tests covering range transport + `200` fallback, `MAX_CANVAS_PIXELS` clamping, priority scheduling, `RenderTask.cancel()` generation guards, LRU `page.cleanup()` eviction, and legacy highlight text matching.
4. **Direct `PdfViewer` & `Reader.tsx` integration.** Implement `src/reader/types.ts` and `src/reader/pdf/{PdfPageView,PdfViewer}.tsx`, wire `book.format === "pdf"` in `src/pages/Reader.tsx` while keeping `<foliate-view>` untouched for EPUB/other formats, and update/add `Reader.test.tsx` + `PdfViewer.test.tsx` coverage.
5. **Baseline profiling, validation & live QA.** Measure baseline vs. candidate on `~/QuillTestCorpus/` (`05`, `06`, `07`), run full automated checks, and complete live macOS QA.

## Verification

Automated checks:

- `make typecheck` (`tsc --noEmit` and `tsc -p tsconfig.electron.json --noEmit`)
- `make lint`
- `npm test` (including new unit tests for `pdfLocator`, `pdfTransport`, `pdfRenderScheduler`, `pdfTextMatch`, `highlightSort`, `savedItemPages`, `PdfViewer`, and existing EPUB + PDF tests in `Reader.test.tsx`)
- `npm run electron:build`
- Unpacked pack check: `CSC_IDENTITY_AUTO_DISCOVERY=false QUILL_PACK_ALLOW_DEBUG=1 npx electron-builder --mac --dir --publish never && node scripts/validate-pack.mjs` (confirming `pdfjs-assets` and worker exist inside `app.asar`, no `app.asar.unpacked`, and no duplicate `foliate-js/vendor/pdfjs` shipped)
- Zero diff under `public/foliate-js/`, `crates/quill-core/migrations/`, and `crates/quill-core/src/sync/`.

Live QA checks run on macOS in the development app (`make dev`, `com.wycstudios.quill-dev`) against `~/QuillTestCorpus/` (`05-text-us-constitution.pdf`, `06-scanned-alice-1901.pdf`, `07-1000-pages-us-budget-2025-appendix.pdf`, and `01-plain-frankenstein.epub`):

| Check | What it verifies | Reason |
|---|---|---|
| RDR-04 | Open the 1,298-page PDF (`07`): renders rapidly, fit-width and numeric zoom (`50–300%`) work, scroll and paginated modes plus single/two-page spreads work, and page resumes after close/reopen. | Replaces the entire PDF viewer and scroll/paginated renderers. |
| RDR-05 | PDF text selection follows the pointer accurately before and after zoom and window/panel resize in both scroll and paginated modes, with no empty-space jump. | Replaces `foliate-js`'s iframe text layer and selection barrier with direct `pdfjs-dist` `TextLayer`. |
| RDR-06 (PDF + EPUB) | Create, recolor, persist across reopen, and delete highlights in a PDF (`05`) and an EPUB (`01`). Confirm PDF highlights align accurately at `fit`, `150%`, and `250%` zoom, and EPUB highlights still work unchanged. | Replaces PDF SVG overlayer and fake-CFI anchors with `pdf:v1` `QuadPoints`; verifies EPUB path is unaffected. |
| RDR-07 | Add, list, jump to, and delete PDF bookmarks, confirming `p. N` labels and `Saved` state on the bookmarked page. | PDF `current_cfi` and bookmark locators move to `pdf:v1:p<N>`. |
| RDR-09 | `Cmd +/-/0` zooms PDF content smoothly without white flash or stale-render overwrite; app zoom remains separate. | New double-buffered zoom transition and `RenderTask.cancel()` pipeline. |
| RDR-10 | Record time-to-first-page and renderer memory on `06` (scanned 290 pp) and `07` (1,298 pp) before/after scrolling 50+ pages, zooming to 250%, and closing the reader window. | Verifies lazy size probing, `MAX_CANVAS_PIXELS` cap, and scroll teardown/cleanup actually reclaim memory. |
| P-1 (Cross-page selection & highlight) | Select text spanning a page boundary in `05` in scroll mode: context menu opens, creating a highlight draws cleanly on both pages, persists across reopen, and clicking opens the highlight toolbar. | Direct `pdfjs-dist` removes per-page `<iframe>` isolation and encodes multi-page `pdf:v1` rects. |
| P-2 (Legacy PDF locator compatibility) | With a seeded legacy `epubcfi(/6/10)` bookmark/progress and a legacy `epubcfi(/6/10!/4/2/1:0)` highlight containing real `text_content` from page 5 of `05`, opening the PDF lands on page 5, shows `p. 5` in the island, renders the highlight via text-match fallback, and deletes cleanly. | Ensures existing local Quill PDF data does not break on upgrade. |
| P-3 (PDF themes, TOC & links) | Switch `Original`, `Sepia`, `Gray`, and `Dark` on a PDF; expand Contents island and jump to a chapter (verifying `Back to p. N` jump-back pill); click an internal PDF link if present. | Verifies overlay themes, outline mapping, and internal link navigation in `PdfViewer`. |
| RDR-01 | Open `01-plain-frankenstein.epub`, turn pages, close and reopen: EPUB reading and progress resume normally. | Regression guard confirming `foliate-js` remains untouched for EPUB. |
