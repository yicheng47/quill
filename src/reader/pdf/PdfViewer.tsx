import {
  forwardRef,
  useEffect,
  useImperativeHandle,
  useRef,
} from "react";
import type { PDFDocumentProxy, PDFPageProxy, PageViewport } from "pdfjs-dist";
import type { ReaderTheme } from "../../components/ReaderSettings";
import {
  clientRectsToPdfRects,
  formatPdfPageLocator,
  formatPdfRangeLocator,
  getPdfLocatorPage,
  parsePdfLocator,
  pdfRectToViewportRect,
  type ClientBox,
  type PdfPageRects,
  type PdfRect,
} from "../../lib/pdfLocator";
import { openUrl } from "../../platform";
import {
  extractRangeSelectionContext,
  extractSelectionSentenceWithOffset,
} from "../../utils/aiStream";
import { createPdfSavedItemPageResolver } from "../../utils/savedItemPages";
import type {
  ReaderAnnotationInput,
  ReaderHistoryHandle,
  ReaderViewerHandle,
  TocChapter,
  ViewerHistoryChangePayload,
  ViewerReadyPayload,
  ViewerRelocatePayload,
  ViewerSelectionContextMenuPayload,
  ViewerShowAnnotationPayload,
} from "../types";
import {
  buildPdfRowPlan,
  PdfPageController,
  type PdfHighlightOverlayItem,
  type PdfLinkServiceAdapter,
  type PdfSelectionRegistry,
} from "./PdfPageView";
import { PdfRenderScheduler, type RenderPriority } from "./pdfRenderScheduler";
import { resolvePdfThemeAppearance } from "./pdfTheme";
import { openPdfDocument, type OpenedPdfDocument } from "./pdfTransport";
import "./pdfViewer.css";

const ROW_GAP = 12;
const CONTAINER_PADDING = 12;
const MOUNT_BUFFER_VIEWPORTS = 1.0;
const UNMOUNT_BUFFER_VIEWPORTS = 1.75;
const DEFAULT_PAGE_WIDTH = 612;
const DEFAULT_PAGE_HEIGHT = 792;
const PDF_DEST_PREFIX = "pdf:dest:";

interface PageSizeEntry {
  width: number;
  height: number;
  known: boolean;
}

interface RowModel {
  index: number;
  pages: number[];
  element: HTMLDivElement;
  slots: Array<{ pageNumber: number; element: HTMLDivElement }>;
  top: number;
  height: number;
}

interface PdfOutlineItem {
  title?: string;
  dest?: string | unknown[] | null;
  items?: PdfOutlineItem[];
}

interface StoredAnnotation {
  value: string;
  color: string;
  textContent?: string | null;
  rectsByPage: Map<number, PdfRect[]>;
  legacyPage: number | null;
}

interface ResolvedOutlineEntry {
  chapterIndex: number;
  page: number;
}

export interface PdfViewerProps {
  fileUrl: string;
  initialCfi?: string | null;
  initialProgress?: number;
  readingMode: "scrolling" | "paginated";
  pageColumns: 1 | 2;
  zoom: number | "fit";
  theme: ReaderTheme;
  adaptPdfColors?: boolean;
  onReady: (payload: ViewerReadyPayload) => void;
  onRelocate: (payload: ViewerRelocatePayload) => void;
  onFitPercentChange: (fitPercent: number) => void;
  onSelectionContextMenu: (payload: ViewerSelectionContextMenuPayload) => void;
  onShowAnnotation: (payload: ViewerShowAnnotationPayload) => void;
  onHistoryChange: (payload: ViewerHistoryChangePayload) => void;
  onLinkJump: () => void;
  onSurfaceClick?: () => void;
  onError: (err: unknown) => void;
  openPdfDocumentImpl?: typeof openPdfDocument;
}

function encodeOutlineDest(dest: unknown): string | undefined {
  if (dest == null) return undefined;
  try {
    return `${PDF_DEST_PREFIX}${JSON.stringify(dest)}`;
  } catch {
    return undefined;
  }
}

function firstOutlineHref(item: PdfOutlineItem): string | undefined {
  const direct = encodeOutlineDest(item.dest);
  if (direct) return direct;
  if (Array.isArray(item.items)) {
    for (const child of item.items) {
      const childHref = firstOutlineHref(child);
      if (childHref) return childHref;
    }
  }
  return undefined;
}

function flattenPdfOutline(
  items: PdfOutlineItem[],
  depth = 0,
  parentTitle?: string,
): TocChapter[] {
  const result: TocChapter[] = [];
  for (const item of items) {
    const title = item.title?.trim() || "";
    const breadcrumb =
      parentTitle && title ? `${parentTitle} · ${title}` : title || parentTitle;
    const href = encodeOutlineDest(item.dest);
    const targetHref = firstOutlineHref(item);
    result.push({ title, breadcrumb, href, targetHref, depth });
    if (Array.isArray(item.items) && item.items.length > 0) {
      result.push(...flattenPdfOutline(item.items, depth + 1, breadcrumb));
    }
  }
  return result;
}

type PdfJumpAnchor =
  | { kind: "dest"; x: number | null; y: number | null }
  | { kind: "rect"; rect: PdfRect };

function finiteOrNull(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function parseDestAnchor(destArray: unknown[]): PdfJumpAnchor | null {
  const rawType = destArray[1];
  const typeName =
    typeof rawType === "object" && rawType !== null && "name" in rawType
      ? String((rawType as { name?: unknown }).name ?? "")
      : typeof rawType === "string"
        ? rawType
        : "";
  if (typeName === "XYZ") {
    const x = finiteOrNull(destArray[2]);
    const y = finiteOrNull(destArray[3]);
    return x !== null || y !== null ? { kind: "dest", x, y } : null;
  }
  if (typeName === "FitH" || typeName === "FitBH") {
    const y = finiteOrNull(destArray[2]);
    return y !== null ? { kind: "dest", x: null, y } : null;
  }
  if (typeName === "FitR") {
    const x1 = finiteOrNull(destArray[2]);
    const y1 = finiteOrNull(destArray[3]);
    const x2 = finiteOrNull(destArray[4]);
    const y2 = finiteOrNull(destArray[5]);
    if (x1 !== null && y1 !== null && x2 !== null && y2 !== null) {
      return { kind: "rect", rect: [x1, y1, x2, y2] };
    }
    return null;
  }
  return null;
}

function projectAnchorOffsetY(vp: PageViewport, anchor: PdfJumpAnchor): number {
  if (anchor.kind === "rect") {
    const vRect = pdfRectToViewportRect(vp, anchor.rect);
    return Math.max(0, Math.min(vp.height, vRect.top));
  }
  const vb = vp.viewBox;
  const pdfX = anchor.x ?? (Array.isArray(vb) && Number.isFinite(vb[0]) ? vb[0] : 0);
  const pdfY =
    anchor.y ??
    (Array.isArray(vb) && Number.isFinite(vb[3]) ? vb[3] : vp.height / (vp.scale || 1));
  const [, vy] = vp.convertToViewportPoint(pdfX, pdfY);
  return Number.isFinite(vy) ? Math.max(0, Math.min(vp.height, vy)) : 0;
}

function isSelectableTextNode(textNode: Text, textLayerEl: HTMLElement): boolean {
  if (!textNode.nodeValue || textNode.nodeValue.length === 0) return false;
  let cur: Element | null = textNode.parentElement;
  while (cur && cur !== textLayerEl) {
    if (cur.classList.contains("endOfContent") || cur.getAttribute("role") === "img") {
      return false;
    }
    cur = cur.parentElement;
  }
  return true;
}

function collectTextLayerSelection(
  textLayerEl: HTMLElement,
  selectionRange: Range,
): { hasText: boolean; clientRects: ClientBox[] } {
  const doc = textLayerEl.ownerDocument;
  const walker = doc.createTreeWalker(textLayerEl, NodeFilter.SHOW_TEXT);
  const clientRects: ClientBox[] = [];
  let hasText = false;

  let current = walker.nextNode();
  while (current) {
    const textNode = current as Text;
    if (isSelectableTextNode(textNode, textLayerEl)) {
      const nodeRange = doc.createRange();
      nodeRange.selectNodeContents(textNode);
      try {
        // START_TO_END compares selectionRange.end vs nodeRange.start.
        // END_TO_START compares selectionRange.start vs nodeRange.end.
        const endsBeforeNode =
          selectionRange.compareBoundaryPoints(Range.START_TO_END, nodeRange) <= 0;
        const startsAfterNode =
          selectionRange.compareBoundaryPoints(Range.END_TO_START, nodeRange) >= 0;
        if (!endsBeforeNode && !startsAfterNode) {
          if (selectionRange.compareBoundaryPoints(Range.START_TO_START, nodeRange) > 0) {
            nodeRange.setStart(selectionRange.startContainer, selectionRange.startOffset);
          }
          if (selectionRange.compareBoundaryPoints(Range.END_TO_END, nodeRange) < 0) {
            nodeRange.setEnd(selectionRange.endContainer, selectionRange.endOffset);
          }
          if (!nodeRange.collapsed) {
            hasText = true;
            if (typeof nodeRange.getClientRects === "function") {
              for (const rect of Array.from(nodeRange.getClientRects())) {
                if (rect.right - rect.left > 0 && rect.bottom - rect.top > 0) {
                  clientRects.push({
                    left: rect.left,
                    top: rect.top,
                    right: rect.right,
                    bottom: rect.bottom,
                  });
                }
              }
            }
          }
        }
      } catch {
        // Ignore detached or cross-document text nodes.
      }
    }
    current = walker.nextNode();
  }

  return { hasText, clientRects };
}

function computeInitialStartPage(
  numPages: number,
  initialCfi?: string | null,
  initialProgress?: number,
): number {
  if (initialCfi) {
    const parsed = parsePdfLocator(initialCfi);
    if (parsed) {
      const page = getPdfLocatorPage(parsed);
      return Math.min(numPages, Math.max(1, page));
    }
  }
  if (typeof initialProgress === "number" && Number.isFinite(initialProgress) && initialProgress > 0) {
    return Math.min(numPages, Math.max(1, Math.ceil((initialProgress / 100) * numPages)));
  }
  return 1;
}

function extractCleanTextLayerText(textLayerEl: HTMLElement): string {
  const parts: string[] = [];
  const doc = textLayerEl.ownerDocument;
  const walker = doc.createTreeWalker(textLayerEl, NodeFilter.SHOW_TEXT);
  let node = walker.nextNode();
  while (node) {
    const parent = (node as Text).parentElement;
    if (parent && !parent.closest(".endOfContent") && parent.getAttribute("role") !== "img") {
      parts.push(node.nodeValue ?? "");
    }
    node = walker.nextNode();
  }
  return parts.join(" ");
}

function isModernSelectionEngine(): boolean {
  if (typeof navigator === "undefined") return false;
  const ua = navigator.userAgent || "";
  if (/\bFirefox\//i.test(ua)) return true;
  const chromeMatch = /\bChrome\/(\d+)\b/.exec(ua);
  if (chromeMatch && Number.parseInt(chromeMatch[1], 10) >= 148) {
    return true;
  }
  return false;
}

function createSelectionController(): {
  registry: PdfSelectionRegistry;
  dispose: () => void;
} {
  const textLayers = new Map<HTMLDivElement, HTMLDivElement>();
  const layerListeners = new Map<HTMLDivElement, (ev: MouseEvent) => void>();
  let globalAC: AbortController | null = null;
  let prevRange: Range | null = null;
  let isPointerDown = false;

  const resetLayer = (endDiv: HTMLDivElement, textLayerDiv: HTMLDivElement) => {
    if (endDiv.parentElement !== textLayerDiv || textLayerDiv.lastElementChild !== endDiv) {
      textLayerDiv.append(endDiv);
    }
    endDiv.style.width = "";
    endDiv.style.height = "";
    endDiv.style.userSelect = "";
    textLayerDiv.classList.remove("selecting");
  };

  const resetAll = () => {
    for (const [layer, endDiv] of textLayers) {
      resetLayer(endDiv, layer);
    }
    prevRange = null;
  };

  const ensureGlobalListeners = () => {
    if (globalAC || typeof document === "undefined") return;
    globalAC = new AbortController();
    const { signal } = globalAC;

    document.addEventListener(
      "pointerdown",
      (ev: PointerEvent) => {
        if (ev.button !== 0) return;
        isPointerDown = true;
      },
      { signal },
    );
    document.addEventListener(
      "pointerup",
      () => {
        isPointerDown = false;
        resetAll();
      },
      { signal },
    );
    window.addEventListener(
      "blur",
      () => {
        isPointerDown = false;
        resetAll();
      },
      { signal },
    );
    document.addEventListener(
      "keyup",
      () => {
        if (!isPointerDown) resetAll();
      },
      { signal },
    );

    const modern = isModernSelectionEngine();

    document.addEventListener(
      "selectionchange",
      () => {
        const selection = document.getSelection();
        if (!selection || selection.rangeCount === 0 || selection.isCollapsed) {
          resetAll();
          return;
        }

        const activeLayers = new Set<HTMLDivElement>();
        for (let i = 0; i < selection.rangeCount; i++) {
          const range = selection.getRangeAt(i);
          if (range.collapsed && !isPointerDown) continue;
          for (const layerDiv of textLayers.keys()) {
            if (!activeLayers.has(layerDiv) && range.intersectsNode(layerDiv)) {
              activeLayers.add(layerDiv);
            }
          }
        }

        if (activeLayers.size === 0) {
          resetAll();
          return;
        }

        for (const [layerDiv, endDiv] of textLayers) {
          if (activeLayers.has(layerDiv)) {
            layerDiv.classList.add("selecting");
          } else {
            resetLayer(endDiv, layerDiv);
          }
        }

        if (modern) return;

        try {
          const range = selection.getRangeAt(0);
          const modifyStart =
            prevRange !== null &&
            (range.compareBoundaryPoints(Range.END_TO_END, prevRange) === 0 ||
              range.compareBoundaryPoints(Range.START_TO_END, prevRange) === 0);

          let anchor: Node | null = modifyStart ? range.startContainer : range.endContainer;
          if (anchor.nodeType === Node.TEXT_NODE) {
            anchor = anchor.parentNode;
          }
          if (anchor instanceof HTMLElement && anchor.classList.contains("highlight")) {
            anchor = anchor.parentNode;
          }

          if (!modifyStart && range.endOffset === 0 && anchor) {
            let walk: Node | null = anchor;
            while (walk) {
              while (walk && !walk.previousSibling) {
                walk = walk.parentNode;
                if (walk instanceof HTMLElement && walk.classList.contains("textLayer")) {
                  walk = null;
                  break;
                }
              }
              if (!walk) break;
              walk = walk.previousSibling;
              if (walk && walk.childNodes.length > 0) {
                anchor = walk;
                break;
              }
            }
          }

          const anchorParent = anchor instanceof Node ? anchor.parentElement : null;
          const parentTextLayer = anchorParent?.closest<HTMLDivElement>(".textLayer") ?? null;
          const endDiv = parentTextLayer ? textLayers.get(parentTextLayer) : undefined;
          if (
            parentTextLayer &&
            endDiv &&
            anchor &&
            anchorParent &&
            parentTextLayer.contains(anchor) &&
            anchor !== parentTextLayer
          ) {
            endDiv.style.width = parentTextLayer.style.width;
            endDiv.style.height = parentTextLayer.style.height;
            endDiv.style.userSelect = "text";
            anchorParent.insertBefore(endDiv, modifyStart ? anchor : anchor.nextSibling);
          }
          prevRange = range.cloneRange();
        } catch {
          // Detach/cross-node boundary comparisons can fail transiently during unmount.
          prevRange = null;
        }
      },
      { signal },
    );
  };

  const registry: PdfSelectionRegistry = {
    registerTextLayer(textLayerDiv, endOfContent) {
      if (textLayers.has(textLayerDiv)) {
        textLayers.set(textLayerDiv, endOfContent);
        return;
      }
      const onMouseDown = (ev: MouseEvent) => {
        if (ev.button !== 0) return;
        textLayerDiv.classList.add("selecting");
      };
      textLayerDiv.addEventListener("mousedown", onMouseDown);
      layerListeners.set(textLayerDiv, onMouseDown);
      textLayers.set(textLayerDiv, endOfContent);
      ensureGlobalListeners();
    },
    unregisterTextLayer(textLayerDiv) {
      const listener = layerListeners.get(textLayerDiv);
      if (listener) {
        textLayerDiv.removeEventListener("mousedown", listener);
        layerListeners.delete(textLayerDiv);
      }
      textLayers.delete(textLayerDiv);
      if (textLayers.size === 0) {
        globalAC?.abort();
        globalAC = null;
        prevRange = null;
      }
    },
  };

  return {
    registry,
    dispose() {
      for (const [layer, listener] of layerListeners) {
        layer.removeEventListener("mousedown", listener);
      }
      layerListeners.clear();
      textLayers.clear();
      globalAC?.abort();
      globalAC = null;
      prevRange = null;
    },
  };
}

const PdfViewer = forwardRef<ReaderViewerHandle, PdfViewerProps>(function PdfViewer(
  {
    fileUrl,
    initialCfi,
    initialProgress,
    readingMode,
    pageColumns,
    zoom,
    theme,
    adaptPdfColors = true,
    onReady,
    onRelocate,
    onFitPercentChange,
    onSelectionContextMenu,
    onShowAnnotation,
    onHistoryChange,
    onLinkJump,
    onSurfaceClick,
    onError,
    openPdfDocumentImpl = openPdfDocument,
  },
  ref,
) {
  const scrollerRef = useRef<HTMLDivElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);

  // Keep fresh callbacks and reactive props accessible inside imperative handlers.
  const callbacksRef = useRef({
    onReady,
    onRelocate,
    onFitPercentChange,
    onSelectionContextMenu,
    onShowAnnotation,
    onHistoryChange,
    onLinkJump,
    onSurfaceClick,
    onError,
  });
  callbacksRef.current = {
    onReady,
    onRelocate,
    onFitPercentChange,
    onSelectionContextMenu,
    onShowAnnotation,
    onHistoryChange,
    onLinkJump,
    onSurfaceClick,
    onError,
  };

  const readingModeRef = useRef(readingMode);
  readingModeRef.current = readingMode;
  const pageColumnsRef = useRef(pageColumns);
  pageColumnsRef.current = pageColumns;
  const zoomRef = useRef<number | "fit">(zoom);
  zoomRef.current = zoom;
  const themeRef = useRef<ReaderTheme>(theme);
  themeRef.current = theme;
  const adaptPdfColorsRef = useRef<boolean>(adaptPdfColors);
  adaptPdfColorsRef.current = adaptPdfColors;
  const initialCfiRef = useRef(initialCfi);
  initialCfiRef.current = initialCfi;
  const initialProgressRef = useRef(initialProgress);
  initialProgressRef.current = initialProgress;

  // Imperative document engine state (scoped per opened PDF).
  const engineRef = useRef<{
    opened: OpenedPdfDocument | null;
    pdf: PDFDocumentProxy | null;
    scheduler: PdfRenderScheduler | null;
    selectionController: ReturnType<typeof createSelectionController> | null;
    pageSizes: PageSizeEntry[];
    rows: RowModel[];
    controllers: Map<number, PdfPageController>;
    rowByPage: Map<number, RowModel>;
    currentPage: number;
    currentRowIndex: number;
    currentScale: number;
    appliedZoom: number | "fit";
    lastReportedFitPercent: number;
    resizeDragging: boolean;
    scrollRaf: number;
    resizeTimer: number | null;
    annotations: Map<string, StoredAnnotation>;
    flashAnnotations: Map<string, StoredAnnotation>;
    outlineEntries: ResolvedOutlineEntry[];
    lastChapterIndex: number;
    historyEntries: number[];
    historyIndex: number;
    pointerDownPos: { x: number; y: number } | null;
    lastDragDistance: number;
    closed: boolean;
    fatalErrorReported: boolean;
    docEpoch: number;
    navSeq: number;
    pendingRowIndex: number | null;
    programmaticScrollLock: { scrollTop: number } | null;
  }>({
    opened: null,
    pdf: null,
    scheduler: null,
    selectionController: null,
    pageSizes: [],
    rows: [],
    controllers: new Map(),
    rowByPage: new Map(),
    currentPage: 1,
    currentRowIndex: 0,
    currentScale: 1,
    appliedZoom: zoom,
    lastReportedFitPercent: 0,
    resizeDragging: false,
    scrollRaf: 0,
    resizeTimer: null,
    annotations: new Map(),
    flashAnnotations: new Map(),
    outlineEntries: [],
    lastChapterIndex: -1,
    historyEntries: [],
    historyIndex: -1,
    pointerDownPos: null,
    lastDragDistance: 0,
    closed: false,
    fatalErrorReported: false,
    docEpoch: 0,
    navSeq: 0,
    pendingRowIndex: null,
    programmaticScrollLock: null,
  });

  const activationOffset = (): number => {
    const h = scrollerRef.current?.clientHeight || 800;
    return Math.min(h * 0.15, 120);
  };

  const chapterIndexForPage = (page: number): number => {
    const entries = engineRef.current.outlineEntries;
    let matched = -1;
    for (const entry of entries) {
      if (entry.page <= page) {
        matched = entry.chapterIndex;
      } else {
        break;
      }
    }
    return matched;
  };

  const getAnnotationsForPage = (pageNumber: number): PdfHighlightOverlayItem[] => {
    const eng = engineRef.current;
    const out: PdfHighlightOverlayItem[] = [];

    for (const ann of eng.annotations.values()) {
      const rects = ann.rectsByPage.get(pageNumber);
      if (rects && rects.length > 0) {
        out.push({ value: ann.value, color: ann.color, rects });
      } else if (ann.legacyPage === pageNumber && ann.textContent) {
        out.push({
          value: ann.value,
          color: ann.color,
          legacyTextContent: ann.textContent,
        });
      }
    }

    for (const flash of eng.flashAnnotations.values()) {
      const rects = flash.rectsByPage.get(pageNumber);
      if (rects && rects.length > 0) {
        out.push({
          value: flash.value,
          color: flash.color,
          rects,
          isFlash: true,
        });
      } else if (flash.legacyPage === pageNumber && flash.textContent) {
        out.push({
          value: flash.value,
          color: flash.color,
          legacyTextContent: flash.textContent,
          isFlash: true,
        });
      }
    }

    return out;
  };

  const emitHistoryState = () => {
    const eng = engineRef.current;
    callbacksRef.current.onHistoryChange({
      canGoBack: eng.historyIndex > 0,
      canGoForward: eng.historyIndex >= 0 && eng.historyIndex < eng.historyEntries.length - 1,
    });
  };

  const pushHistoryJump = (fromPage: number, toPage: number) => {
    const eng = engineRef.current;
    if (fromPage === toPage) return;
    if (eng.historyIndex < 0) {
      eng.historyEntries = [fromPage, toPage];
      eng.historyIndex = 1;
    } else {
      eng.historyEntries = eng.historyEntries.slice(0, eng.historyIndex + 1);
      if (eng.historyEntries[eng.historyIndex] !== fromPage) {
        eng.historyEntries.push(fromPage);
      }
      eng.historyEntries.push(toPage);
      eng.historyIndex = eng.historyEntries.length - 1;
    }
    emitHistoryState();
  };

  const computeFitScale = (): number => {
    const eng = engineRef.current;
    const scroller = scrollerRef.current;
    const containerW = Math.max((scroller?.clientWidth || 800) - CONTAINER_PADDING * 2, 1);
    if (eng.pageSizes.length === 0) return 1;

    const isSpread = pageColumnsRef.current === 2;
    const activeRow = eng.rows[eng.currentRowIndex];
    let rowNaturalWidth = 0;

    if (activeRow && activeRow.pages.length > 0) {
      if (isSpread && activeRow.pages.length === 1 && eng.pageSizes.length >= 2) {
        // Cover page in paginated 2-column spread: size fit-width against a full spread
        // (page 1 + page 2) so zoom % stays consistent with ReaderBottomPills.
        rowNaturalWidth = eng.pageSizes[0].width + eng.pageSizes[1].width;
      } else {
        for (const p of activeRow.pages) {
          rowNaturalWidth += eng.pageSizes[p - 1]?.width ?? DEFAULT_PAGE_WIDTH;
        }
      }
    } else {
      const first = eng.pageSizes[0]?.width ?? DEFAULT_PAGE_WIDTH;
      const second = isSpread && eng.pageSizes.length > 1 ? eng.pageSizes[1].width : 0;
      rowNaturalWidth = first + second;
    }

    const scale = containerW / Math.max(1, rowNaturalWidth);
    const fitPct = Math.max(10, Math.round(scale * 100));
    if (fitPct !== eng.lastReportedFitPercent) {
      eng.lastReportedFitPercent = fitPct;
      callbacksRef.current.onFitPercentChange(fitPct);
    }
    return scale;
  };

  const resolveEffectiveScale = (): number => {
    const fitScale = computeFitScale();
    const z = zoomRef.current;
    if (z === "fit") return fitScale;
    return Math.max(0.5, Math.min(3.0, z / 100));
  };

  const applyRowDimensions = (scale: number) => {
    const eng = engineRef.current;
    if (scrollerRef.current) {
      scrollerRef.current.style.setProperty("--scale-factor", String(scale));
    }

    let cursorY = CONTAINER_PADDING;
    for (const row of eng.rows) {
      let rowHeight = 0;
      for (const slot of row.slots) {
        const size = eng.pageSizes[slot.pageNumber - 1] ?? {
          width: DEFAULT_PAGE_WIDTH,
          height: DEFAULT_PAGE_HEIGHT,
          known: false,
        };
        const w = Math.max(1, Math.floor(size.width * scale));
        const h = Math.max(1, Math.floor(size.height * scale));
        slot.element.style.width = `${w}px`;
        slot.element.style.height = `${h}px`;
        if (h > rowHeight) rowHeight = h;
      }
      row.top = cursorY;
      row.height = rowHeight;
      cursorY += rowHeight + ROW_GAP;
    }
  };

  const findRowAtY = (y: number): RowModel | null => {
    const rows = engineRef.current.rows;
    if (rows.length === 0) return null;
    let lo = 0;
    let hi = rows.length - 1;
    let result = rows.length - 1;
    while (lo <= hi) {
      const mid = (lo + hi) >>> 1;
      const row = rows[mid];
      if (row.top + row.height >= y) {
        result = mid;
        hi = mid - 1;
      } else {
        lo = mid + 1;
      }
    }
    return rows[result] ?? null;
  };

  const emitRelocateForPage = (page: number, force = false, isInitialLayout = false) => {
    const eng = engineRef.current;
    const pdf = eng.pdf;
    if (!pdf || eng.closed) return;

    const total = pdf.numPages;
    const clampedPage = Math.min(total, Math.max(1, page));
    const row = eng.rowByPage.get(clampedPage);
    const chapterIdx = chapterIndexForPage(clampedPage);

    if (!force && clampedPage === eng.currentPage && chapterIdx === eng.lastChapterIndex) {
      return;
    }

    eng.currentPage = clampedPage;
    if (row) eng.currentRowIndex = row.index;
    eng.lastChapterIndex = chapterIdx;

    const fraction = total <= 1 ? 1 : (clampedPage - 1) / (total - 1);
    const spreadRange =
      row && row.pages.length > 0
        ? { start: row.pages[0], end: row.pages[row.pages.length - 1] }
        : { start: clampedPage, end: clampedPage };

    callbacksRef.current.onRelocate({
      cfi: formatPdfPageLocator(clampedPage),
      fraction,
      pageInfo: { current: clampedPage, total },
      spreadRange,
      chapterIndex: chapterIdx,
      timeLeftMinutes: null,
      ...(isInitialLayout ? { isInitialLayout: true } : {}),
    });
  };

  const sweepVirtualization = () => {
    const eng = engineRef.current;
    const scroller = scrollerRef.current;
    if (!scroller || !eng.scheduler || eng.closed || eng.rows.length === 0) return;

    const scale = eng.currentScale;

    if (readingModeRef.current === "paginated") {
      const activeRow = eng.rows[eng.currentRowIndex] ?? eng.rows[0];
      if (!activeRow) return;
      const activePages = new Set(activeRow.pages);

      for (const [pageNum, ctrl] of eng.controllers) {
        if (!activePages.has(pageNum) && ctrl.isMounted) {
          ctrl.unmount();
        }
      }

      const priorities = new Map<number, RenderPriority>();
      for (const pageNum of activeRow.pages) {
        const prio: RenderPriority = { visible: true, distanceFromCenter: 0 };
        priorities.set(pageNum, prio);
        const ctrl = eng.controllers.get(pageNum);
        ctrl?.mount(scale, prio);
      }
      eng.scheduler.updatePriorities(priorities);
      return;
    }

    const scrollTop = scroller.scrollTop;
    const viewHeight = scroller.clientHeight || 800;
    const viewBottom = scrollTop + viewHeight;
    const viewCenter = scrollTop + viewHeight / 2;

    const mountTop = scrollTop - viewHeight * MOUNT_BUFFER_VIEWPORTS;
    const mountBottom = viewBottom + viewHeight * MOUNT_BUFFER_VIEWPORTS;
    const unmountTop = scrollTop - viewHeight * UNMOUNT_BUFFER_VIEWPORTS;
    const unmountBottom = viewBottom + viewHeight * UNMOUNT_BUFFER_VIEWPORTS;

    // 1. Tear down pages beyond +/-1.75 viewports first to reclaim canvas & proxy memory.
    for (const [pageNum, ctrl] of eng.controllers) {
      if (!ctrl.isMounted) continue;
      const row = eng.rowByPage.get(pageNum);
      if (!row || row.top + row.height < unmountTop || row.top > unmountBottom) {
        ctrl.unmount();
      }
    }

    // 2. Mount and prioritize rows within +/-1.0 viewports using O(log N) start lookup.
    const firstRow = findRowAtY(mountTop);
    const startIdx = firstRow ? firstRow.index : 0;
    const priorities = new Map<number, RenderPriority>();
    const toMount: Array<{ ctrl: PdfPageController; prio: RenderPriority }> = [];

    for (let i = startIdx; i < eng.rows.length; i++) {
      const row = eng.rows[i];
      if (row.top > mountBottom) break;
      if (row.top + row.height < mountTop) continue;

      const visible = row.top + row.height > scrollTop && row.top < viewBottom;
      const distanceFromCenter = Math.abs(row.top + row.height / 2 - viewCenter);
      const prio: RenderPriority = { visible, distanceFromCenter };

      for (const pageNum of row.pages) {
        priorities.set(pageNum, prio);
        const ctrl = eng.controllers.get(pageNum);
        if (ctrl && !ctrl.isMounted) {
          toMount.push({ ctrl, prio });
        }
      }
    }

    eng.scheduler.updatePriorities(priorities);
    // Mount visible pages closest to center first so they claim scheduler slots first.
    toMount.sort((a, b) => {
      if (a.prio.visible !== b.prio.visible) return a.prio.visible ? -1 : 1;
      return a.prio.distanceFromCenter - b.prio.distanceFromCenter;
    });
    for (const { ctrl, prio } of toMount) {
      ctrl.mount(scale, prio);
    }
  };

  const isNavigationCurrent = (docEpoch: number, seq: number): boolean => {
    const eng = engineRef.current;
    return !eng.closed && eng.docEpoch === docEpoch && eng.navSeq === seq;
  };

  const ensurePagesProbed = async (
    pageNumbers: number[],
    docEpoch: number,
    seq: number,
  ): Promise<Map<number, PDFPageProxy>> => {
    const eng = engineRef.current;
    const result = new Map<number, PDFPageProxy>();
    if (!isNavigationCurrent(docEpoch, seq) || !eng.scheduler || !eng.pdf) return result;

    const unique = Array.from(
      new Set(
        pageNumbers.filter(
          (p) => Number.isInteger(p) && p >= 1 && p <= eng.pdf!.numPages,
        ),
      ),
    );
    const measured = new Map<number, { page: PDFPageProxy; width: number; height: number }>();

    await Promise.all(
      unique.map(async (pageNum) => {
        try {
          const page = await eng.scheduler!.getPage(pageNum);
          if (!isNavigationCurrent(docEpoch, seq)) return;
          const baseVp = page.getViewport({ scale: 1 });
          measured.set(pageNum, { page, width: baseVp.width, height: baseVp.height });
        } catch {
          // Fall back to existing estimate if page probing fails.
        }
      }),
    );

    if (!isNavigationCurrent(docEpoch, seq)) return result;

    let anyChanged = false;
    for (const [pageNum, info] of measured) {
      result.set(pageNum, info.page);
      const entry = eng.pageSizes[pageNum - 1];
      if (entry) {
        const changed =
          !entry.known ||
          Math.abs(entry.width - info.width) > 0.5 ||
          Math.abs(entry.height - info.height) > 0.5;
        entry.width = info.width;
        entry.height = info.height;
        entry.known = true;
        if (changed) anyChanged = true;
      }
    }

    if (anyChanged && eng.rows.length > 0) {
      applyRowDimensions(eng.currentScale);
    }
    return result;
  };

  const syncFitScaleForCurrentRow = (): boolean => {
    const eng = engineRef.current;
    if (eng.closed || !eng.pdf || eng.rows.length === 0) return false;
    if (zoomRef.current !== "fit") return false;
    const nextScale = resolveEffectiveScale();
    if (Math.abs(nextScale - eng.currentScale) <= 1e-4) return false;
    eng.currentScale = nextScale;
    applyRowDimensions(nextScale);
    for (const [pageNum, ctrl] of eng.controllers) {
      if (!ctrl.isMounted) continue;
      const row = eng.rowByPage.get(pageNum);
      const visible =
        readingModeRef.current === "paginated" || row?.index === eng.currentRowIndex;
      ctrl.updateScale(nextScale, { visible, distanceFromCenter: 0 });
    }
    return true;
  };

  const handleNaturalSizeMeasured = (
    pageNumber: number,
    naturalW: number,
    naturalH: number,
  ) => {
    const eng = engineRef.current;
    if (eng.closed) return;
    const idx = pageNumber - 1;
    const existing = eng.pageSizes[idx];
    if (!existing) return;

    const changed =
      Math.abs(existing.width - naturalW) > 0.5 ||
      Math.abs(existing.height - naturalH) > 0.5;
    existing.width = naturalW;
    existing.height = naturalH;
    existing.known = true;

    if (!changed) return;

    const row = eng.rowByPage.get(pageNumber);
    const scroller = scrollerRef.current;
    const oldRowTop = row?.top ?? 0;
    const oldRowHeight = row?.height ?? 0;
    const line = scroller ? scroller.scrollTop + activationOffset() : 0;

    const isActivePaginatedPage =
      readingModeRef.current === "paginated" &&
      Boolean(eng.rows[eng.currentRowIndex]?.pages.includes(pageNumber));

    if (zoomRef.current === "fit" && (pageNumber <= 2 || isActivePaginatedPage)) {
      const nextScale = resolveEffectiveScale();
      const scaleChanged = Math.abs(nextScale - eng.currentScale) > 1e-4;
      eng.currentScale = nextScale;
      applyRowDimensions(eng.currentScale);
      if (scaleChanged) {
        for (const [pNum, ctrl] of eng.controllers) {
          if (!ctrl.isMounted) continue;
          const pRow = eng.rowByPage.get(pNum);
          const visible =
            readingModeRef.current === "paginated" || pRow?.index === eng.currentRowIndex;
          ctrl.updateScale(nextScale, { visible, distanceFromCenter: 0 });
        }
        if (readingModeRef.current === "paginated") {
          centerHorizontalOverflow();
        }
      }
    } else {
      applyRowDimensions(eng.currentScale);
    }

    if (
      readingModeRef.current === "scrolling" &&
      scroller &&
      row &&
      oldRowTop + oldRowHeight <= line
    ) {
      const delta = row.height - oldRowHeight;
      if (delta !== 0) {
        scroller.scrollTop = Math.max(0, scroller.scrollTop + delta);
        if (eng.programmaticScrollLock) {
          eng.programmaticScrollLock = { scrollTop: scroller.scrollTop };
        }
      }
    }
  };

  const renderPaginatedRowIntoDom = (rowIndex: number) => {
    const eng = engineRef.current;
    const content = contentRef.current;
    if (!content) return;
    const clamped = Math.max(0, Math.min(eng.rows.length - 1, rowIndex));
    eng.currentRowIndex = clamped;
    const row = eng.rows[clamped];
    if (!row) {
      content.replaceChildren();
      return;
    }
    content.replaceChildren(row.element);
  };

  const scrollToPageLocation = (
    pageNumber: number,
    anchor?: PdfJumpAnchor | null,
    pageProxy?: PDFPageProxy | null,
    isInitialLayout = false,
  ) => {
    const eng = engineRef.current;
    const scroller = scrollerRef.current;
    const row = eng.rowByPage.get(pageNumber);
    if (!row || !scroller) return;

    eng.currentRowIndex = row.index;

    const computeOffsetFromTop = (): number | null => {
      if (!anchor) return null;
      const page = pageProxy ?? eng.controllers.get(pageNumber)?.currentPageProxy ?? null;
      if (page) {
        const vp = page.getViewport({ scale: eng.currentScale });
        return projectAnchorOffsetY(vp, anchor);
      }
      const size = eng.pageSizes[pageNumber - 1];
      if (!size) return null;
      const fallbackY = anchor.kind === "rect" ? anchor.rect[3] : anchor.y;
      if (typeof fallbackY !== "number" || !Number.isFinite(fallbackY)) return null;
      return Math.max(0, Math.min(size.height, size.height - fallbackY)) * eng.currentScale;
    };

    if (readingModeRef.current === "paginated") {
      eng.programmaticScrollLock = null;
      const scaleChanged = syncFitScaleForCurrentRow();
      renderPaginatedRowIntoDom(row.index);
      scroller.scrollTop = 0;
      const offsetFromTop = computeOffsetFromTop();
      if (offsetFromTop !== null) {
        const anchorLead =
          anchor?.kind === "dest"
            ? CONTAINER_PADDING
            : (scroller.clientHeight || 800) / 3;
        scroller.scrollTop = Math.max(0, offsetFromTop - anchorLead);
      }
      sweepVirtualization();
      if (scaleChanged) {
        centerHorizontalOverflow();
      }
      emitRelocateForPage(pageNumber, true, isInitialLayout);
      return;
    }

    const minRowTop = Math.max(0, row.top - CONTAINER_PADDING);
    const maxRowTop = Math.max(minRowTop, row.top + row.height - activationOffset() - 1);
    let targetTop = minRowTop;
    const offsetFromTop = computeOffsetFromTop();
    if (offsetFromTop !== null) {
      // PDF XYZ/FitH destinations specify top-of-viewport; highlight rects center vertically.
      // Clamp within the target row so handleScroll's activation line stays on the destination page.
      const desiredTop =
        anchor?.kind === "dest"
          ? row.top + offsetFromTop - CONTAINER_PADDING
          : row.top + offsetFromTop - (scroller.clientHeight || 800) / 2;
      targetTop = Math.min(maxRowTop, Math.max(minRowTop, desiredTop));
    }
    scroller.scrollTop = targetTop;
    eng.programmaticScrollLock = { scrollTop: scroller.scrollTop };
    sweepVirtualization();
    emitRelocateForPage(pageNumber, true, isInitialLayout);
  };

  const captureScrollAnchor = (): { page: number; ratio: number } | null => {
    const eng = engineRef.current;
    const scroller = scrollerRef.current;
    if (!scroller || eng.rows.length === 0) return null;
    if (readingModeRef.current === "paginated") {
      return { page: eng.currentPage, ratio: 0 };
    }
    const line = scroller.scrollTop + activationOffset();
    const row = findRowAtY(line) ?? eng.rowByPage.get(eng.currentPage);
    if (!row) return null;
    const ratio = row.height > 0 ? Math.max(0, Math.min(1, (line - row.top) / row.height)) : 0;
    const page = row.pages.includes(eng.currentPage) ? eng.currentPage : row.pages[0];
    return { page, ratio };
  };

  const restoreScrollAnchor = (anchor: { page: number; ratio: number } | null) => {
    const eng = engineRef.current;
    const scroller = scrollerRef.current;
    if (!anchor || !scroller || readingModeRef.current !== "scrolling") return;
    const row = eng.rowByPage.get(anchor.page);
    if (!row) return;
    const target = row.top + row.height * anchor.ratio - activationOffset();
    scroller.scrollTop = Math.max(0, target);
    eng.programmaticScrollLock = { scrollTop: scroller.scrollTop };
  };

  const centerHorizontalOverflow = () => {
    const scroller = scrollerRef.current;
    if (!scroller) return;
    requestAnimationFrame(() => {
      if (!scrollerRef.current) return;
      const overflow = scrollerRef.current.scrollWidth - scrollerRef.current.clientWidth;
      scrollerRef.current.scrollLeft = overflow > 0 ? Math.floor(overflow / 2) : 0;
    });
  };

  const relayoutAll = (preservePosition = true) => {
    const eng = engineRef.current;
    if (eng.closed || !eng.pdf || eng.rows.length === 0) return;

    const anchor = preservePosition ? captureScrollAnchor() : null;
    const nextScale = resolveEffectiveScale();
    eng.currentScale = nextScale;

    applyRowDimensions(nextScale);
    restoreScrollAnchor(anchor);

    const scroller = scrollerRef.current;
    const scrollTop = scroller?.scrollTop ?? 0;
    const viewHeight = scroller?.clientHeight || 800;
    const viewCenter = scrollTop + viewHeight / 2;

    for (const [pageNum, ctrl] of eng.controllers) {
      if (!ctrl.isMounted) continue;
      const row = eng.rowByPage.get(pageNum);
      const visible =
        readingModeRef.current === "paginated" ||
        Boolean(row && row.top + row.height > scrollTop && row.top < scrollTop + viewHeight);
      const distanceFromCenter = row ? Math.abs(row.top + row.height / 2 - viewCenter) : 0;
      ctrl.updateScale(nextScale, { visible, distanceFromCenter });
    }

    sweepVirtualization();
    centerHorizontalOverflow();
  };

  const createLinkService = (): PdfLinkServiceAdapter => ({
    async goToDestination(dest: unknown): Promise<void> {
      const eng = engineRef.current;
      if (eng.closed || !eng.pdf) return;
      await navigateToRawDest(dest, true, () => {
        callbacksRef.current.onLinkJump();
      });
    },
    getDestinationHash(dest: unknown): string {
      return encodeOutlineDest(dest) ?? "#";
    },
    getAnchorUrl(hash: string): string {
      return hash || "#";
    },
    addLinkAttributes(link: HTMLAnchorElement, url: string, _newWindow?: boolean): void {
      void _newWindow;
      let parsed: URL;
      try {
        parsed = new URL(url);
      } catch {
        return;
      }
      if (
        parsed.protocol !== "http:" &&
        parsed.protocol !== "https:" &&
        parsed.protocol !== "mailto:"
      ) {
        return;
      }
      link.href = parsed.href;
      link.target = "_blank";
      link.rel = "noopener noreferrer nofollow";
      link.onclick = (ev) => {
        ev.preventDefault();
        ev.stopPropagation();
        void openUrl(parsed.href).catch(() => {});
        return false;
      };
    },
    executeNamedAction(action: string): void {
      switch (action) {
        case "NextPage":
          void stepPage(1);
          break;
        case "PrevPage":
          void stepPage(-1);
          break;
        case "FirstPage":
          void navigateToTarget(1, true);
          break;
        case "LastPage": {
          const total = engineRef.current.pdf?.numPages ?? 1;
          void navigateToTarget(total, true);
          break;
        }
        case "GoBack":
          navigateHistory("back");
          break;
        case "GoForward":
          navigateHistory("forward");
          break;
        default:
          break;
      }
    },
    executeSetOCGState(): void {
      // Optional content groups are left at document defaults in Stage 1.
    },
    async getAttachmentContent(): Promise<Uint8Array | null> {
      return null;
    },
  });

  const rebuildRows = (targetPage: number, isInitialLayout = false) => {
    const eng = engineRef.current;
    const content = contentRef.current;
    if (!content || !eng.pdf || !eng.scheduler || !eng.selectionController || eng.closed) return;

    eng.navSeq += 1;
    eng.pendingRowIndex = null;
    eng.programmaticScrollLock = null;

    // Tear down any previously mounted pages cleanly.
    for (const ctrl of eng.controllers.values()) {
      ctrl.unmount();
    }
    eng.controllers.clear();
    eng.rowByPage.clear();
    eng.rows = [];
    content.replaceChildren();

    const mode = readingModeRef.current;
    const cols = pageColumnsRef.current;
    content.className =
      mode === "paginated" ? "quill-pdf-paginated-content" : "quill-pdf-scroll-content";

    const linkService = createLinkService();
    const plan = buildPdfRowPlan(eng.pdf.numPages, mode, cols);
    const fragment = document.createDocumentFragment();

    for (let rowIdx = 0; rowIdx < plan.length; rowIdx++) {
      const pages = plan[rowIdx];
      const rowEl = document.createElement("div");
      rowEl.className = "quill-pdf-row";
      rowEl.dataset.rowIndex = String(rowIdx);

      const slots: RowModel["slots"] = [];
      for (const pageNumber of pages) {
        const slotEl = document.createElement("div");
        slotEl.className = "quill-pdf-page";
        slotEl.dataset.pageNumber = String(pageNumber);
        rowEl.append(slotEl);

        const controller = new PdfPageController({
          pageNumber,
          container: slotEl,
          scheduler: eng.scheduler,
          linkService,
          selectionRegistry: eng.selectionController.registry,
          getTheme: () => themeRef.current,
          getAdaptPdfColors: () => adaptPdfColorsRef.current,
          getAnnotationsForPage,
          onNaturalSizeMeasured: handleNaturalSizeMeasured,
        });
        eng.controllers.set(pageNumber, controller);
        slots.push({ pageNumber, element: slotEl });
      }

      const rowModel: RowModel = {
        index: rowIdx,
        pages,
        element: rowEl,
        slots,
        top: 0,
        height: 0,
      };
      eng.rows.push(rowModel);
      for (const pageNumber of pages) {
        eng.rowByPage.set(pageNumber, rowModel);
      }

      if (mode === "scrolling") {
        fragment.append(rowEl);
      }
    }

    if (mode === "scrolling") {
      content.append(fragment);
    }

    const clampedPage = Math.min(eng.pdf.numPages, Math.max(1, targetPage));
    const targetRow = eng.rowByPage.get(clampedPage) ?? eng.rows[0];
    eng.currentRowIndex = targetRow ? targetRow.index : 0;

    eng.currentScale = resolveEffectiveScale();
    applyRowDimensions(eng.currentScale);

    if (mode === "paginated") {
      renderPaginatedRowIntoDom(eng.currentRowIndex);
    }

    scrollToPageLocation(clampedPage, null, null, isInitialLayout);
    centerHorizontalOverflow();
  };

  const resolveDestinationPage = async (
    dest: unknown,
  ): Promise<{ page: number; anchor: PdfJumpAnchor | null } | null> => {
    const pdf = engineRef.current.pdf;
    if (!pdf) return null;
    try {
      const resolved =
        typeof dest === "string" ? await pdf.getDestination(dest) : dest;
      if (!Array.isArray(resolved) || resolved.length === 0) return null;
      const refObj = resolved[0];
      let pageIndex: number;
      if (typeof refObj === "number" && Number.isInteger(refObj)) {
        pageIndex = refObj;
      } else if (refObj && typeof refObj === "object") {
        pageIndex = await pdf.getPageIndex(refObj as Parameters<PDFDocumentProxy["getPageIndex"]>[0]);
      } else {
        return null;
      }
      const page = pageIndex + 1;
      if (!Number.isSafeInteger(page) || page < 1 || page > pdf.numPages) return null;
      return { page, anchor: parseDestAnchor(resolved) };
    } catch {
      return null;
    }
  };

  const probeForNavigation = async (
    targetPage: number,
    anchor: PdfJumpAnchor | null,
    docEpoch: number,
    seq: number,
  ): Promise<PDFPageProxy | null> => {
    const eng = engineRef.current;
    const row = eng.rowByPage.get(targetPage);
    const pagesToProbe: number[] = [];
    if (anchor) {
      pagesToProbe.push(targetPage);
    }
    if (readingModeRef.current === "paginated" && zoomRef.current === "fit" && row) {
      for (const p of row.pages) {
        if (!eng.pageSizes[p - 1]?.known) {
          pagesToProbe.push(p);
        }
      }
    }
    if (pagesToProbe.length === 0) return null;
    const probed = await ensurePagesProbed(pagesToProbe, docEpoch, seq);
    return probed.get(targetPage) ?? null;
  };

  const navigateToRawDest = async (
    dest: unknown,
    pushHistory: boolean,
    onCommittedLinkJump?: () => void,
  ): Promise<boolean> => {
    const eng = engineRef.current;
    if (eng.closed || !eng.pdf) return false;

    const docEpoch = eng.docEpoch;
    const seq = ++eng.navSeq;
    eng.pendingRowIndex = null;

    const resolved = await resolveDestinationPage(dest);
    if (!resolved || !isNavigationCurrent(docEpoch, seq)) return false;

    const targetRow = eng.rowByPage.get(resolved.page);
    eng.pendingRowIndex = targetRow ? targetRow.index : null;

    const pageProxy = await probeForNavigation(resolved.page, resolved.anchor, docEpoch, seq);
    if (!isNavigationCurrent(docEpoch, seq)) return false;

    eng.pendingRowIndex = null;
    onCommittedLinkJump?.();
    const fromPage = eng.currentPage;
    const samePage = resolved.page === fromPage;
    if (pushHistory && !samePage) {
      pushHistoryJump(fromPage, resolved.page);
    }
    scrollToPageLocation(resolved.page, resolved.anchor, pageProxy, samePage);
    return true;
  };

  const navigateToTarget = async (
    target: string | number,
    pushHistory: boolean,
  ): Promise<boolean> => {
    const eng = engineRef.current;
    if (eng.closed || !eng.pdf) return false;

    if (typeof target === "string" && target.startsWith(PDF_DEST_PREFIX)) {
      try {
        const parsedDest = JSON.parse(target.slice(PDF_DEST_PREFIX.length)) as unknown;
        return await navigateToRawDest(parsedDest, pushHistory);
      } catch {
        return false;
      }
    }

    let targetPage: number;
    let anchor: PdfJumpAnchor | null = null;
    if (typeof target === "number") {
      targetPage = Math.min(eng.pdf.numPages, Math.max(1, Math.floor(target)));
    } else {
      const parsed = parsePdfLocator(target);
      if (!parsed) return false;
      targetPage = Math.min(eng.pdf.numPages, Math.max(1, getPdfLocatorPage(parsed)));
      const firstRect = parsed.kind === "range" ? parsed.pages[0]?.rects[0] ?? null : null;
      if (firstRect) {
        anchor = { kind: "rect", rect: firstRect };
      }
    }

    const docEpoch = eng.docEpoch;
    const seq = ++eng.navSeq;
    const targetRow = eng.rowByPage.get(targetPage);
    eng.pendingRowIndex = targetRow ? targetRow.index : null;

    const pageProxy = await probeForNavigation(targetPage, anchor, docEpoch, seq);
    if (!isNavigationCurrent(docEpoch, seq)) return false;

    eng.pendingRowIndex = null;
    const fromPage = eng.currentPage;
    const samePage = targetPage === fromPage;
    if (pushHistory && !samePage) {
      pushHistoryJump(fromPage, targetPage);
    }
    scrollToPageLocation(targetPage, anchor, pageProxy, samePage);
    return true;
  };

  const stepPage = async (direction: -1 | 1): Promise<void> => {
    const eng = engineRef.current;
    if (eng.closed || !eng.pdf || eng.rows.length === 0) return;

    const baseRowIdx = eng.pendingRowIndex ?? eng.currentRowIndex;
    const nextRowIdx = Math.max(
      0,
      Math.min(eng.rows.length - 1, baseRowIdx + direction),
    );
    if (nextRowIdx === baseRowIdx) return;

    const nextRow = eng.rows[nextRowIdx];
    if (!nextRow || nextRow.pages.length === 0) return;

    const docEpoch = eng.docEpoch;
    const seq = ++eng.navSeq;
    eng.pendingRowIndex = nextRowIdx;

    await probeForNavigation(nextRow.pages[0], null, docEpoch, seq);
    if (!isNavigationCurrent(docEpoch, seq)) return;

    eng.pendingRowIndex = null;
    scrollToPageLocation(nextRow.pages[0]);
  };

  const navigateHistory = (direction: "back" | "forward") => {
    const eng = engineRef.current;
    if (eng.closed || !eng.pdf) return;
    if (direction === "back") {
      if (eng.historyIndex <= 0) return;
      eng.historyIndex -= 1;
    } else {
      if (eng.historyIndex < 0 || eng.historyIndex >= eng.historyEntries.length - 1) return;
      eng.historyIndex += 1;
    }
    eng.navSeq += 1;
    eng.pendingRowIndex = null;
    const targetPage = eng.historyEntries[eng.historyIndex];
    emitHistoryState();
    if (targetPage !== undefined) {
      scrollToPageLocation(targetPage);
    }
  };

  const buildStoredAnnotation = (input: ReaderAnnotationInput): StoredAnnotation | null => {
    const parsed = parsePdfLocator(input.value);
    if (!parsed) return null;

    const rectsByPage = new Map<number, PdfRect[]>();
    let legacyPage: number | null = null;

    if (parsed.kind === "range") {
      for (const entry of parsed.pages) {
        rectsByPage.set(entry.page, entry.rects);
      }
    } else if (parsed.kind === "legacy") {
      legacyPage = parsed.page;
    } else {
      return null;
    }

    return {
      value: input.value,
      color: input.color || "yellow",
      textContent: input.textContent ?? null,
      rectsByPage,
      legacyPage,
    };
  };

  const redrawAffectedPages = (stored: StoredAnnotation) => {
    const eng = engineRef.current;
    for (const page of stored.rectsByPage.keys()) {
      eng.controllers.get(page)?.redrawHighlights();
    }
    if (stored.legacyPage !== null) {
      eng.controllers.get(stored.legacyPage)?.redrawHighlights();
    }
  };

  const disposeEngine = () => {
    const eng = engineRef.current;
    eng.closed = true;
    eng.docEpoch += 1;
    eng.navSeq += 1;
    eng.pendingRowIndex = null;
    eng.programmaticScrollLock = null;
    if (eng.scrollRaf) {
      cancelAnimationFrame(eng.scrollRaf);
      eng.scrollRaf = 0;
    }
    if (eng.resizeTimer !== null) {
      window.clearTimeout(eng.resizeTimer);
      eng.resizeTimer = null;
    }
    for (const ctrl of eng.controllers.values()) {
      ctrl.unmount();
    }
    eng.controllers.clear();
    eng.rowByPage.clear();
    eng.rows = [];
    eng.pageSizes = [];
    eng.annotations.clear();
    eng.flashAnnotations.clear();
    eng.outlineEntries = [];
    eng.historyEntries = [];
    eng.historyIndex = -1;
    eng.scheduler?.dispose();
    eng.scheduler = null;
    eng.selectionController?.dispose();
    eng.selectionController = null;
    const opened = eng.opened;
    eng.opened = null;
    eng.pdf = null;
    if (contentRef.current) {
      contentRef.current.replaceChildren();
    }
    if (opened) {
      void opened.destroy().catch(() => {});
    }
  };

  useImperativeHandle(
    ref,
    (): ReaderViewerHandle => {
      const historyHandle: ReaderHistoryHandle = {
        get canGoBack() {
          return engineRef.current.historyIndex > 0;
        },
        get canGoForward() {
          const eng = engineRef.current;
          return eng.historyIndex >= 0 && eng.historyIndex < eng.historyEntries.length - 1;
        },
        back() {
          navigateHistory("back");
        },
        forward() {
          navigateHistory("forward");
        },
      };

      return {
        async goTo(target) {
          return await navigateToTarget(target, true);
        },
        async prev() {
          await stepPage(-1);
        },
        async next() {
          await stepPage(1);
        },
        history: historyHandle,
        async addAnnotation(annotation) {
          const eng = engineRef.current;
          if (eng.closed) return;
          const stored = buildStoredAnnotation(annotation);
          if (!stored) return;
          const isFlash =
            annotation.flash === true ||
            (annotation.flash !== false && stored.color.startsWith("#"));
          if (isFlash) {
            eng.flashAnnotations.set(stored.value, stored);
          } else {
            eng.annotations.set(stored.value, stored);
          }
          redrawAffectedPages(stored);
        },
        async deleteAnnotation({ value, flash }) {
          const eng = engineRef.current;
          if (eng.closed) return;
          if (flash === true) {
            const existingFlash = eng.flashAnnotations.get(value);
            if (existingFlash) {
              eng.flashAnnotations.delete(value);
              redrawAffectedPages(existingFlash);
            }
            return;
          }
          const saved = eng.annotations.get(value);
          if (saved) {
            eng.annotations.delete(value);
            redrawAffectedPages(saved);
          }
        },
        redrawAnnotations() {
          const eng = engineRef.current;
          for (const ctrl of eng.controllers.values()) {
            if (ctrl.isMounted) ctrl.redrawHighlights();
          }
        },
        deselect() {
          window.getSelection()?.removeAllRanges();
        },
        setResizeDragging(dragging) {
          const eng = engineRef.current;
          eng.resizeDragging = dragging;
          if (!dragging) {
            relayoutAll(true);
          }
        },
        setZoom(nextZoom) {
          zoomRef.current = nextZoom;
          engineRef.current.appliedZoom = nextZoom;
          relayoutAll(true);
        },
        relayout() {
          if (engineRef.current.resizeDragging) return;
          relayoutAll(true);
        },
        getPageCount() {
          return engineRef.current.pdf?.numPages ?? 0;
        },
        close() {
          disposeEngine();
        },
      };
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [],
  );

  // Open PDF document once per fileUrl.
  useEffect(() => {
    const abortController = new AbortController();
    const eng = engineRef.current;
    disposeEngine();
    eng.closed = false;
    eng.fatalErrorReported = false;
    eng.lastReportedFitPercent = 0;
    eng.lastChapterIndex = -1;

    let cancelled = false;

    const reportFatalError = (err: unknown) => {
      if (cancelled || abortController.signal.aborted || eng.fatalErrorReported) return;
      eng.fatalErrorReported = true;
      disposeEngine();
      callbacksRef.current.onError(err);
    };

    const init = async () => {
      const opened = await openPdfDocumentImpl(fileUrl, {
        signal: abortController.signal,
        onRuntimeError: (err) => {
          if (cancelled || abortController.signal.aborted) return;
          console.error("PDF range transport error:", err);
          reportFatalError(err);
        },
      });

      if (cancelled || abortController.signal.aborted || eng.fatalErrorReported) {
        await opened.destroy().catch(() => {});
        return;
      }

      const pdf = opened.pdf;
      const numPages = pdf.numPages;
      const scheduler = new PdfRenderScheduler(pdf);
      const selectionController = createSelectionController();

      eng.opened = opened;
      eng.pdf = pdf;
      eng.scheduler = scheduler;
      eng.selectionController = selectionController;

      const startPage = computeInitialStartPage(
        numPages,
        initialCfiRef.current,
        initialProgressRef.current,
      );

      // Lazy page-size probing: probe page 1 (and startPage / page 2 in spread) immediately;
      // remaining pages inherit page 1's dimensions until hydrated on demand.
      const pagesToProbe = new Set<number>([1, startPage]);
      if (pageColumnsRef.current === 2 && numPages >= 2) {
        pagesToProbe.add(2);
      }

      const probedSizes = new Map<number, { width: number; height: number }>();
      const probedPages = new Map<number, PDFPageProxy>();
      let firstProbeError: unknown = null;
      await Promise.all(
        Array.from(pagesToProbe).map(async (pageNum) => {
          try {
            const p = await scheduler.getPage(pageNum);
            const vp = p.getViewport({ scale: 1 });
            probedPages.set(pageNum, p);
            probedSizes.set(pageNum, { width: vp.width, height: vp.height });
          } catch (err) {
            if (firstProbeError === null) firstProbeError = err;
          }
        }),
      );

      if (cancelled || abortController.signal.aborted || eng.closed || eng.fatalErrorReported) {
        disposeEngine();
        return;
      }
      if (probedSizes.size === 0 && firstProbeError !== null) {
        throw firstProbeError;
      }

      const defaultSize = probedSizes.get(1) ?? {
        width: DEFAULT_PAGE_WIDTH,
        height: DEFAULT_PAGE_HEIGHT,
      };
      eng.pageSizes = Array.from({ length: numPages }, (_, i) => {
        const known = probedSizes.get(i + 1);
        return known
          ? { width: known.width, height: known.height, known: true }
          : { width: defaultSize.width, height: defaultSize.height, known: false };
      });

      let chapters: TocChapter[] = [];
      let rawOutline: PdfOutlineItem[] | null = null;
      try {
        rawOutline = (await pdf.getOutline()) as PdfOutlineItem[] | null;
        if (Array.isArray(rawOutline) && rawOutline.length > 0) {
          chapters = flattenPdfOutline(rawOutline);
        }
      } catch {
        // Outline is optional; continue cleanly if malformed.
      }

      if (cancelled || abortController.signal.aborted || eng.closed || eng.fatalErrorReported) {
        disposeEngine();
        return;
      }

      // Mount row placeholders and jump to initial page (respecting vertical rect if present).
      eng.appliedZoom = zoomRef.current;
      rebuildRows(startPage, true);
      if (initialCfiRef.current) {
        const parsedInitial = parsePdfLocator(initialCfiRef.current);
        if (parsedInitial?.kind === "range" && parsedInitial.pages[0]?.rects[0]) {
          scrollToPageLocation(
            startPage,
            { kind: "rect", rect: parsedInitial.pages[0].rects[0] },
            probedPages.get(startPage) ?? null,
            true,
          );
        }
      }

      callbacksRef.current.onReady({
        chapters,
        pageCount: numPages,
        resolveSavedItemPages: createPdfSavedItemPageResolver(numPages),
      });

      // Resolve outline page indices lazily so active chapter highlighting works
      // without stalling first-page render.
      if (chapters.length > 0) {
        void (async () => {
          const resolvedEntries: ResolvedOutlineEntry[] = [];
          for (let i = 0; i < chapters.length; i++) {
            if (cancelled || eng.closed) return;
            const href = chapters[i].href ?? chapters[i].targetHref;
            if (!href || !href.startsWith(PDF_DEST_PREFIX)) continue;
            try {
              const dest = JSON.parse(href.slice(PDF_DEST_PREFIX.length)) as unknown;
              const loc = await resolveDestinationPage(dest);
              if (loc) {
                resolvedEntries.push({ chapterIndex: i, page: loc.page });
              }
            } catch {
              // Skip unresolvable outline destination.
            }
          }
          if (cancelled || eng.closed) return;
          resolvedEntries.sort((a, b) => a.page - b.page || a.chapterIndex - b.chapterIndex);
          eng.outlineEntries = resolvedEntries;
          const activeChapter = chapterIndexForPage(eng.currentPage);
          if (activeChapter !== eng.lastChapterIndex) {
            emitRelocateForPage(eng.currentPage, true, true);
          }
        })();
      }
    };

    init().catch((err) => {
      if (cancelled || abortController.signal.aborted || eng.fatalErrorReported) return;
      console.error("Failed to initialize direct PDF viewer:", err);
      reportFatalError(err);
    });

    return () => {
      cancelled = true;
      abortController.abort();
      disposeEngine();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [fileUrl, openPdfDocumentImpl]);

  // Rebuild rows smoothly when readingMode or pageColumns changes without re-opening the PDF.
  useEffect(() => {
    const eng = engineRef.current;
    if (!eng.pdf || eng.closed || eng.rows.length === 0) return;
    rebuildRows(eng.currentPage, true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [readingMode, pageColumns]);

  // Re-scale smoothly when zoom changes.
  useEffect(() => {
    const eng = engineRef.current;
    if (!eng.pdf || eng.closed || eng.rows.length === 0) return;
    if (eng.appliedZoom === zoom) return;
    eng.appliedZoom = zoom;
    relayoutAll(true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [zoom]);

  // Update highlights and dark/light canvas mode when Reader paper theme or adaptPdfColors changes.
  useEffect(() => {
    const eng = engineRef.current;
    if (!eng.pdf || eng.closed) return;

    const scroller = scrollerRef.current;
    const scrollTop = scroller?.scrollTop ?? 0;
    const viewHeight = scroller?.clientHeight || 800;
    const viewCenter = scrollTop + viewHeight / 2;

    const mounted: Array<{ ctrl: PdfPageController; prio: RenderPriority }> = [];
    for (const [pageNum, ctrl] of eng.controllers) {
      if (!ctrl.isMounted) continue;
      const row = eng.rowByPage.get(pageNum);
      const visible =
        readingModeRef.current === "paginated" ||
        Boolean(row && row.top + row.height > scrollTop && row.top < scrollTop + viewHeight);
      const distanceFromCenter = row ? Math.abs(row.top + row.height / 2 - viewCenter) : 0;
      mounted.push({ ctrl, prio: { visible, distanceFromCenter } });
    }

    mounted.sort((a, b) => {
      if (a.prio.visible !== b.prio.visible) return a.prio.visible ? -1 : 1;
      return a.prio.distanceFromCenter - b.prio.distanceFromCenter;
    });
    for (const { ctrl, prio } of mounted) {
      ctrl.updateTheme(prio);
    }
  }, [theme, adaptPdfColors]);

  // Observe scroller size changes (e.g. window resize, TOC / side panel open/close).
  useEffect(() => {
    const scroller = scrollerRef.current;
    const eng = engineRef.current;
    if (!scroller || typeof ResizeObserver === "undefined") return;

    const ro = new ResizeObserver(() => {
      if (eng.resizeDragging || !eng.pdf || eng.closed) return;
      if (eng.resizeTimer !== null) window.clearTimeout(eng.resizeTimer);
      eng.resizeTimer = window.setTimeout(() => {
        eng.resizeTimer = null;
        if (!eng.resizeDragging) {
          relayoutAll(true);
        }
      }, 120);
    });
    ro.observe(scroller);
    return () => {
      ro.disconnect();
      if (eng.resizeTimer !== null) {
        window.clearTimeout(eng.resizeTimer);
        eng.resizeTimer = null;
      }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Scroll listener: rAF-throttled virtualization sweep + active page relocation.
  const handleScroll = () => {
    const eng = engineRef.current;
    if (eng.closed || !eng.pdf) return;
    if (eng.scrollRaf) return;
    let ran = false;
    const id = requestAnimationFrame(() => {
      ran = true;
      eng.scrollRaf = 0;
      if (eng.closed || !eng.pdf) return;
      sweepVirtualization();
      if (readingModeRef.current === "scrolling" && scrollerRef.current) {
        const currentTop = scrollerRef.current.scrollTop;
        const lock = eng.programmaticScrollLock;
        if (lock) {
          if (Math.abs(currentTop - lock.scrollTop) <= 1) {
            return;
          }
          eng.programmaticScrollLock = null;
        }
        const line = currentTop + activationOffset();
        const row = findRowAtY(line);
        if (row && row.pages.length > 0) {
          const activePage = row.pages.includes(eng.currentPage)
            ? eng.currentPage
            : row.pages[0];
          emitRelocateForPage(activePage);
        }
      }
    });
    if (!ran) {
      eng.scrollRaf = id;
    }
  };

  const handlePointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    engineRef.current.pointerDownPos = { x: e.clientX, y: e.clientY };
    engineRef.current.lastDragDistance = 0;
  };

  const handlePointerUp = (e: React.PointerEvent<HTMLDivElement>) => {
    const start = engineRef.current.pointerDownPos;
    if (start) {
      engineRef.current.lastDragDistance = Math.hypot(e.clientX - start.x, e.clientY - start.y);
      engineRef.current.pointerDownPos = null;
    }
  };

  const handleClick = (e: React.MouseEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement | null;
    if (target?.closest(".annotationLayer a")) {
      return;
    }

    const sel = window.getSelection();
    const hasSelection = Boolean(sel && !sel.isCollapsed && sel.toString().trim());
    const wasDrag = engineRef.current.lastDragDistance > 4;

    if (wasDrag || (hasSelection && (e.detail >= 2 || Boolean(target?.closest(".textLayer"))))) {
      // Preserve fresh drag or multi-click text selection; don't let <main onClick> deselect it.
      e.stopPropagation();
      callbacksRef.current.onSurfaceClick?.();
      return;
    }

    // Hit-test highlights on the clicked page when there is no active drag selection.
    const pageEl = target?.closest<HTMLElement>(".quill-pdf-page");
    if (pageEl && !hasSelection) {
      const pageNum = Number.parseInt(pageEl.dataset.pageNumber ?? "", 10);
      const ctrl = Number.isFinite(pageNum) ? engineRef.current.controllers.get(pageNum) : undefined;
      if (ctrl && ctrl.isMounted) {
        const rect = pageEl.getBoundingClientRect();
        const hit = ctrl.hitTestHighlight(e.clientX - rect.left, e.clientY - rect.top);
        if (hit) {
          e.stopPropagation();
          callbacksRef.current.onShowAnnotation({
            value: hit.value,
            x: rect.left + hit.anchorRect.left + hit.anchorRect.width / 2,
            y: rect.top + hit.anchorRect.top,
            sectionIndex: pageNum - 1,
          });
          return;
        }
      }
    }

    // Plain click outside text spans clears any lingering text selection.
    if (hasSelection) {
      window.getSelection()?.removeAllRanges();
    }
    callbacksRef.current.onSurfaceClick?.();
  };

  const handleContextMenu = (e: React.MouseEvent<HTMLDivElement>) => {
    e.preventDefault();
    e.stopPropagation();

    const sel = window.getSelection();
    const text = sel?.toString().trim() ?? "";
    if (!text || !sel || sel.rangeCount === 0) return;

    const range = sel.getRangeAt(0);
    const eng = engineRef.current;

    const intersecting: Array<{
      pageNumber: number;
      textLayerEl: HTMLDivElement;
      pageRange: Range;
    }> = [];
    const pageRectsList: PdfPageRects[] = [];

    const mountedControllers = Array.from(eng.controllers.values())
      .filter((c) => c.isMounted)
      .sort((a, b) => a.pageNumber - b.pageNumber);

    for (const ctrl of mountedControllers) {
      const textLayerEl = ctrl.textLayerElement;
      if (!textLayerEl) continue;

      let intersects = false;
      try {
        intersects = range.intersectsNode(textLayerEl);
      } catch {
        continue;
      }
      if (!intersects) continue;

      const pageRange = document.createRange();
      pageRange.selectNodeContents(textLayerEl);
      try {
        if (range.compareBoundaryPoints(Range.START_TO_START, pageRange) > 0) {
          pageRange.setStart(range.startContainer, range.startOffset);
        }
        if (range.compareBoundaryPoints(Range.END_TO_END, pageRange) < 0) {
          pageRange.setEnd(range.endContainer, range.endOffset);
        }
      } catch {
        continue;
      }

      if (pageRange.collapsed) continue;

      const selectionOnPage = collectTextLayerSelection(textLayerEl, range);
      if (!selectionOnPage.hasText) continue;

      intersecting.push({
        pageNumber: ctrl.pageNumber,
        textLayerEl,
        pageRange,
      });

      const viewport = ctrl.currentViewport;
      const pageRect = ctrl.container.getBoundingClientRect();
      if (
        viewport &&
        pageRect.width > 0 &&
        pageRect.height > 0 &&
        selectionOnPage.clientRects.length > 0
      ) {
        const pdfRects = clientRectsToPdfRects(
          selectionOnPage.clientRects,
          {
            left: pageRect.left,
            top: pageRect.top,
            width: pageRect.width,
            height: pageRect.height,
          },
          viewport,
        );
        if (pdfRects.length > 0) {
          pageRectsList.push({ page: ctrl.pageNumber, rects: pdfRects });
        }
      }
    }

    if (intersecting.length === 0) return;

    const cfiRange = formatPdfRangeLocator(pageRectsList) ?? undefined;
    const sectionIndex = intersecting[0].pageNumber - 1;

    let sentence = text;
    let sentenceOffset = 0;
    if (intersecting.length === 1) {
      const extracted = extractRangeSelectionContext(
        intersecting[0].textLayerEl,
        intersecting[0].pageRange,
        text,
      );
      sentence = extracted.sentence;
      sentenceOffset = extracted.matchStart;
    } else {
      const combinedText = intersecting
        .map((entry) => extractCleanTextLayerText(entry.textLayerEl))
        .join(" ");
      const extracted = extractSelectionSentenceWithOffset(combinedText, text);
      sentence = extracted.sentence;
      sentenceOffset = extracted.matchStart;
    }

    callbacksRef.current.onSelectionContextMenu({
      x: e.clientX,
      y: e.clientY,
      text,
      sentence,
      sentenceOffset,
      cfiRange,
      sectionIndex,
    });
  };

  const themeAppearance = resolvePdfThemeAppearance(theme, adaptPdfColors);
  const viewerStyle = {
    "--pdf-gutter-bg": themeAppearance.gutterBg,
    "--pdf-page-bg": themeAppearance.pageBg,
  } as React.CSSProperties;

  return (
    <div
      ref={scrollerRef}
      data-testid="pdf-viewer"
      data-pdf-theme={theme}
      data-pdf-page-theme={themeAppearance.effectivePageTheme}
      data-pdf-page-dark={String(themeAppearance.isDarkPage)}
      className={`quill-pdf-viewer${readingMode === "paginated" ? " is-paginated" : ""}`}
      style={viewerStyle}
      onScroll={handleScroll}
      onPointerDown={handlePointerDown}
      onPointerUp={handlePointerUp}
      onClick={handleClick}
      onContextMenu={handleContextMenu}
    >
      <div
        ref={contentRef}
        className={
          readingMode === "paginated"
            ? "quill-pdf-paginated-content"
            : "quill-pdf-scroll-content"
        }
      />
    </div>
  );
});

export default PdfViewer;
