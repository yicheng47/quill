import type { PDFPageProxy, PageViewport } from "pdfjs-dist";
import type { AnnotationLayer, TextLayer } from "pdfjs-dist";
import type { ReaderTheme } from "../../components/ReaderSettings";
import { resolveHighlightAppearance } from "../../lib/highlightPalette";
import {
  clientRectsToPdfRects,
  pdfRectToViewportRect,
  type PdfRect,
} from "../../lib/pdfLocator";
import { pdfjsLib } from "./pdfjs";
import {
  computeCanvasRenderMetrics,
  isRenderCancelledError,
  type PdfRenderScheduler,
  type RenderPriority,
} from "./pdfRenderScheduler";
import { findTextLayerMatchRange } from "./pdfTextMatch";
import {
  applyImageSafeDarkTransform,
  resolvePdfThemeAppearance,
  type PdfThemeAppearance,
} from "./pdfTheme";

export function buildPdfRowPlan(
  numPages: number,
  readingMode: "scrolling" | "paginated",
  pageColumns: 1 | 2,
): number[][] {
  if (numPages <= 0) return [];
  if (pageColumns === 1) {
    return Array.from({ length: numPages }, (_, i) => [i + 1]);
  }
  const rows: number[][] = [];
  if (readingMode === "paginated") {
    // Page 1 stands solo as cover in paginated spread mode, followed by even-odd pairs.
    rows.push([1]);
    for (let page = 2; page <= numPages; page += 2) {
      if (page + 1 <= numPages) {
        rows.push([page, page + 1]);
      } else {
        rows.push([page]);
      }
    }
    return rows;
  }
  for (let page = 1; page <= numPages; page += 2) {
    if (page + 1 <= numPages) {
      rows.push([page, page + 1]);
    } else {
      rows.push([page]);
    }
  }
  return rows;
}

export interface PdfHighlightOverlayItem {
  value: string;
  color: string;
  rects?: PdfRect[];
  legacyTextContent?: string | null;
  isFlash?: boolean;
}

export interface PdfLinkServiceAdapter {
  goToDestination(dest: unknown): Promise<void>;
  getDestinationHash(dest: unknown): string;
  getAnchorUrl(hash: string): string;
  addLinkAttributes(link: HTMLAnchorElement, url: string, newWindow?: boolean): void;
  executeNamedAction(action: string): void;
  executeSetOCGState(action: unknown): void;
  getAttachmentContent(id: string): Promise<Uint8Array | null>;
}

export interface PdfSelectionRegistry {
  registerTextLayer(textLayerDiv: HTMLDivElement, endOfContent: HTMLDivElement): void;
  unregisterTextLayer(textLayerDiv: HTMLDivElement): void;
}

export interface PdfPageHitResult {
  value: string;
  anchorRect: { left: number; top: number; width: number; height: number };
}

export interface PdfPageViewOptions {
  pageNumber: number;
  container: HTMLDivElement;
  scheduler: PdfRenderScheduler;
  linkService: PdfLinkServiceAdapter;
  selectionRegistry: PdfSelectionRegistry;
  getTheme: () => ReaderTheme;
  getAdaptPdfColors?: () => boolean;
  getAnnotationsForPage: (pageNumber: number) => PdfHighlightOverlayItem[];
  onNaturalSizeMeasured?: (pageNumber: number, width: number, height: number) => void;
}

interface HitBoxEntry {
  value: string;
  rects: Array<{ left: number; top: number; width: number; height: number }>;
}

const SVG_NS = "http://www.w3.org/2000/svg";

function zeroCanvas(canvas: HTMLCanvasElement | null): void {
  if (!canvas) return;
  canvas.width = 0;
  canvas.height = 0;
}

function isAbortLikeError(err: unknown): boolean {
  if (isRenderCancelledError(err)) return true;
  if (!err || typeof err !== "object") return false;
  return (err as { name?: unknown }).name === "AbortError";
}

/**
 * Imperative controller for a single mounted PDF page slot.
 * Owns double-buffered canvas rendering, official TextLayer & AnnotationLayer,
 * SVG highlight overlays (native pdf:v1 + legacy text-match fallback), and full teardown.
 */
export class PdfPageController {
  readonly pageNumber: number;
  readonly container: HTMLDivElement;

  private readonly scheduler: PdfRenderScheduler;
  private readonly linkService: PdfLinkServiceAdapter;
  private readonly selectionRegistry: PdfSelectionRegistry;
  private readonly getTheme: () => ReaderTheme;
  private readonly getAdaptPdfColors: () => boolean;
  private readonly getAnnotationsForPage: (pageNumber: number) => PdfHighlightOverlayItem[];
  private readonly onNaturalSizeMeasured?: (pageNumber: number, width: number, height: number) => void;

  private mounted = false;
  private mountGeneration = 0;
  private currentScale = 1;
  private page: PDFPageProxy | null = null;
  private viewport: PageViewport | null = null;

  private canvasWrapper: HTMLDivElement | null = null;
  private activeCanvas: HTMLCanvasElement | null = null;
  private stagingCanvas: HTMLCanvasElement | null = null;
  private renderedCanvasKey: string | null = null;
  private pendingCanvasKey: string | null = null;
  private displayedSurface: PdfThemeAppearance | null = null;

  private highlightSvg: SVGSVGElement | null = null;
  private hitBoxes: HitBoxEntry[] = [];
  private resolvedLegacyRects = new Map<string, PdfRect[]>();

  private textLayerDiv: HTMLDivElement | null = null;
  private textLayer: TextLayer | null = null;
  private textLayerDone = false;

  private annotationLayerDiv: HTMLDivElement | null = null;
  private annotationLayer: AnnotationLayer | null = null;
  private annotationLayerDone = false;

  constructor(options: PdfPageViewOptions) {
    this.pageNumber = options.pageNumber;
    this.container = options.container;
    this.scheduler = options.scheduler;
    this.linkService = options.linkService;
    this.selectionRegistry = options.selectionRegistry;
    this.getTheme = options.getTheme;
    this.getAdaptPdfColors = options.getAdaptPdfColors ?? (() => true);
    this.getAnnotationsForPage = options.getAnnotationsForPage;
    this.onNaturalSizeMeasured = options.onNaturalSizeMeasured;
  }

  private getThemeAppearance(): PdfThemeAppearance {
    return resolvePdfThemeAppearance(this.getTheme(), this.getAdaptPdfColors());
  }

  private getEffectiveDisplayedSurface(): PdfThemeAppearance {
    return this.displayedSurface ?? this.getThemeAppearance();
  }

  private applyDisplayedSurface(surface: PdfThemeAppearance): void {
    this.displayedSurface = surface;
    this.container.dataset.pdfPageTheme = surface.effectivePageTheme;
    this.container.dataset.pdfPageDark = String(surface.isDarkPage);
    this.container.style.setProperty("--pdf-page-bg", surface.pageBg);
    if (surface.canvasTint) {
      this.container.dataset.pdfTint = surface.effectivePageTheme;
      this.container.style.setProperty("--pdf-canvas-tint", surface.canvasTint);
    } else {
      delete this.container.dataset.pdfTint;
      this.container.style.removeProperty("--pdf-canvas-tint");
    }
  }

  private clearDisplayedSurface(): void {
    this.displayedSurface = null;
    delete this.container.dataset.pdfPageTheme;
    delete this.container.dataset.pdfPageDark;
    delete this.container.dataset.pdfTint;
    this.container.style.removeProperty("--pdf-page-bg");
    this.container.style.removeProperty("--pdf-canvas-tint");
  }

  get isMounted(): boolean {
    return this.mounted;
  }

  get textLayerElement(): HTMLDivElement | null {
    return this.textLayerDiv;
  }

  get currentViewport(): PageViewport | null {
    return this.viewport;
  }

  get currentPageProxy(): PDFPageProxy | null {
    return this.page;
  }

  mount(scale: number, priority: RenderPriority): void {
    if (this.mounted) {
      this.updateScale(scale, priority);
      return;
    }

    this.mounted = true;
    this.currentScale = scale;
    const gen = ++this.mountGeneration;
    this.container.dataset.mounted = "true";
    this.applyDisplayedSurface(this.getThemeAppearance());

    this.scheduler.pinPage(this.pageNumber);
    this.container.style.setProperty("--scale-factor", String(scale));

    const canvasWrapper = document.createElement("div");
    canvasWrapper.className = "canvasWrapper";

    const highlightSvg = document.createElementNS(SVG_NS, "svg");
    highlightSvg.setAttribute("class", "quill-pdf-highlights");

    const textLayerDiv = document.createElement("div");
    textLayerDiv.className = "textLayer";

    const annotationLayerDiv = document.createElement("div");
    annotationLayerDiv.className = "annotationLayer";

    this.container.replaceChildren(
      canvasWrapper,
      highlightSvg,
      textLayerDiv,
      annotationLayerDiv,
    );

    this.canvasWrapper = canvasWrapper;
    this.highlightSvg = highlightSvg;
    this.textLayerDiv = textLayerDiv;
    this.annotationLayerDiv = annotationLayerDiv;

    void this.loadAndRender(gen, scale, priority);
  }

  updateScale(scale: number, priority: RenderPriority): void {
    if (!this.mounted) return;
    this.currentScale = scale;
    this.container.style.setProperty("--scale-factor", String(scale));

    if (!this.page || !this.viewport) return;

    const viewport = this.page.getViewport({ scale });
    this.viewport = viewport;
    this.applyViewportVars(viewport);

    if (this.textLayer && this.textLayerDone) {
      this.textLayer.update({ viewport });
    }
    if (this.annotationLayer && this.annotationLayerDone) {
      this.annotationLayer.update({
        viewport: viewport.clone({ dontFlip: true }),
      } as Parameters<AnnotationLayer["update"]>[0]);
    }

    this.redrawHighlights();
    void this.renderCanvas(this.mountGeneration, viewport, priority);
  }

  updateTheme(priority: RenderPriority): void {
    if (!this.mounted) return;
    const desired = this.getThemeAppearance();
    if (!this.activeCanvas) {
      this.applyDisplayedSurface(desired);
      this.redrawHighlights();
      if (this.page && this.viewport) {
        void this.renderCanvas(this.mountGeneration, this.viewport, priority);
      }
      return;
    }

    // Keep tint, selection, and highlight palette tied to the currently displayed canvas
    // across dark/light transitions until the replacement bitmap swaps in.
    const displayedIsDark = this.displayedSurface?.isDarkPage ?? false;
    if (displayedIsDark === desired.isDarkPage) {
      this.applyDisplayedSurface(desired);
      this.redrawHighlights();
    }
    if (!this.page || !this.viewport) return;
    void this.renderCanvas(this.mountGeneration, this.viewport, priority);
  }

  redrawHighlights(): void {
    if (!this.mounted || !this.highlightSvg || !this.viewport) return;

    const svg = this.highlightSvg;
    svg.replaceChildren();
    this.hitBoxes = [];

    const viewport = this.viewport;
    const theme = this.getTheme();
    const { isDarkPage } = this.getEffectiveDisplayedSurface();
    const annotations = this.getAnnotationsForPage(this.pageNumber);

    for (const item of annotations) {
      let pdfRects = item.rects;
      if ((!pdfRects || pdfRects.length === 0) && item.legacyTextContent && this.textLayerDone) {
        pdfRects = this.resolveLegacyRects(item.value, item.legacyTextContent);
      }
      if (!pdfRects || pdfRects.length === 0) continue;

      const viewportRects = pdfRects
        .map((r) => pdfRectToViewportRect(viewport, r))
        .filter((r) => r.width > 0 && r.height > 0);
      if (viewportRects.length === 0) continue;

      const appearance = item.color.startsWith("#")
        ? {
            fill: item.color,
            opacity: "0.45",
            mixBlendMode: isDarkPage ? "screen" : "multiply",
          }
        : resolveHighlightAppearance(item.color, theme, true, isDarkPage);

      const g = document.createElementNS(SVG_NS, "g");
      g.setAttribute("fill", appearance.fill);
      g.setAttribute("opacity", appearance.opacity);
      g.style.mixBlendMode = appearance.mixBlendMode;
      g.dataset.annotationValue = item.value;

      const pad = 1;
      for (const rect of viewportRects) {
        const el = document.createElementNS(SVG_NS, "rect");
        el.setAttribute("x", String(Math.floor(rect.left)));
        el.setAttribute("y", String(rect.top - pad));
        el.setAttribute("width", String(Math.ceil(rect.width)));
        el.setAttribute("height", String(rect.height + pad * 2));
        el.setAttribute("rx", "1");
        g.append(el);
      }

      svg.append(g);
      if (!item.isFlash) {
        this.hitBoxes.push({ value: item.value, rects: viewportRects });
      }
    }
  }

  hitTestHighlight(localX: number, localY: number): PdfPageHitResult | null {
    // Search in reverse so the most recently added highlight wins on overlap.
    for (let i = this.hitBoxes.length - 1; i >= 0; i--) {
      const entry = this.hitBoxes[i];
      const hit = entry.rects.some(
        (r) =>
          localX >= r.left &&
          localX <= r.left + r.width &&
          localY >= r.top - 1 &&
          localY <= r.top + r.height + 1,
      );
      if (!hit) continue;

      let minX = Infinity;
      let minY = Infinity;
      let maxX = -Infinity;
      let maxY = -Infinity;
      for (const r of entry.rects) {
        minX = Math.min(minX, r.left);
        minY = Math.min(minY, r.top);
        maxX = Math.max(maxX, r.left + r.width);
        maxY = Math.max(maxY, r.top + r.height);
      }
      return {
        value: entry.value,
        anchorRect: {
          left: minX,
          top: minY,
          width: Math.max(0, maxX - minX),
          height: Math.max(0, maxY - minY),
        },
      };
    }
    return null;
  }

  unmount(): void {
    if (!this.mounted) return;
    this.mounted = false;
    this.mountGeneration += 1;

    this.scheduler.cancelPage(this.pageNumber);

    if (this.textLayerDiv) {
      this.selectionRegistry.unregisterTextLayer(this.textLayerDiv);
    }
    try {
      this.textLayer?.cancel();
    } catch {
      // Ignore cancellation errors on already-completed text layers.
    }
    this.textLayer = null;
    this.textLayerDone = false;

    try {
      this.annotationLayer?.destroy();
    } catch {
      // Ignore annotation layer destroy failures.
    }
    this.annotationLayer = null;
    this.annotationLayerDone = false;

    zeroCanvas(this.activeCanvas);
    zeroCanvas(this.stagingCanvas);
    this.activeCanvas = null;
    this.stagingCanvas = null;
    this.renderedCanvasKey = null;
    this.pendingCanvasKey = null;

    this.hitBoxes = [];
    this.resolvedLegacyRects.clear();
    this.page = null;
    this.viewport = null;

    this.canvasWrapper = null;
    this.highlightSvg = null;
    this.textLayerDiv = null;
    this.annotationLayerDiv = null;

    // Detach all page DOM layers while keeping the sized placeholder container.
    delete this.container.dataset.mounted;
    this.clearDisplayedSurface();
    this.container.replaceChildren();

    this.scheduler.releasePage(this.pageNumber);
  }

  private applyViewportVars(viewport: PageViewport): void {
    this.container.style.setProperty("--user-unit", String(viewport.userUnit || 1));
    this.container.style.setProperty("--scale-factor", String(viewport.scale));
  }

  private async loadAndRender(
    gen: number,
    initialScale: number,
    priority: RenderPriority,
  ): Promise<void> {
    let page: PDFPageProxy;
    try {
      page = await this.scheduler.getPage(this.pageNumber);
    } catch (err) {
      if (!isAbortLikeError(err) && this.mounted && this.mountGeneration === gen) {
        console.error(`Failed to load PDF page ${this.pageNumber}:`, err);
      }
      return;
    }

    if (!this.mounted || this.mountGeneration !== gen) return;

    this.page = page;
    const baseViewport = page.getViewport({ scale: 1 });
    this.onNaturalSizeMeasured?.(this.pageNumber, baseViewport.width, baseViewport.height);

    if (!this.mounted || this.mountGeneration !== gen) return;

    const scale = this.currentScale || initialScale;
    const viewport = page.getViewport({ scale });
    this.viewport = viewport;
    this.applyViewportVars(viewport);

    this.redrawHighlights();

    void this.renderCanvas(gen, viewport, priority);
    void this.renderTextLayer(gen, page, viewport);
    void this.renderAnnotationLayer(gen, page, viewport);
  }

  private async renderCanvas(
    gen: number,
    viewport: PageViewport,
    priority: RenderPriority,
  ): Promise<void> {
    if (!this.mounted || this.mountGeneration !== gen || !this.canvasWrapper) return;

    const dpr = typeof window !== "undefined" ? window.devicePixelRatio || 1 : 1;
    const metrics = computeCanvasRenderMetrics(viewport.width, viewport.height, dpr);
    const appearance = this.getThemeAppearance();
    const canvasThemeMode = appearance.isDarkPage ? "dark" : "light";
    const canvasKey = `${metrics.canvasWidth}x${metrics.canvasHeight}@${viewport.rotation}:${canvasThemeMode}`;

    // Skip redundant canvas renders when effective pixel dimensions and theme mode are already displayed or rendering.
    if (this.activeCanvas && this.renderedCanvasKey === canvasKey) {
      if (this.stagingCanvas) {
        this.scheduler.cancelPage(this.pageNumber);
        zeroCanvas(this.stagingCanvas);
        this.stagingCanvas = null;
        this.pendingCanvasKey = null;
      }
      return;
    }
    if (this.stagingCanvas && this.pendingCanvasKey === canvasKey) {
      return;
    }

    // Discard any previous in-flight staging canvas before starting the replacement.
    if (this.stagingCanvas) {
      zeroCanvas(this.stagingCanvas);
      this.stagingCanvas = null;
      this.pendingCanvasKey = null;
    }

    const staging = document.createElement("canvas");
    staging.width = metrics.canvasWidth;
    staging.height = metrics.canvasHeight;
    this.stagingCanvas = staging;
    this.pendingCanvasKey = canvasKey;

    try {
      const result = await this.scheduler.scheduleRender({
        pageNumber: this.pageNumber,
        canvas: staging,
        viewport,
        transform: metrics.transform,
        priority,
      });

      if (
        result.status !== "completed" ||
        !this.mounted ||
        this.mountGeneration !== gen ||
        this.stagingCanvas !== staging ||
        !this.canvasWrapper
      ) {
        zeroCanvas(staging);
        if (this.stagingCanvas === staging) {
          this.stagingCanvas = null;
          this.pendingCanvasKey = null;
        }
        return;
      }

      let committedSurface = this.getThemeAppearance();
      let committedKey = canvasKey;
      if (appearance.isDarkPage) {
        const imageCoords =
          result.imageCoordinates ??
          (this.page?.imageCoordinates as ArrayLike<number> | null | undefined) ??
          null;
        const transformed = applyImageSafeDarkTransform(staging, imageCoords);
        if (!transformed) {
          // Canvas stays an untouched white bitmap if pixel remapping fails; fall back to light surface & highlights.
          committedSurface = resolvePdfThemeAppearance(this.getTheme(), false);
          committedKey = `${metrics.canvasWidth}x${metrics.canvasHeight}@${viewport.rotation}:light`;
        }
      }

      // Atomic double-buffered swap: attach new canvas, commit displayed surface/highlights, then release previous bitmap.
      const previous = this.activeCanvas;
      this.canvasWrapper.append(staging);
      if (previous && previous !== staging) {
        previous.remove();
        zeroCanvas(previous);
      }
      this.activeCanvas = staging;
      this.stagingCanvas = null;
      this.pendingCanvasKey = null;
      this.renderedCanvasKey = committedKey;
      this.applyDisplayedSurface(committedSurface);
      this.redrawHighlights();
    } catch (err) {
      zeroCanvas(staging);
      if (this.stagingCanvas === staging) {
        this.stagingCanvas = null;
        this.pendingCanvasKey = null;
      }
      if (!isAbortLikeError(err) && this.mounted && this.mountGeneration === gen) {
        console.error(`Failed to render PDF page ${this.pageNumber}:`, err);
      }
    }
  }

  private async renderTextLayer(
    gen: number,
    page: PDFPageProxy,
    viewport: PageViewport,
  ): Promise<void> {
    if (!this.mounted || this.mountGeneration !== gen || !this.textLayerDiv) return;

    const container = this.textLayerDiv;
    container.replaceChildren();
    const textLayer = new pdfjsLib.TextLayer({
      textContentSource: page.streamTextContent({
        includeMarkedContent: true,
        disableNormalization: true,
      }),
      container,
      viewport,
    });
    this.textLayer = textLayer;

    try {
      await textLayer.render();
    } catch (err) {
      if (!isAbortLikeError(err) && this.mounted && this.mountGeneration === gen) {
        console.error(`Failed to render PDF text layer for page ${this.pageNumber}:`, err);
      }
      return;
    }

    if (!this.mounted || this.mountGeneration !== gen || this.textLayer !== textLayer) {
      return;
    }

    this.textLayerDone = true;
    const endOfContent = document.createElement("div");
    endOfContent.className = "endOfContent";
    container.append(endOfContent);
    this.selectionRegistry.registerTextLayer(container, endOfContent);

    // If scale changed while streaming text, sync TextLayer metadata now.
    if (this.viewport && this.viewport !== viewport) {
      textLayer.update({ viewport: this.viewport });
    }

    // Legacy highlights depend on the rendered TextLayer to resolve text_content.
    this.redrawHighlights();
  }

  private async renderAnnotationLayer(
    gen: number,
    page: PDFPageProxy,
    viewport: PageViewport,
  ): Promise<void> {
    if (!this.mounted || this.mountGeneration !== gen || !this.annotationLayerDiv) return;

    let annotations: unknown[];
    try {
      annotations = await page.getAnnotations({ intent: "display" });
    } catch (err) {
      if (!isAbortLikeError(err) && this.mounted && this.mountGeneration === gen) {
        console.error(`Failed to read annotations for page ${this.pageNumber}:`, err);
      }
      return;
    }

    if (!this.mounted || this.mountGeneration !== gen || !this.annotationLayerDiv) return;
    if (!annotations || annotations.length === 0) {
      this.annotationLayerDone = true;
      return;
    }

    const div = this.annotationLayerDiv;
    div.replaceChildren();
    const activeViewport = (this.viewport ?? viewport).clone({ dontFlip: true });

    const layer = new pdfjsLib.AnnotationLayer({
      div,
      accessibilityManager: null,
      annotationCanvasMap: null,
      annotationEditorUIManager: null,
      page,
      viewport: activeViewport,
      structTreeLayer: null,
      commentManager: null,
      linkService: this.linkService as unknown as ConstructorParameters<
        typeof pdfjsLib.AnnotationLayer
      >[0]["linkService"],
      annotationStorage: null,
    });
    this.annotationLayer = layer;

    try {
      await layer.render({
        viewport: activeViewport,
        div,
        annotations,
        page,
        linkService: this.linkService as unknown as Parameters<AnnotationLayer["render"]>[0]["linkService"],
        renderForms: false,
        enableAnnotationEditing: false,
        enableScripting: false,
      });
    } catch (err) {
      if (!isAbortLikeError(err) && this.mounted && this.mountGeneration === gen) {
        console.error(`Failed to render annotations for page ${this.pageNumber}:`, err);
      }
      return;
    }

    if (!this.mounted || this.mountGeneration !== gen || this.annotationLayer !== layer) {
      return;
    }

    this.annotationLayerDone = true;
    if (this.viewport && this.viewport.scale !== activeViewport.scale) {
      layer.update({
        viewport: this.viewport.clone({ dontFlip: true }),
      } as Parameters<AnnotationLayer["update"]>[0]);
    }
  }

  private resolveLegacyRects(key: string, textContent: string): PdfRect[] {
    const cached = this.resolvedLegacyRects.get(key);
    if (cached) return cached;
    if (!this.textLayerDiv || !this.viewport) return [];

    const pageRect = this.container.getBoundingClientRect();
    if (pageRect.width <= 0 || pageRect.height <= 0) return [];

    const range = findTextLayerMatchRange(this.textLayerDiv, textContent);
    if (!range) {
      this.resolvedLegacyRects.set(key, []);
      return [];
    }

    const clientRects =
      typeof range.getClientRects === "function" ? Array.from(range.getClientRects()) : [];
    const pdfRects = clientRectsToPdfRects(
      clientRects,
      {
        left: pageRect.left,
        top: pageRect.top,
        width: pageRect.width,
        height: pageRect.height,
      },
      this.viewport,
    );
    this.resolvedLegacyRects.set(key, pdfRects);
    return pdfRects;
  }
}
