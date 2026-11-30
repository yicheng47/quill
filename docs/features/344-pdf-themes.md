# 344 Phase 2 — Image-Safe Dark & Sepia PDF Themes

GitHub issue: https://github.com/yicheng47/quill/issues/344

Design: `quill/desktop/specs/344-pdf-themes.pen` in `YeelinksCo/yeelinks_design`, commit `92fa61a` (signed off 2026-11-30: **P1 + S1**). Frames: `HPV2n` (01 Before vs After), `BqCox` (02 PDF Aa Popover — `P1` chosen), `iQV97` (03 All 4 Themes Palette & Scanned PDFs), `cYCoi` (04 Settings → Reading — `S1` chosen).

## Motivation

Stage 1 / M1 (PR `#378`) moved PDF rendering onto direct `pdfjs-dist@6.5.438` (`src/reader/pdf/`), while keeping `Reader.tsx`'s legacy viewport-wide `z-10` blend overlay (`getPdfOverlays`). Because that overlay sits above the entire `<PdfViewer>`, three visual defects remain in themed PDF reading:

- **Embedded photographs and figures invert in Dark mode.** The viewport `mix-blend-mode: difference` layer turns color photos, illustrations, and diagrams into photo negatives.
- **Highlights and text selection warp in Dark mode.** `resolveHighlightAppearance` passes light pastel colors (`#FBE7A1` yellow) on PDFs, which the `difference` overlay inverts into dark navy blue; active text selection (`rgba(0, 90, 255, 0.25)`) inverts into muddy orange.
- **Pages melt into the gutter and cannot opt out per book.** In Sepia, Gray, and Dark modes, the full-viewport overlay flattens the page sheet into the surrounding background with no sheet separation, and color-critical PDFs (art books, magazines, slides) have no way to keep untouched white pages inside Dark or Sepia chrome.

Now that Quill owns the PDF page DOM and render pipeline directly in `src/reader/pdf/`, theming can move down to the canvas layer so highlights, selection, links, and scrollbars stay clean, embedded photos remain natural, monochrome scanned books stay readable at night, and readers get a simple toggle for color-critical PDFs.

## Decisions (Signed Off 2026-11-30)

- **P1 — Single per-book toggle in PDF `Aa` popover (`Adapt page colors`):** Shown inside the PDF `Aa` popover (`ReaderSettings.tsx`) right below the 4 theme swatches **only when `theme !== "original"`**. On by default (inheriting the global default from S1), with sublabel *"Keeps photos & figures natural"* when ON and *"Original white pages"* when OFF. Turning it OFF keeps the chosen Reader chrome (`Sepia`, `Gray`, or `Dark`) and gutter while leaving PDF pages untouched white. Hidden when `Original` is selected so `Original` adds zero chrome.
- **S1 — Global default in `Settings → Reading` (`Adapt PDF page colors`):** Add one standard 73px `SettingsRow` directly under **Page theme** inside `DEFAULT LAYOUT` (`ReadingSettings.tsx`), backed by SQLite `settings` key `pdf_adapt_page_colors` (default `"true"`). Newly opened PDFs inherit this default; toggling the switch in the PDF `Aa` popover persists a per-book override in `reader-settings-${bookId}` (`pdfAdaptPageColors?: boolean`), matching how `theme`, `readingMode`, and `pageColumns` already work.
- **Automatic image-safe rendering (no manual `Smart` vs `Invert` split):** Embedded color raster images stay natural in Dark mode (gently dimmed to avoid glare), while monochrome dark-on-light scans and line art safely remap to warm Ember dark paper and ink so scanned books (`06-scanned-alice-1901.pdf`) remain comfortable at night.

## Scope

In scope:

- **Remove viewport-wide PDF overlay (`getPdfOverlays`).** Delete `getPdfOverlays` and its `z-10` overlay divs from `src/pages/Reader.tsx`. Update `getReaderScrollbarVars` so PDF scrollbars use `getThemeStyles(theme).text` (matching EPUB) instead of hardcoded `#000000` that relied on the overlay for inversion.
- **Theme-matched PDF gutter and distinct page sheets.** Style the PDF stage/gutter background and `.quill-pdf-page` placeholder/border/shadow cleanly per theme across all 4 themes and the `adaptPdfColors = false` state (palette table below).
- **Canvas-scoped theming and image-safe Dark rendering (`src/reader/pdf/`).**
  - In `Original` or when `adaptPdfColors === false`: render untouched PDF pages on `#FFFFFF` paper.
  - In `Sepia` (`paper`) and `Gray` (`quiet`) with `adaptPdfColors === true`: apply a canvas-scoped multiply tint inside `.canvasWrapper` (`isolation: isolate`, below `.quill-pdf-highlights`, `.textLayer`, and `.annotationLayer`) so paper turns `#F4ECD8` / `#E4E4E8`, ink stays crisp, embedded photos gently harmonize without inverting, and switching `Original ↔ Sepia ↔ Gray` or toggling `Adapt page colors` in Sepia/Gray is instantaneous without re-rendering canvases.
  - In `Dark` with `adaptPdfColors === true`: pass `recordImages: true` to `page.render()` (first-class `pdfjs-dist@6.5.438` `CanvasImagesTracker`, cached on `PDFPageProxy.imageCoordinates`) and run a fast canvas-scoped warm-Ember dark transform on the staging canvas before atomic double-buffered swap:
    - Map page luminance onto the Ember palette (`#FFFFFF` → `#1A1816` warm charcoal page, `#000000` → `#DBD2C4` warm off-white ink) while preserving hue (luminance-inverting / hue-preserving dark remap).
    - Inspect each recorded image region from `page.imageCoordinates` on the pre-dark canvas via fast strided pixel sampling: classify low-saturation light-background images (monochrome scanned pages, B&W diagrams, scanned math/tables) to keep the dark remap, and composite color photographs / rich raster figures back in natural color clipped to their recorded parallelogram/rect at ~88% brightness so bright photo borders do not glare at night.
    - Include effective canvas theme mode in `PdfPageController`'s `canvasKey` so entering/leaving Dark mode re-renders visible pages cleanly through the existing double-buffered `PdfRenderScheduler` with zero extra retained canvases per page and zero white flash.
- **True dark highlights and selection above the canvas.**
  - Extend `resolveHighlightAppearance(colorName, theme, isPdf, isDarkPdfPage?)` in `src/lib/highlightPalette.ts`: when `isPdf && isDarkPdfPage`, use `DARK_HIGHLIGHT_COLOR_MAP` (`yellow: #E5B83B`, `green: #3BB86E`, `blue: #4A8FE7`, `pink: #E05A94`, `purple: #8477EE`) with `opacity: "0.42"` and `mixBlendMode: "screen"` so highlights tint the dark `#1A1816` paper cleanly while keeping bright `#DBD2C4` glyphs crisp and legible.
  - When `isPdf && !isDarkPdfPage` (including Dark chrome with `Adapt page colors` OFF), keep `LIGHT_HIGHLIGHT_COLOR_MAP` with `opacity: "0.7"` and `mixBlendMode: "multiply"`.
  - Style `.quill-pdf-viewer[data-pdf-page-dark="true"] .textLayer ::selection` in `src/reader/pdf/pdfViewer.css` with Ember accent tint (`rgba(161, 147, 245, 0.28)`), and keep light/sepia/gray selection tints clean and un-inverted.
  - Trigger `redrawAnnotations()` whenever `theme` or `adaptPdfColors` changes.
- **UI controls & i18n (`P1 + S1`).**
  - Add `pdfAdaptPageColors: boolean` (default `true`) to `ReaderSettingsState` (`src/components/ReaderSettings.tsx`), loaded in `Reader.tsx` from `bookSettings.pdfAdaptPageColors ?? (g.pdf_adapt_page_colors !== "false")` and persisted per book in `reader-settings-${bookId}` only when overridden (or alongside book settings while preserving global inheritance for books without an explicit per-book override).
  - Render the `Adapt page colors` switch row in the PDF `Aa` popover directly beneath the theme swatches when `isPdf && settings.theme !== "original"`, matching frame `BqCox` (`P1 · CHOSEN`).
  - Render the `Adapt PDF page colors` row in `src/components/settings/ReadingSettings.tsx` directly beneath `Page theme`, matching frame `cYCoi` (`S1 · CHOSEN`), persisting `pdf_adapt_page_colors` via `save("pdf_adapt_page_colors", String(v))`.
  - Add synced English and Chinese strings in `src/i18n/en.json` and `src/i18n/zh.json`.

Out of scope:

- Manual 3-way `Original / Smart / Invert` selector (`P2`, not chosen).
- In-book PDF/EPUB search UI (`#344` Phase 3).
- Embedded PDF `/Subtype /Highlight` annotation reading or export (`#364` Stage 2).
- Changes to `public/foliate-js/`, EPUB rendering, Rust backend commands, or SQLite migrations (`001`–`014`).

## Theme Palette & Surface Tokens

| State | Gutter (`PdfViewer` stage) | Page sheet (`#canvas` / placeholder) | Primary ink (remapped) | Page border & shadow | Highlights & selection |
|---|---|---|---|---|---|
| `Original` | `#EFEBF7` | `#FFFFFF` | Original PDF | `0 2px 8px rgba(0,0,0,0.15)` | Light palette (`multiply`, `0.7`), selection `rgba(0,90,255,0.25)` |
| `Sepia` (adapted) | `#EAE0CC` | `#F4ECD8` | Original over warm paper | `1px solid rgba(43,33,22,0.09)`, soft shadow | Light palette (`multiply`, `0.7`), selection `rgba(111,99,210,0.22)` |
| `Gray` (adapted) | `#D2D2D8` | `#E4E4E8` | Original over cool gray | `1px solid rgba(21,21,26,0.09)`, soft shadow | Light palette (`multiply`, `0.7`), selection `rgba(0,90,255,0.22)` |
| `Dark` (adapted) | `#0F0E0D` | `#1A1816` | `#DBD2C4` | `1px solid rgba(255,243,227,0.08)`, `0 6px 20px rgba(0,0,0,0.35)` | `DARK_HIGHLIGHT_COLOR_MAP` (`screen`, `0.42`), selection `rgba(161,147,245,0.28)` |
| `Dark` / `Sepia` / `Gray` (Adapt OFF) | Same theme gutter (`#0F0E0D` / `#EAE0CC` / `#D2D2D8`) | `#FFFFFF` (untouched) | Original PDF | Subtle theme border (`rgba(255,243,227,0.14)` in Dark) + shadow | Light palette (`multiply`, `0.7`), selection `rgba(0,90,255,0.25)` |

## Architecture & Data Contracts

### 1. Image-Safe Dark Canvas Post-Processor (`src/reader/pdf/pdfTheme.ts`)

Extract pure, unit-testable PDF canvas theming helpers into `src/reader/pdf/pdfTheme.ts`:

- `resolvePdfThemeAppearance(theme: ReaderTheme, adaptPageColors: boolean)` returning `{ effectivePageTheme: "original" | "paper" | "quiet" | "dark"; isDarkPage: boolean; gutterBg: string; pageBg: string; canvasTint: string | null }`.
- `extractImageQuads(imageCoordinates: Float32Array | null | undefined, canvasWidth: number, canvasHeight: number)`: decodes `pdfjs-dist`'s 6-float-per-image normalized tuples `[x0, y0, x1, y1, x2, y2]` (`topLeft`, `bottomLeft`, `topRight`) into canvas-pixel quads/bounding boxes, filtering degenerate tiny regions (e.g., `< 24×24` logical px or `< 0.5%` page area unless clearly chromatic) so icon glyphs or cached tiny masks are not mistaken for figures.
- `classifyImageRegion(imageData: ImageData, quad)`: samples pixels inside the quad on a bounded grid (max ~256 samples) to distinguish monochrome dark-on-light scans / line drawings (low mean chroma + high light-pixel ratio → `"monochrome-scan"`, keep dark remap) from color photographs / colored figures / dark-background imagery (→ `"preserve-color"`, restore natural color at `0.88` brightness).
- `applyImageSafeDarkTransform(canvas: HTMLCanvasElement, imageCoordinates: Float32Array | null | undefined)`:
  - Captures/snapshots original pixels for any `"preserve-color"` regions (or keeps an offscreen snapshot only when at least one `"preserve-color"` region exists, immediately zeroing it before returning).
  - Applies the hue-preserving luminance-inverting Ember remap to the canvas (`#FFFFFF` → `#1A1816`, `#000000` → `#DBD2C4`), keeping mid-tone hues recognizable instead of naively flipping RGB channels.
  - Composites each `"preserve-color"` region back onto the canvas clipped to its quad path with gentle night-reading softening (`brightness(0.88)`), then zeroes any temporary canvas before returning.
  - Falls back gracefully if `getImageData` is unavailable (e.g., jsdom unit tests) or `imageCoordinates` is empty/null.

### 2. Scheduler & Page Controller Integration (`src/reader/pdf/`)

- `PdfRenderScheduler`: pass `recordImages: true` on `page.render(...)` when rendering for a page that does not yet have cached `imageCoordinates`. Return `imageCoordinates` alongside `{ status: "completed", generation }` (or let `PdfPageController` read `page.imageCoordinates`).
- `PdfPageController`:
  - Accept `getAdaptPdfColors: () => boolean` (or `getPdfThemeAppearance: () => PdfThemeAppearance`).
  - Include `effectivePageTheme === "dark" ? "dark" : "light"` in `canvasKey` so toggling Dark mode or `Adapt page colors` in Dark triggers a clean double-buffered swap, while `Original` / `Sepia` / `Gray` share the `"light"` canvas bitmap and apply `.canvasWrapper` multiply tint via CSS (`data-pdf-tint="paper" | "quiet"`).
  - Run `applyImageSafeDarkTransform(staging, page.imageCoordinates)` right after `scheduleRender` completes and before the atomic swap into `activeCanvas`.
  - Pass `isDarkPage` into `resolveHighlightAppearance(item.color, theme, true, isDarkPage)` inside `redrawHighlights()`.
- `PdfViewer`:
  - Accept `adaptPdfColors: boolean` prop alongside `theme: ReaderTheme`.
  - Set `data-pdf-theme` and `data-pdf-page-dark` attributes on `.quill-pdf-viewer`, update gutter/page CSS variables, call `redrawHighlights()` on all mounted pages when `theme` or `adaptPdfColors` changes, and trigger `updateTheme()` on mounted pages when crossing the dark/light canvas boundary.

### 3. Settings & Per-Book Override (`Reader.tsx`, `ReaderSettings.tsx`, `ReadingSettings.tsx`)

- Global SQLite `settings` key: `pdf_adapt_page_colors` (`"true"` | `"false"`, default `"true"`).
- `ReaderSettingsState`: add `pdfAdaptPageColors: boolean`. Track `hasPdfAdaptOverride` in `Reader.tsx` (same pattern as `hasFontSizeOverride` in `getStoredReaderSettings`) so books without an explicit per-book toggle automatically inherit changes to `Settings → Reading`, while toggling the switch inside a book's `Aa` popover records a per-book override in `reader-settings-${bookId}`.
- `ReaderSettings.tsx`:
  - When `isPdf && settings.theme !== "original"`, render the inset `Adapt page colors` row directly below the theme swatches using the existing `Switch` primitive (`src/components/ui/Switch.tsx`), matching `BqCox` (`P1 · CHOSEN`).
  - Omit the row entirely for EPUB books and when `settings.theme === "original"`.
- `ReadingSettings.tsx`:
  - Add the `Adapt PDF page colors` `SettingsRow` directly beneath `Page theme` in `DEFAULT LAYOUT`, matching `cYCoi` (`S1 · CHOSEN`).

### 4. i18n Keys (`src/i18n/en.json` & `src/i18n/zh.json`)

- `readerSettings.adaptPdfColors`: `"Adapt page colors"` / `"适配页面颜色"`
- `readerSettings.adaptPdfColorsHintOn`: `"Keeps photos & figures natural"` / `"保持图片与插图原色"`
- `readerSettings.adaptPdfColorsHintOff`: `"Original white pages"` / `"保持原始白色页面"`
- `settings.reading.adaptPdfColors`: `"Adapt PDF page colors"` / `"适配 PDF 页面颜色"`
- `settings.reading.adaptPdfColorsHint`: `"Apply Sepia, Gray, and Dark to PDF pages while keeping images natural"` / `"在护眼、浅灰和深色模式下自动适配 PDF 页面，同时保留图片原色"`

## Implementation Phases

1. **Pure theme & image-safe dark pixel helpers (`src/reader/pdf/pdfTheme.ts`).** Implement `resolvePdfThemeAppearance`, `extractImageQuads`, `classifyImageRegion`, and `applyImageSafeDarkTransform`, plus thorough unit tests covering monochrome-scan vs color-photo classification, quad decoding/clipping, Ember luminance mapping (`#FFFFFF` → `#1A1816`, `#000000` → `#DBD2C4`), and fallback behavior.
2. **Canvas-scoped theming in `PdfRenderScheduler`, `PdfPageView`, `PdfViewer`, `pdfViewer.css`, and `highlightPalette.ts`.** Wire `recordImages: true`, double-buffered dark canvas post-processing, CSS `.canvasWrapper` multiply tint for Sepia/Gray, `DARK_HIGHLIGHT_COLOR_MAP` with `screen` blend on dark PDF pages, Ember selection tint, and gutter/page contrast styles.
3. **Remove `getPdfOverlays` & wire `P1 + S1` controls (`Reader.tsx`, `ReaderSettings.tsx`, `ReadingSettings.tsx`, i18n).** Remove viewport-wide overlay divs, fix `getReaderScrollbarVars`, add `pdfAdaptPageColors` state + per-book override inheritance, render `P1` toggle in PDF `Aa` popover and `S1` row in `Settings → Reading`, and sync `en.json` / `zh.json`.
4. **Tests & macOS live QA.** Update/add unit tests in `pdfTheme.test.ts`, `PdfViewer.test.tsx`, `Reader.test.tsx`, `ReaderSettings.test.tsx`, `highlightPalette.test.ts`, and `ReadingSettings` tests; run automated checks and live macOS QA.

## Verification

Automated checks:

- `make typecheck` (`tsc --noEmit` and `tsc -p tsconfig.electron.json --noEmit`)
- `make lint`
- `npm test` (including new `pdfTheme.test.ts` and updated `PdfViewer`, `Reader`, `ReaderSettings`, `highlightPalette`, and `ReadingSettings` tests)
- `npm run electron:build`
- Zero diff under `public/foliate-js/` and `crates/`.

Live QA checks on macOS in the development app (`make dev`, `com.wycstudios.quill-dev`) against `~/QuillTestCorpus/` (`05-text-us-constitution.pdf`, `06-scanned-alice-1901.pdf`, `01-plain-frankenstein.epub`) plus a small test PDF containing an embedded color photograph/figure (e.g., generated in `/tmp` via Python/ReportLab or macOS Quartz during QA and cleaned up afterward):

| Check | What it verifies | Reason |
|---|---|---|
| PT-1 (Dark highlights & selection) | Open `05-text-us-constitution.pdf` in `Dark` theme with `Adapt page colors` ON: create Yellow and Blue highlights and drag-select text. Verify Yellow renders warm amber (not navy blue), Blue renders blue, selection renders soft Ember violet, and page sheet (`#1A1816`) separates subtly from the `#0F0E0D` gutter. | Removes viewport-wide `getPdfOverlays` and switches dark PDF highlights to `DARK_HIGHLIGHT_COLOR_MAP` (`screen`). |
| PT-2 (Embedded color photo preservation) | Open a PDF with text + embedded color photo in `Dark` theme (`Adapt page colors` ON): confirm text and paper remap to warm Ember dark while the embedded photo stays natural color (not inverted negative) and softly dimmed. | Verifies `recordImages: true`, `classifyImageRegion`, and color-photo restoration on real Chromium canvas. |
| PT-3 (Monochrome scanned book) | Open `06-scanned-alice-1901.pdf` in `Dark`, `Sepia`, and `Gray` themes: confirm monochrome scanned pages comfortably remap to dark paper + light ink in `Dark` (not blinding white squares) and tint cleanly in `Sepia`/`Gray`. | Verifies monochrome-scan heuristic on a real 290-page OCR scanned PDF. |
| PT-4 (`P1` per-book toggle in PDF `Aa`) | In a PDF, open `Aa`: confirm `Adapt page colors` is hidden on `Original`, visible on `Sepia`/`Gray`/`Dark`. Toggle OFF in `Dark`: confirm Ember chrome and `#0F0E0D` gutter stay dark while the PDF page becomes untouched white with light-palette highlights, persists across close/reopen, and does not alter another PDF's setting. | Verifies `P1` UI, visibility rule, and per-book override persistence. |
| PT-5 (`S1` global default in `Settings → Reading`) | Toggle `Adapt PDF page colors` OFF in `Settings → Reading`, verify a newly opened PDF (with no per-book override) opens with untouched white pages in `Dark`, then restore the setting ON and confirm inheritance updates. Verify Chinese (`中文`) labels fit cleanly without clipping. | Verifies `S1` Settings row, SQLite persistence (`pdf_adapt_page_colors`), inheritance, and i18n. |
| RDR-05 | Verify PDF text selection remains accurate in Dark and Sepia modes after zoom (`fit`, `150%`) and side-panel resize. | Confirms canvas-scoped theming and `data-pdf-page-dark` styles do not disturb `TextLayer` alignment. |
| RDR-06 (PDF + EPUB) | Verify highlights create, recolor, persist, and delete cleanly on `05` (Dark & Sepia) and `01-plain-frankenstein.epub` (Dark & Original). | Confirms `highlightPalette.ts` changes preserve EPUB highlight behavior and PDF persistence. |
| RDR-02 (EPUB guard) | Open `01-plain-frankenstein.epub`, open `Aa` in `Dark` and `Sepia`: confirm `Adapt page colors` never appears on EPUBs and EPUB themes/scrollbars remain unaffected. | Regression guard confirming PDF theme controls and scrollbar updates do not leak into EPUB. |
