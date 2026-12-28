/** @vitest-environment jsdom */

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

import { act, createRef } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PDFDocumentProxy, PDFPageProxy, PageViewport, RenderTask } from "pdfjs-dist";

const mockPdfjs = vi.hoisted(() => ({
  textLayerRenderCalls: [] as Array<{ pageNumber?: number; container: HTMLElement }>,
  textLayerUpdateCalls: [] as Array<{ scale: number }>,
  annotationRenderCalls: [] as Array<{ annotations: unknown[] }>,
  annotationLinkServices: [] as Array<Record<string, (...args: unknown[]) => unknown>>,
  openUrl: vi.fn<(url: string) => Promise<void>>(() => Promise.resolve()),
}));

vi.mock("../../platform", () => ({
  openUrl: (url: string) => mockPdfjs.openUrl(url),
}));

vi.mock("./pdfjs", () => {
  class MockTextLayer {
    container: HTMLElement;
    viewport: PageViewport;
    textContentSource: unknown;
    cancelled = false;

    constructor(params: {
      textContentSource: unknown;
      container: HTMLElement;
      viewport: PageViewport;
    }) {
      this.textContentSource = params.textContentSource;
      this.container = params.container;
      this.viewport = params.viewport;
    }

    async render(): Promise<void> {
      mockPdfjs.textLayerRenderCalls.push({ container: this.container });
      const items = (this.textContentSource as { items?: Array<{ str: string }> })?.items ?? [];
      for (const item of items) {
        const span = document.createElement("span");
        span.textContent = item.str;
        this.container.append(span);
      }
    }

    update({ viewport }: { viewport: PageViewport }): void {
      this.viewport = viewport;
      mockPdfjs.textLayerUpdateCalls.push({ scale: viewport.scale });
    }

    cancel(): void {
      this.cancelled = true;
    }
  }

  class MockAnnotationLayer {
    div: HTMLDivElement;
    viewport: PageViewport;
    linkService: Record<string, (...args: unknown[]) => unknown>;

    constructor(params: {
      div: HTMLDivElement;
      viewport: PageViewport;
      linkService: Record<string, (...args: unknown[]) => unknown>;
    }) {
      this.div = params.div;
      this.viewport = params.viewport;
      this.linkService = params.linkService;
      mockPdfjs.annotationLinkServices.push(params.linkService);
    }

    async render(params: { annotations: Array<{ url?: string; dest?: unknown }> }): Promise<void> {
      mockPdfjs.annotationRenderCalls.push({ annotations: params.annotations });
      for (const ann of params.annotations) {
        const section = document.createElement("section");
        section.className = "linkAnnotation";
        const a = document.createElement("a");
        if (ann.url) {
          this.linkService.addLinkAttributes(a, ann.url, true);
        } else if (ann.dest) {
          a.href = String(this.linkService.getDestinationHash(ann.dest));
          a.onclick = () => {
            void this.linkService.goToDestination(ann.dest);
            return false;
          };
        }
        section.append(a);
        this.div.append(section);
      }
    }

    update({ viewport }: { viewport: PageViewport }): void {
      this.viewport = viewport;
    }

    destroy(): void {
      this.div.replaceChildren();
    }
  }

  return {
    ensurePdfjsWorkerConfigured: vi.fn(),
    getPdfDocumentBaseOptions: () => ({}),
    pdfjsLib: {
      PDFDataRangeTransport: class {},
      TextLayer: MockTextLayer,
      AnnotationLayer: MockAnnotationLayer,
    },
  };
});

import PdfViewer, { type PdfViewerProps } from "./PdfViewer";
import { buildPdfRowPlan } from "./PdfPageView";
import { DARK_HIGHLIGHT_COLOR_MAP, LIGHT_HIGHLIGHT_COLOR_MAP } from "../../lib/highlightPalette";
import * as pdfThemeModule from "./pdfTheme";
import type { ReaderViewerHandle } from "../types";
import type { OpenedPdfDocument } from "./pdfTransport";

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (v: T) => void;
  reject: (err?: unknown) => void;
}

function createDeferred<T>(): Deferred<T> {
  let resolve!: (v: T) => void;
  let reject!: (err?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function createMockViewport(
  width: number,
  height: number,
  scale: number,
  options: { rotation?: number; viewBox?: [number, number, number, number] } = {},
): PageViewport {
  const rotation = ((options.rotation ?? 0) % 360 + 360) % 360;
  const vb: [number, number, number, number] = options.viewBox ?? [0, 0, width, height];
  const rawW = vb[2] - vb[0];
  const rawH = vb[3] - vb[1];
  const displayW = rotation === 90 || rotation === 270 ? rawH : rawW;
  const displayH = rotation === 90 || rotation === 270 ? rawW : rawH;
  const scaledW = displayW * scale;
  const scaledH = displayH * scale;
  return {
    width: scaledW,
    height: scaledH,
    scale,
    rotation,
    userUnit: 1,
    viewBox: vb,
    rawDims: { pageWidth: rawW, pageHeight: rawH, pageX: vb[0], pageY: vb[1] },
    clone: (opts?: { scale?: number }) =>
      createMockViewport(width, height, opts?.scale ?? scale, options),
    convertToViewportPoint: (x: number, y: number) => {
      const dx = x - vb[0];
      const dy = y - vb[1];
      if (rotation === 90) {
        return [dy * scale, dx * scale];
      }
      if (rotation === 180) {
        return [(rawW - dx) * scale, dy * scale];
      }
      if (rotation === 270) {
        return [(rawH - dy) * scale, (rawW - dx) * scale];
      }
      return [dx * scale, (rawH - dy) * scale];
    },
    convertToPdfPoint: (vx: number, vy: number) => {
      const ux = vx / scale;
      const uy = vy / scale;
      if (rotation === 90) {
        return [vb[0] + uy, vb[1] + ux];
      }
      if (rotation === 180) {
        return [vb[0] + (rawW - ux), vb[1] + uy];
      }
      if (rotation === 270) {
        return [vb[0] + (rawW - uy), vb[1] + (rawH - ux)];
      }
      return [vb[0] + ux, vb[1] + (rawH - uy)];
    },
  } as unknown as PageViewport;
}

interface MockPdfController {
  opened: OpenedPdfDocument;
  getPageCalls: number[];
  cleanupCalls: number[];
  renderCalls: Array<{ pageNumber: number; scale: number; canvas: HTMLCanvasElement }>;
  pendingRenders: Map<number, Array<{ deferred: Deferred<void>; cancel: ReturnType<typeof vi.fn> }>>;
  pendingGetPages: Map<number, Deferred<void>>;
  destroySpy: ReturnType<typeof vi.fn>;
}

function createMockPdf(options: {
  numPages: number;
  pageSize?: (pageNumber: number) => {
    width: number;
    height: number;
    rotation?: number;
    viewBox?: [number, number, number, number];
  };
  pageText?: (pageNumber: number) => string[];
  pageAnnotations?: (pageNumber: number) => Array<{ url?: string; dest?: unknown }>;
  outline?: Array<{ title: string; dest: unknown; items?: unknown[] }>;
  deferRender?: boolean;
  deferGetPages?: number[];
}): MockPdfController {
  const getPageCalls: number[] = [];
  const cleanupCalls: number[] = [];
  const renderCalls: Array<{ pageNumber: number; scale: number; canvas: HTMLCanvasElement }> = [];
  const pendingRenders = new Map<
    number,
    Array<{ deferred: Deferred<void>; cancel: ReturnType<typeof vi.fn> }>
  >();
  const pendingGetPages = new Map<number, Deferred<void>>();
  for (const p of options.deferGetPages ?? []) {
    pendingGetPages.set(p, createDeferred<void>());
  }

  const pdf = {
    numPages: options.numPages,
    getPage: vi.fn(async (pageNumber: number) => {
      getPageCalls.push(pageNumber);
      const gate = pendingGetPages.get(pageNumber);
      if (gate) {
        await gate.promise;
      }
      const dims = options.pageSize?.(pageNumber) ?? { width: 600, height: 800 };
      const texts = options.pageText?.(pageNumber) ?? [`Page ${pageNumber} sample text`];
      const annots = options.pageAnnotations?.(pageNumber) ?? [];

      return {
        pageNumber,
        getViewport: ({ scale }: { scale: number }) =>
          createMockViewport(dims.width, dims.height, scale, {
            rotation: dims.rotation,
            viewBox: dims.viewBox,
          }),
        render: ({ canvas, viewport }: { canvas: HTMLCanvasElement; viewport: PageViewport }) => {
          renderCalls.push({ pageNumber, scale: viewport.scale, canvas });
          if (options.deferRender) {
            const deferred = createDeferred<void>();
            const cancel = vi.fn(() => {
              const err = new Error("Cancelled");
              err.name = "RenderingCancelledException";
              deferred.reject(err);
            });
            const list = pendingRenders.get(pageNumber) ?? [];
            list.push({ deferred, cancel });
            pendingRenders.set(pageNumber, list);
            return { promise: deferred.promise, cancel } as unknown as RenderTask;
          }
          return { promise: Promise.resolve(), cancel: vi.fn() } as unknown as RenderTask;
        },
        streamTextContent: () => ({ items: texts.map((str) => ({ str })) }),
        getAnnotations: async () => annots,
        cleanup: vi.fn(() => {
          cleanupCalls.push(pageNumber);
        }),
      } as unknown as PDFPageProxy;
    }),
    getOutline: vi.fn(async () => options.outline ?? null),
    getDestination: vi.fn(async (name: string) => {
      const m = /^page-(\d+)$/.exec(name);
      return m ? [{ pageIndex: Number(m[1]) - 1 }, { name: "XYZ" }, 0, 700, null] : null;
    }),
    getPageIndex: vi.fn(async (ref: { pageIndex?: number }) => ref.pageIndex ?? 0),
  } as unknown as PDFDocumentProxy;

  const destroySpy = vi.fn(async () => {});
  const opened: OpenedPdfDocument = {
    pdf,
    loadingTask: { destroy: destroySpy } as unknown as OpenedPdfDocument["loadingTask"],
    mode: "range",
    destroy: destroySpy,
  };

  return { opened, getPageCalls, cleanupCalls, renderCalls, pendingRenders, pendingGetPages, destroySpy };
}

describe("buildPdfRowPlan", () => {
  it("pairs odd-even in scrolling 2-column mode and cover+even-odd in paginated 2-column mode", () => {
    expect(buildPdfRowPlan(5, "scrolling", 1)).toEqual([[1], [2], [3], [4], [5]]);
    expect(buildPdfRowPlan(5, "scrolling", 2)).toEqual([[1, 2], [3, 4], [5]]);
    expect(buildPdfRowPlan(5, "paginated", 2)).toEqual([[1], [2, 3], [4, 5]]);
  });
});

describe("PdfViewer", () => {
  let host: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    mockPdfjs.textLayerRenderCalls = [];
    mockPdfjs.textLayerUpdateCalls = [];
    mockPdfjs.annotationRenderCalls = [];
    mockPdfjs.annotationLinkServices = [];
    mockPdfjs.openUrl.mockClear();

    vi.stubGlobal(
      "ResizeObserver",
      class {
        observe() {}
        disconnect() {}
        unobserve() {}
      },
    );
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      cb(0);
      return 1;
    });
    vi.stubGlobal("cancelAnimationFrame", () => {});

    host = document.createElement("div");
    document.body.appendChild(host);
    root = createRoot(host);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    host.remove();
    vi.unstubAllGlobals();
  });

  async function flushAsync() {
    for (let i = 0; i < 8; i++) {
      await act(async () => {
        await Promise.resolve();
      });
    }
  }

  function makeBaseProps(
    openImpl: PdfViewerProps["openPdfDocumentImpl"],
    overrides: Partial<PdfViewerProps> = {},
  ): PdfViewerProps {
    return {
      fileUrl: "quill-file://local?path=/tmp/test.pdf",
      readingMode: "scrolling",
      pageColumns: 1,
      zoom: 100,
      theme: "original",
      onReady: vi.fn(),
      onRelocate: vi.fn(),
      onFitPercentChange: vi.fn(),
      onSelectionContextMenu: vi.fn(),
      onShowAnnotation: vi.fn(),
      onHistoryChange: vi.fn(),
      onLinkJump: vi.fn(),
      onError: vi.fn(),
      openPdfDocumentImpl: openImpl,
      ...overrides,
    };
  }

  it("lazily probes only page 1 and startPage on open and virtualizes scroll mount/teardown with canvas zeroing and page.cleanup()", async () => {
    const mock = createMockPdf({ numPages: 100 });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { zoom: 100 });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    // Must NOT eagerly probe all 100 pages on open
    const initialMounted = host.querySelectorAll('.quill-pdf-page[data-mounted="true"]');
    expect(initialMounted.length).toBeGreaterThan(0);
    expect(initialMounted.length).toBeLessThan(10);
    expect(new Set(mock.getPageCalls).size).toBeLessThan(10);
    expect(props.onReady).toHaveBeenCalledTimes(1);

    // Grab page 1's rendered canvas before scrolling far away
    const page1Slot = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="1"]')!;
    const page1Canvas = page1Slot.querySelector("canvas")!;
    expect(page1Canvas).not.toBeNull();
    expect(page1Canvas.width).toBeGreaterThan(0);

    // Jump to page 60 (well beyond 1.75 viewports from page 1)
    await act(async () => {
      await viewerRef.current!.goTo("pdf:v1:p60");
    });
    await flushAsync();

    // Page 1 must be torn down: canvas zeroed, DOM detached, page.cleanup() invoked
    expect(page1Slot.dataset.mounted).toBeUndefined();
    expect(page1Slot.children.length).toBe(0);
    expect(page1Canvas.width).toBe(0);
    expect(page1Canvas.height).toBe(0);
    expect(mock.cleanupCalls).toContain(1);

    // Page 60 must be mounted and relocated with pdf:v1:p60
    const page60Slot = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="60"]')!;
    expect(page60Slot.dataset.mounted).toBe("true");
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p60",
        pageInfo: { current: 60, total: 100 },
      }),
    );

    // Unmounting destroys the PDF document
    await act(async () => {
      root.unmount();
    });
    expect(mock.destroySpy).toHaveBeenCalledTimes(1);
  });

  it("double-buffers canvas swaps on zoom and updates TextLayer without re-streaming text", async () => {
    const mock = createMockPdf({ numPages: 3, deferRender: true });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { zoom: 100, readingMode: "paginated" });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    // Complete initial page 1 render at 100%
    const initialJob = mock.pendingRenders.get(1)![0];
    const initialCanvas = mock.renderCalls[0].canvas;
    await act(async () => {
      initialJob.deferred.resolve();
    });
    await flushAsync();

    const page1Slot = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="1"]')!;
    expect(page1Slot.querySelector("canvas")).toBe(initialCanvas);
    expect(mockPdfjs.textLayerRenderCalls).toHaveLength(1);

    // Zoom to 200%: previous canvas stays visible until the new staging render resolves (zero white flash)
    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} zoom={200} />);
    });
    await flushAsync();

    expect(page1Slot.querySelector("canvas")).toBe(initialCanvas);
    expect(mockPdfjs.textLayerRenderCalls).toHaveLength(1);
    expect(mockPdfjs.textLayerUpdateCalls.some((c) => c.scale === 2)).toBe(true);

    // Complete zoomed render -> swaps atomically and zeroes previous canvas
    const zoomedJob = mock.pendingRenders.get(1)![1];
    const zoomedCanvas = mock.renderCalls[1].canvas;
    await act(async () => {
      zoomedJob.deferred.resolve();
    });
    await flushAsync();

    expect(page1Slot.querySelector("canvas")).toBe(zoomedCanvas);
    expect(initialCanvas.width).toBe(0);
    expect(initialCanvas.height).toBe(0);
  });

  it("switches scroll/paginated and 1/2 column modes without re-opening the PDF and emits accurate spread ranges", async () => {
    const mock = createMockPdf({ numPages: 100 });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, {
      readingMode: "scrolling",
      pageColumns: 2,
      initialCfi: "pdf:v1:p51",
    });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    expect(openImpl).toHaveBeenCalledTimes(1);
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        pageInfo: { current: 51, total: 100 },
        spreadRange: { start: 51, end: 52 },
      }),
    );

    // Switch to paginated 2-column mode on page 51 -> cover-offset spread is 50–51, no re-open
    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} readingMode="paginated" pageColumns={2} />);
    });
    await flushAsync();

    expect(openImpl).toHaveBeenCalledTimes(1);
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        pageInfo: { current: 51, total: 100 },
        spreadRange: { start: 50, end: 51 },
      }),
    );
  });

  it("encodes cross-page selections as pdf:v1 multi-page range locators, renders highlights on both pages, and opens HighlightToolbar on click", async () => {
    const mock = createMockPdf({
      numPages: 3,
      pageText: (p) =>
        p === 1
          ? ["End of page one sentence"]
          : p === 2
            ? ["Start of page two continuation"]
            : ["Page three"],
    });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { readingMode: "scrolling", pageColumns: 1, zoom: 100 });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    const p1 = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="1"]')!;
    const p2 = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="2"]')!;
    p1.getBoundingClientRect = () =>
      ({ left: 100, top: 12, width: 600, height: 800, right: 700, bottom: 812 }) as DOMRect;
    p2.getBoundingClientRect = () =>
      ({ left: 100, top: 824, width: 600, height: 800, right: 700, bottom: 1624 }) as DOMRect;

    const p1Span = p1.querySelector(".textLayer span")!;
    const p2Span = p2.querySelector(".textLayer span")!;
    const crossRange = document.createRange();
    crossRange.setStart(p1Span.firstChild!, 7);
    crossRange.setEnd(p2Span.firstChild!, 13);

    // Stub Range.prototype.getClientRects for jsdom layout geometry
    const origGetClientRects = Range.prototype.getClientRects;
    Range.prototype.getClientRects = function () {
      if (this.startContainer === p1Span.firstChild || p1.contains(this.startContainer)) {
        return [{ left: 150, top: 750, right: 500, bottom: 766 }] as unknown as DOMRectList;
      }
      if (this.startContainer === p2Span.firstChild || p2.contains(this.startContainer)) {
        return [{ left: 150, top: 844, right: 380, bottom: 860 }] as unknown as DOMRectList;
      }
      return [] as unknown as DOMRectList;
    };

    const selSpy = vi.spyOn(window, "getSelection").mockReturnValue({
      rangeCount: 1,
      isCollapsed: false,
      toString: () => "page one sentence Start of page",
      getRangeAt: () => crossRange,
      removeAllRanges: vi.fn(),
    } as unknown as Selection);

    try {
      const scroller = host.querySelector<HTMLDivElement>('[data-testid="pdf-viewer"]')!;
      await act(async () => {
        scroller.dispatchEvent(
          new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 250, clientY: 850 }),
        );
      });

      expect(props.onSelectionContextMenu).toHaveBeenCalledTimes(1);
      const payload = (props.onSelectionContextMenu as ReturnType<typeof vi.fn>).mock.calls[0][0];
      expect(payload.sectionIndex).toBe(0);
      expect(payload.cfiRange).toBe("pdf:v1:p1-2;r=1:50,46,400,62;2:50,764,280,780");

      // Add the cross-page highlight and confirm SVG rects render on both pages
      await act(async () => {
        await viewerRef.current!.addAnnotation({
          value: payload.cfiRange,
          color: "yellow",
          textContent: payload.text,
        });
      });

      expect(p1.querySelectorAll(".quill-pdf-highlights rect")).toHaveLength(1);
      expect(p2.querySelectorAll(".quill-pdf-highlights rect")).toHaveLength(1);

      // Temporary purple flash overlays on top and removes cleanly without erasing the saved yellow highlight
      await act(async () => {
        await viewerRef.current!.addAnnotation({
          value: payload.cfiRange,
          color: "#c27aff",
          flash: true,
        });
      });
      expect(p1.querySelectorAll(".quill-pdf-highlights g")).toHaveLength(2);
      await act(async () => {
        await viewerRef.current!.deleteAnnotation({ value: payload.cfiRange, flash: true });
      });
      expect(p1.querySelectorAll(".quill-pdf-highlights g")).toHaveLength(1);

      // Click on page 1's highlight rect opens HighlightToolbar (no active selection)
      selSpy.mockReturnValue({
        rangeCount: 0,
        isCollapsed: true,
        toString: () => "",
        removeAllRanges: vi.fn(),
      } as unknown as Selection);
      await act(async () => {
        p1.dispatchEvent(new MouseEvent("click", { bubbles: true, clientX: 200, clientY: 755 }));
      });
      expect(props.onShowAnnotation).toHaveBeenCalledWith(
        expect.objectContaining({
          value: payload.cfiRange,
          sectionIndex: 0,
        }),
      );
    } finally {
      Range.prototype.getClientRects = origGetClientRects;
      selSpy.mockRestore();
    }
  });

  it("renders legacy epubcfi highlights via text-match fallback and handles outline, internal links, history, and safe external links", async () => {
    const mock = createMockPdf({
      numPages: 20,
      pageText: (p) => (p === 1 ? ["We the People of the United States"] : [`Chapter on page ${p}`]),
      pageAnnotations: (p) =>
        p === 1
          ? [
              { dest: "page-10" },
              { url: "https://example.com/docs" },
              { url: "javascript:alert(1)" },
            ]
          : [],
      outline: [{ title: "Chapter 10", dest: "page-10" }],
    });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { readingMode: "paginated", pageColumns: 1, zoom: 100 });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    // Outline mapped into TocChapter[]
    const readyPayload = (props.onReady as ReturnType<typeof vi.fn>).mock.calls[0][0];
    expect(readyPayload.chapters).toHaveLength(1);
    expect(readyPayload.chapters[0].title).toBe("Chapter 10");

    // External link opens safely via openUrl; javascript: link is ignored
    const p1 = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="1"]')!;
    const links = Array.from(p1.querySelectorAll<HTMLAnchorElement>(".annotationLayer a"));
    const httpsLink = links.find((a) => a.href === "https://example.com/docs");
    const jsLink = links.find((a) => a.href.startsWith("javascript:"));
    expect(httpsLink).toBeDefined();
    expect(jsLink).toBeUndefined();
    await act(async () => {
      httpsLink!.click();
    });
    expect(mockPdfjs.openUrl).toHaveBeenCalledWith("https://example.com/docs");

    // Legacy epubcfi highlight renders via text-match fallback
    p1.getBoundingClientRect = () =>
      ({ left: 0, top: 0, width: 600, height: 800, right: 600, bottom: 800 }) as DOMRect;
    const origGetClientRects = Range.prototype.getClientRects;
    Range.prototype.getClientRects = () =>
      [{ left: 40, top: 80, right: 240, bottom: 98 }] as unknown as DOMRectList;
    try {
      await act(async () => {
        await viewerRef.current!.addAnnotation({
          value: "epubcfi(/6/2!/4/2/1:0)",
          color: "green",
          textContent: "People of the United States",
        });
      });
      expect(p1.querySelectorAll(".quill-pdf-highlights rect")).toHaveLength(1);
    } finally {
      Range.prototype.getClientRects = origGetClientRects;
    }

    // Internal link jump emits onLinkJump, updates history, and history.back() returns to page 1
    const internalLink = links.find((a) => a.href.includes("pdf:dest:"));
    expect(internalLink).toBeDefined();
    await act(async () => {
      internalLink!.click();
    });
    await flushAsync();

    expect(props.onLinkJump).toHaveBeenCalledTimes(1);
    expect(viewerRef.current!.history.canGoBack).toBe(true);
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ pageInfo: { current: 10, total: 20 } }),
    );

    await act(async () => {
      viewerRef.current!.history.back();
    });
    await flushAsync();

    expect(viewerRef.current!.history.canGoBack).toBe(false);
    expect(viewerRef.current!.history.canGoForward).toBe(true);
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ pageInfo: { current: 1, total: 20 } }),
    );
  });

  it("suppresses relayout while resize-dragging and performs one relayout when drag ends", async () => {
    const mock = createMockPdf({ numPages: 2 });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { zoom: "fit", readingMode: "paginated" });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    const scroller = host.querySelector<HTMLDivElement>('[data-testid="pdf-viewer"]')!;
    Object.defineProperty(scroller, "clientWidth", { configurable: true, value: 1224 });
    (props.onFitPercentChange as ReturnType<typeof vi.fn>).mockClear();

    // During resize-dragging, relayout() is suppressed
    await act(async () => {
      viewerRef.current!.setResizeDragging(true);
      viewerRef.current!.relayout?.();
    });
    expect(props.onFitPercentChange).not.toHaveBeenCalled();

    // Ending resize-dragging performs one final relayout and updates fitPercent (1200 / 600 = 200%)
    await act(async () => {
      viewerRef.current!.setResizeDragging(false);
    });
    expect(props.onFitPercentChange).toHaveBeenCalledWith(200);
  });

  it("ignores endOfContent and role=img during cross-page selection and does not set .selecting on right-click", async () => {
    const mock = createMockPdf({
      numPages: 2,
      pageText: (p) =>
        p === 1 ? ["First page tail"] : ["Second page lead"],
    });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { readingMode: "scrolling", pageColumns: 1, zoom: 100 });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    const p1 = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="1"]')!;
    const p2 = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="2"]')!;
    p1.getBoundingClientRect = () =>
      ({ left: 100, top: 12, width: 600, height: 800, right: 700, bottom: 812 }) as DOMRect;
    p2.getBoundingClientRect = () =>
      ({ left: 100, top: 824, width: 600, height: 800, right: 700, bottom: 1624 }) as DOMRect;

    const p1Layer = p1.querySelector<HTMLDivElement>(".textLayer")!;
    const p1Span = p1Layer.querySelector("span")!;
    const imgAlt = document.createElement("span");
    imgAlt.setAttribute("role", "img");
    imgAlt.textContent = "Figure alt";
    const endOfContent = p1Layer.querySelector<HTMLDivElement>(".endOfContent")!;
    p1Layer.insertBefore(imgAlt, endOfContent);

    const p2Span = p2.querySelector(".textLayer span")!;
    const crossRange = document.createRange();
    crossRange.setStart(p1Span.firstChild!, 0);
    crossRange.setEnd(p2Span.firstChild!, 11);

    // Right-button mousedown must NOT add .selecting to textLayer
    await act(async () => {
      p1Layer.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, button: 2 }));
    });
    expect(p1Layer.classList.contains("selecting")).toBe(false);

    // Return a full-page box whenever a range is not confined to a selectable Text node
    const origGetClientRects = Range.prototype.getClientRects;
    Range.prototype.getClientRects = function () {
      if (this.startContainer.nodeType !== Node.TEXT_NODE || this.endContainer.nodeType !== Node.TEXT_NODE) {
        return [{ left: 100, top: 12, right: 700, bottom: 812 }] as unknown as DOMRectList;
      }
      if (imgAlt.contains(this.startContainer) || endOfContent.contains(this.startContainer)) {
        return [{ left: 100, top: 12, right: 700, bottom: 812 }] as unknown as DOMRectList;
      }
      if (this.startContainer === p1Span.firstChild) {
        return [{ left: 160, top: 740, right: 360, bottom: 756 }] as unknown as DOMRectList;
      }
      if (this.startContainer === p2Span.firstChild) {
        return [{ left: 160, top: 840, right: 340, bottom: 856 }] as unknown as DOMRectList;
      }
      return [] as unknown as DOMRectList;
    };

    const selSpy = vi.spyOn(window, "getSelection").mockReturnValue({
      rangeCount: 1,
      isCollapsed: false,
      toString: () => "First page tail Second page",
      getRangeAt: () => crossRange,
      removeAllRanges: vi.fn(),
    } as unknown as Selection);

    try {
      const scroller = host.querySelector<HTMLDivElement>('[data-testid="pdf-viewer"]')!;
      await act(async () => {
        scroller.dispatchEvent(
          new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 250, clientY: 850 }),
        );
      });

      const payload = (props.onSelectionContextMenu as ReturnType<typeof vi.fn>).mock.calls[0][0];
      expect(payload.cfiRange).toBe("pdf:v1:p1-2;r=1:60,56,260,72;2:60,768,240,784");
    } finally {
      Range.prototype.getClientRects = origGetClientRects;
      selSpy.mockRestore();
    }
  });

  it("projects jump targets through the target page viewport for rotated and non-zero viewBox mixed-size pages", async () => {
    const mock = createMockPdf({
      numPages: 6,
      pageSize: (p) => {
        if (p === 4) {
          // 90-degree rotated page: raw 600x800 -> display 800x600
          return { width: 600, height: 800, rotation: 90, viewBox: [0, 0, 600, 800] };
        }
        if (p === 5) {
          // Non-zero cropbox origin [50, 100, 650, 900] -> display 600x800
          return { width: 600, height: 800, rotation: 0, viewBox: [50, 100, 650, 900] };
        }
        return { width: 600, height: 800 };
      },
    });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { readingMode: "scrolling", pageColumns: 1, zoom: 100 });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    const scroller = host.querySelector<HTMLDivElement>('[data-testid="pdf-viewer"]')!;
    Object.defineProperty(scroller, "clientHeight", { configurable: true, value: 800 });

    // Jump to unprobed 90-degree rotated page 4 with rect [420, 100, 460, 300]
    // Under rotation=90: convertToViewportPoint(x, y) = [y, x] -> rect top = 420.
    // Rows 1..3 each height 800 + gap 12; row 4 top = 12 + 3 * (800 + 12) = 2448.
    // Target scrollTop = 2448 + 420 - 800/2 = 2468.
    await act(async () => {
      await viewerRef.current!.goTo("pdf:v1:p4;r=4:420,100,460,300");
    });
    await flushAsync();
    expect(scroller.scrollTop).toBe(2468);

    // Jump to unprobed page 5 (viewBox [50, 100, 650, 900]) with XYZ dest at y=750
    // Row 4 real height is now 600 -> row 5 top = 2448 + 600 + 12 = 3060.
    // convertToViewportPoint(50, 750) = [0, 900 - 750] = [0, 150].
    // XYZ dest aligns to top-of-viewport (minus 12px padding): 3060 + 150 - 12 = 3198.
    const destHref = `pdf:dest:${JSON.stringify([{ pageIndex: 4 }, { name: "XYZ" }, 50, 750, null])}`;
    await act(async () => {
      await viewerRef.current!.goTo(destHref);
    });
    await flushAsync();
    expect(scroller.scrollTop).toBe(3198);

    // Firing a scroll event right after the destination jump must keep page 5 active.
    await act(async () => {
      scroller.dispatchEvent(new Event("scroll"));
    });
    await flushAsync();
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ cfi: "pdf:v1:p5", pageInfo: { current: 5, total: 6 } }),
    );
  });

  it("keeps scrolling outline jumps on the target page after scroll settles and emits chapterIndex=-1 on pre-outline cover pages", async () => {
    const mock = createMockPdf({
      numPages: 6,
      outline: [
        { title: "Legislative Branch", dest: [{ pageIndex: 1 }, { name: "XYZ" }, 0, 800, 0] },
        { title: "Judicial Branch", dest: [{ pageIndex: 2 }, { name: "XYZ" }, 0, 800, 0] },
      ],
    });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { readingMode: "scrolling", pageColumns: 1, zoom: 100 });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    const scroller = host.querySelector<HTMLDivElement>('[data-testid="pdf-viewer"]')!;
    Object.defineProperty(scroller, "clientHeight", { configurable: true, value: 800 });

    const readyPayload = (props.onReady as ReturnType<typeof vi.fn>).mock.calls[0][0];
    const judicialHref = readyPayload.chapters[1].targetHref as string;

    // Jump to Judicial Branch (page 3, XYZ top=800 -> offsetFromTop=0) and settle scroll
    await act(async () => {
      await viewerRef.current!.goTo(judicialHref);
      scroller.dispatchEvent(new Event("scroll"));
    });
    await flushAsync();

    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p3",
        pageInfo: { current: 3, total: 6 },
        chapterIndex: 1,
      }),
    );

    // Jump back to page 1 (before first outline entry on page 2) -> chapterIndex must reset to -1
    await act(async () => {
      viewerRef.current!.history.back();
      scroller.dispatchEvent(new Event("scroll"));
    });
    await flushAsync();

    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p1",
        pageInfo: { current: 1, total: 6 },
        chapterIndex: -1,
      }),
    );
  });

  it("retains the requested page when browser scrollHeight clamps a programmatic jump, and resumes tracking on user scroll", async () => {
    const mock = createMockPdf({
      numPages: 6,
      pageSize: () => ({ width: 600, height: 800 }),
      outline: [
        { title: "Chapter 5", dest: [{ pageIndex: 4 }, { name: "XYZ" }, 0, 800, 0] },
        { title: "Appendix", dest: [{ pageIndex: 5 }, { name: "XYZ" }, 0, 800, 0] },
      ],
    });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { readingMode: "scrolling", pageColumns: 1, zoom: 50 });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    // Six 400px-tall rows + 5*12px gaps + 2*12px padding = 2484px scrollHeight in an 800px viewport.
    const scroller = host.querySelector<HTMLDivElement>('[data-testid="pdf-viewer"]')!;
    const maxScrollTop = 2484 - 800; // 1684
    let rawScrollTop = 0;
    Object.defineProperty(scroller, "clientHeight", { configurable: true, value: 800 });
    Object.defineProperty(scroller, "scrollHeight", { configurable: true, value: 2484 });
    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      get: () => rawScrollTop,
      set: (value: number) => {
        rawScrollTop = Math.max(0, Math.min(maxScrollTop, value));
      },
    });

    const readyPayload = (props.onReady as ReturnType<typeof vi.fn>).mock.calls[0][0];
    const appendixHref = readyPayload.chapters[1].targetHref as string;

    // Jump to last chapter (page 6): browser clamps scrollTop to 1684 where activation line (1804) lies in row 5.
    await act(async () => {
      await viewerRef.current!.goTo(appendixHref);
      scroller.dispatchEvent(new Event("scroll"));
    });
    await flushAsync();

    expect(scroller.scrollTop).toBe(maxScrollTop);
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p6",
        pageInfo: { current: 6, total: 6 },
        chapterIndex: 1,
      }),
    );

    // User scrolls upward away from the clamped programmatic position -> normal scroll tracking resumes.
    await act(async () => {
      scroller.scrollTop = 1200;
      scroller.dispatchEvent(new Event("scroll"));
    });
    await flushAsync();

    // line = 1200 + 120 = 1320 -> row 4 covers [1248, 1648]
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p4",
        pageInfo: { current: 4, total: 6 },
        chapterIndex: -1,
      }),
    );
  });

  it("preserves within-page scroll position across unchanged-scale relayout() after an interior quote jump", async () => {
    const mock = createMockPdf({
      numPages: 6,
      pageSize: () => ({ width: 600, height: 800 }),
    });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { readingMode: "scrolling", pageColumns: 1, zoom: 250 });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    const scroller = host.querySelector<HTMLDivElement>('[data-testid="pdf-viewer"]')!;
    Object.defineProperty(scroller, "clientHeight", { configurable: true, value: 800 });

    // Jump to a quote near the bottom of page 3 at 250% zoom (each page height = 2000px).
    // Row 3 top = 12 + 2*(2000 + 12) = 4036; rect top y=100 in PDF -> offsetFromTop = (800-100)*2.5 = 1750.
    // Desired scrollTop = 4036 + 1750 - 400 = 5386.
    await act(async () => {
      await viewerRef.current!.goTo("pdf:v1:p3;r=3:50,80,220,100");
    });
    await flushAsync();

    expect(scroller.scrollTop).toBe(5386);

    // Side panel open/resize triggers relayout() at the same scale; quote must stay in view.
    await act(async () => {
      viewerRef.current!.relayout?.();
      scroller.dispatchEvent(new Event("scroll"));
    });
    await flushAsync();

    expect(scroller.scrollTop).toBeCloseTo(5386, 1);
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ cfi: "pdf:v1:p3", pageInfo: { current: 3, total: 6 } }),
    );
  });

  it("recomputes fit-width scale when turning to a wider landscape page in paginated mode", async () => {
    const mock = createMockPdf({
      numPages: 2,
      pageSize: (p) => (p === 1 ? { width: 600, height: 800 } : { width: 1200, height: 800 }),
    });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { readingMode: "paginated", pageColumns: 1, zoom: "fit" });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    const scroller = host.querySelector<HTMLDivElement>('[data-testid="pdf-viewer"]')!;
    Object.defineProperty(scroller, "clientWidth", { configurable: true, value: 1224 });
    await act(async () => {
      viewerRef.current!.relayout?.();
    });
    // Page 1 (600px wide) fits 1200px inner width -> 200%
    expect(props.onFitPercentChange).toHaveBeenLastCalledWith(200);

    // Turn to landscape page 2 (1200px wide) -> fit-width halves to 100%, slot fits container width
    await act(async () => {
      await viewerRef.current!.next();
    });
    await flushAsync();

    expect(props.onFitPercentChange).toHaveBeenLastCalledWith(100);
    const p2Slot = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="2"]')!;
    expect(p2Slot.style.width).toBe("1200px");
  });

  it("keeps flash overlays isolated from saved highlights across duplicate flash deletions and recoloring", async () => {
    const mock = createMockPdf({ numPages: 2 });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { readingMode: "paginated", pageColumns: 1, zoom: 100 });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    const p1 = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="1"]')!;
    const cfi = "pdf:v1:p1;r=1:50,700,300,720";

    // Add saved yellow highlight
    await act(async () => {
      await viewerRef.current!.addAnnotation({ value: cfi, color: "yellow", textContent: "Sample" });
    });
    expect(p1.querySelectorAll(".quill-pdf-highlights g")).toHaveLength(1);

    // Trigger flash, then delete flash twice (simulating overlapping/duplicate expiry)
    await act(async () => {
      await viewerRef.current!.addAnnotation({ value: cfi, color: "#c27aff", flash: true });
      await viewerRef.current!.deleteAnnotation({ value: cfi, flash: true });
      await viewerRef.current!.deleteAnnotation({ value: cfi, flash: true });
    });
    // Saved highlight MUST survive duplicate flash deletion
    expect(p1.querySelectorAll(".quill-pdf-highlights g")).toHaveLength(1);

    // While a flash is active, recolor saved highlight from yellow -> green, then expire flash
    await act(async () => {
      await viewerRef.current!.addAnnotation({ value: cfi, color: "#c27aff", flash: true });
      await viewerRef.current!.deleteAnnotation({ value: cfi });
      await viewerRef.current!.addAnnotation({ value: cfi, color: "green", textContent: "Sample" });
    });
    expect(p1.querySelectorAll(".quill-pdf-highlights g")).toHaveLength(2);

    await act(async () => {
      await viewerRef.current!.deleteAnnotation({ value: cfi, flash: true });
    });
    const remaining = p1.querySelectorAll(".quill-pdf-highlights g");
    expect(remaining).toHaveLength(1);
    expect(remaining[0].getAttribute("fill")).not.toBe("#c27aff");
  });

  it("tears down and calls onError once on a post-open range transport failure", async () => {
    const mock = createMockPdf({ numPages: 10 });
    let capturedOnRuntimeError: ((err: Error) => void) | undefined;
    const openImpl = vi.fn(async (_url, opts) => {
      capturedOnRuntimeError = opts?.onRuntimeError;
      return mock.opened;
    });
    const props = makeBaseProps(openImpl, { readingMode: "scrolling", pageColumns: 1, zoom: 100 });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    expect(props.onReady).toHaveBeenCalledTimes(1);
    expect(capturedOnRuntimeError).toBeDefined();

    await act(async () => {
      capturedOnRuntimeError!(new Error("500 range read failure"));
      capturedOnRuntimeError!(new Error("duplicate failure"));
    });

    expect(props.onError).toHaveBeenCalledTimes(1);
    expect(mock.destroySpy).toHaveBeenCalledTimes(1);
    expect(host.querySelectorAll('.quill-pdf-page[data-mounted="true"]')).toHaveLength(0);
  });

  it("ignores superseded async goTo probes and preserves navigation order, history, and consecutive next() steps", async () => {
    const mock = createMockPdf({
      numPages: 6,
      deferGetPages: [2, 3],
    });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, { readingMode: "paginated", pageColumns: 1, zoom: "fit" });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    // 1. Out-of-order goTo: start goTo(p3) (deferred), await goTo(p4), then resolve page 3.
    let staleGoToPromise!: Promise<boolean | void>;
    let newerGoToResult: boolean | void = undefined;
    await act(async () => {
      staleGoToPromise = viewerRef.current!.goTo("pdf:v1:p3");
      newerGoToResult = await viewerRef.current!.goTo("pdf:v1:p4");
    });
    await flushAsync();

    expect(newerGoToResult).toBe(true);
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ cfi: "pdf:v1:p4", pageInfo: { current: 4, total: 6 } }),
    );

    // Resolve deferred page 3 -> superseded navigation must return false and not overwrite page 4 or history.
    let staleGoToResult: boolean | void = undefined;
    await act(async () => {
      mock.pendingGetPages.get(3)!.resolve();
      staleGoToResult = await staleGoToPromise;
    });
    await flushAsync();

    expect(staleGoToResult).toBe(false);
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ cfi: "pdf:v1:p4", pageInfo: { current: 4, total: 6 } }),
    );

    // History should contain [1, 4] only: going back lands directly on page 1.
    await act(async () => {
      viewerRef.current!.history.back();
    });
    await flushAsync();
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ cfi: "pdf:v1:p1", pageInfo: { current: 1, total: 6 } }),
    );
    expect(viewerRef.current!.history.canGoBack).toBe(false);

    // 2. Consecutive next() presses while page 2 is deferred must advance to page 3 (not calculate page 2 twice).
    let next1!: Promise<void>;
    let next2!: Promise<void>;
    await act(async () => {
      next1 = viewerRef.current!.next();
      next2 = viewerRef.current!.next();
      await next2;
    });
    await flushAsync();

    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ cfi: "pdf:v1:p3", pageInfo: { current: 3, total: 6 } }),
    );

    // Resolving deferred page 2 afterward must NOT revert from page 3 back to page 2.
    await act(async () => {
      mock.pendingGetPages.get(2)!.resolve();
      await next1;
    });
    await flushAsync();

    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ cfi: "pdf:v1:p3", pageInfo: { current: 3, total: 6 } }),
    );
  });

  it("drops in-flight navigation probes when switching to a different PDF document", async () => {
    const docA = createMockPdf({ numPages: 5, deferGetPages: [3] });
    const docB = createMockPdf({ numPages: 8 });
    const openImpl = vi.fn(async (url: string) =>
      url.includes("book-a") ? docA.opened : docB.opened,
    );
    const props = makeBaseProps(openImpl, {
      fileUrl: "quill-file://local?path=/tmp/book-a.pdf",
      readingMode: "paginated",
      pageColumns: 1,
      zoom: "fit",
    });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    let staleJump!: Promise<boolean | void>;
    await act(async () => {
      staleJump = viewerRef.current!.goTo("pdf:v1:p3");
    });

    // Switch to Book B while Book A's page 3 probe is still pending
    await act(async () => {
      root.render(
        <PdfViewer
          ref={viewerRef}
          {...props}
          fileUrl="quill-file://local?path=/tmp/book-b.pdf"
        />,
      );
    });
    await flushAsync();

    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ cfi: "pdf:v1:p1", pageInfo: { current: 1, total: 8 } }),
    );

    let staleResult: boolean | void = undefined;
    await act(async () => {
      docA.pendingGetPages.get(3)!.resolve();
      staleResult = await staleJump;
    });
    await flushAsync();

    expect(staleResult).toBe(false);
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({ cfi: "pdf:v1:p1", pageInfo: { current: 1, total: 8 } }),
    );
    expect(viewerRef.current!.history.canGoBack).toBe(false);
  });

  it("applies canvas-scoped Sepia/Gray tints without re-rendering, double-buffers Dark mode transforms, and switches highlight palettes", async () => {
    const darkSpy = vi
      .spyOn(pdfThemeModule, "applyImageSafeDarkTransform")
      .mockReturnValue(true);
    const mock = createMockPdf({ numPages: 2, deferRender: true });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, {
      zoom: 100,
      readingMode: "paginated",
      theme: "original",
      adaptPdfColors: true,
    });
    const viewerRef = createRef<ReaderViewerHandle>();

    try {
      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} />);
      });
      await flushAsync();

      const initialJob = mock.pendingRenders.get(1)![0];
      const initialCanvas = mock.renderCalls[0].canvas;
      await act(async () => {
        initialJob.deferred.resolve();
      });
      await flushAsync();

      const viewerEl = host.querySelector<HTMLDivElement>('[data-testid="pdf-viewer"]')!;
      const page1Slot = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="1"]')!;
      expect(viewerEl.dataset.pdfTheme).toBe("original");
      expect(viewerEl.style.getPropertyValue("--pdf-gutter-bg")).toBe("#EFEBF7");
      expect(page1Slot.dataset.pdfPageTheme).toBe("original");
      expect(page1Slot.dataset.pdfPageDark).toBe("false");
      expect(page1Slot.dataset.pdfTint).toBeUndefined();
      expect(page1Slot.style.getPropertyValue("--pdf-page-bg")).toBe("#FFFFFF");
      expect(mock.renderCalls).toHaveLength(1);
      expect(darkSpy).not.toHaveBeenCalled();

      // Add a highlight on page 1 -> light multiply palette
      await act(async () => {
        await viewerRef.current!.addAnnotation({
          value: "pdf:v1:p1;r=1:40,700,240,720",
          color: "yellow",
        });
      });
      const getHighlightGroup = () => page1Slot.querySelector<SVGGElement>(".quill-pdf-highlights g")!;
      expect(getHighlightGroup().getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.yellow);
      expect(getHighlightGroup().getAttribute("opacity")).toBe("0.7");
      expect(getHighlightGroup().style.mixBlendMode).toBe("multiply");

      // Original -> Sepia -> Gray -> Sepia(adapt=false) -> Sepia(adapt=true) are instant per-page tints with ZERO canvas re-renders
      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} theme="paper" adaptPdfColors />);
      });
      await flushAsync();
      expect(viewerEl.dataset.pdfTheme).toBe("paper");
      expect(viewerEl.style.getPropertyValue("--pdf-gutter-bg")).toBe("#EAE0CC");
      expect(page1Slot.dataset.pdfPageTheme).toBe("paper");
      expect(page1Slot.dataset.pdfPageDark).toBe("false");
      expect(page1Slot.dataset.pdfTint).toBe("paper");
      expect(page1Slot.style.getPropertyValue("--pdf-canvas-tint")).toBe("#F4ECD8");
      expect(mock.renderCalls).toHaveLength(1);

      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} theme="quiet" adaptPdfColors />);
      });
      await flushAsync();
      expect(page1Slot.dataset.pdfTint).toBe("quiet");
      expect(page1Slot.style.getPropertyValue("--pdf-canvas-tint")).toBe("#E4E4E8");
      expect(mock.renderCalls).toHaveLength(1);

      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} theme="paper" adaptPdfColors={false} />);
      });
      await flushAsync();
      expect(viewerEl.dataset.pdfTheme).toBe("paper");
      expect(viewerEl.style.getPropertyValue("--pdf-gutter-bg")).toBe("#EAE0CC");
      expect(page1Slot.dataset.pdfPageTheme).toBe("original");
      expect(page1Slot.dataset.pdfTint).toBeUndefined();
      expect(page1Slot.style.getPropertyValue("--pdf-page-bg")).toBe("#FFFFFF");
      expect(mock.renderCalls).toHaveLength(1);

      // Return to adapted Sepia before crossing into Dark
      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} theme="paper" adaptPdfColors />);
      });
      await flushAsync();
      expect(page1Slot.dataset.pdfTint).toBe("paper");
      expect(mock.renderCalls).toHaveLength(1);

      // Adapted Sepia -> Dark (deferred): gutter turns #0F0E0D immediately, while the active page
      // KEEPS its Sepia tint, light selection/surface, and multiply highlights until the Dark canvas swaps in.
      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} theme="dark" adaptPdfColors />);
      });
      await flushAsync();
      expect(viewerEl.dataset.pdfTheme).toBe("dark");
      expect(viewerEl.style.getPropertyValue("--pdf-gutter-bg")).toBe("#0F0E0D");
      expect(page1Slot.querySelector("canvas")).toBe(initialCanvas);
      expect(page1Slot.dataset.pdfPageTheme).toBe("paper");
      expect(page1Slot.dataset.pdfPageDark).toBe("false");
      expect(page1Slot.dataset.pdfTint).toBe("paper");
      expect(page1Slot.style.getPropertyValue("--pdf-canvas-tint")).toBe("#F4ECD8");
      expect(getHighlightGroup().getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.yellow);
      expect(getHighlightGroup().getAttribute("opacity")).toBe("0.7");
      expect(getHighlightGroup().style.mixBlendMode).toBe("multiply");
      expect(mock.renderCalls).toHaveLength(2);

      // Complete Dark staging render -> runs applyImageSafeDarkTransform, swaps atomically, and commits dark surface + screen highlights
      const darkJob = mock.pendingRenders.get(1)![1];
      const darkCanvas = mock.renderCalls[1].canvas;
      await act(async () => {
        darkJob.deferred.resolve();
      });
      await flushAsync();
      expect(darkSpy).toHaveBeenCalledTimes(1);
      expect(darkSpy).toHaveBeenCalledWith(darkCanvas, null);
      expect(page1Slot.querySelector("canvas")).toBe(darkCanvas);
      expect(page1Slot.dataset.pdfPageTheme).toBe("dark");
      expect(page1Slot.dataset.pdfPageDark).toBe("true");
      expect(page1Slot.dataset.pdfTint).toBeUndefined();
      expect(page1Slot.style.getPropertyValue("--pdf-page-bg")).toBe("#1A1816");
      expect(getHighlightGroup().getAttribute("fill")).toBe(DARK_HIGHLIGHT_COLOR_MAP.yellow);
      expect(getHighlightGroup().getAttribute("opacity")).toBe("0.42");
      expect(getHighlightGroup().style.mixBlendMode).toBe("screen");
      expect(initialCanvas.width).toBe(0);
      expect(initialCanvas.height).toBe(0);

      // Toggle Adapt OFF in Dark mode (deferred): keeps dark surface & screen highlights while light canvas renders
      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} theme="dark" adaptPdfColors={false} />);
      });
      await flushAsync();
      expect(viewerEl.dataset.pdfTheme).toBe("dark");
      expect(viewerEl.style.getPropertyValue("--pdf-gutter-bg")).toBe("#0F0E0D");
      expect(page1Slot.querySelector("canvas")).toBe(darkCanvas);
      expect(page1Slot.dataset.pdfPageDark).toBe("true");
      expect(getHighlightGroup().style.mixBlendMode).toBe("screen");
      expect(mock.renderCalls).toHaveLength(3);

      // Swap light bitmap in -> commits untouched white surface and light multiply highlights atomically
      const lightReturnJob = mock.pendingRenders.get(1)![2];
      const lightReturnCanvas = mock.renderCalls[2].canvas;
      await act(async () => {
        lightReturnJob.deferred.resolve();
      });
      await flushAsync();
      expect(darkSpy).toHaveBeenCalledTimes(1);
      expect(page1Slot.querySelector("canvas")).toBe(lightReturnCanvas);
      expect(page1Slot.dataset.pdfPageTheme).toBe("original");
      expect(page1Slot.dataset.pdfPageDark).toBe("false");
      expect(page1Slot.style.getPropertyValue("--pdf-page-bg")).toBe("#FFFFFF");
      expect(getHighlightGroup().getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.yellow);
      expect(getHighlightGroup().getAttribute("opacity")).toBe("0.7");
      expect(getHighlightGroup().style.mixBlendMode).toBe("multiply");
      expect(darkCanvas.width).toBe(0);

      // Rapid Light -> Dark -> Light before Dark finishes cancels the pending Dark render and keeps the active light canvas
      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} theme="dark" adaptPdfColors />);
      });
      await flushAsync();
      expect(mock.renderCalls).toHaveLength(4);
      const cancelledDarkJob = mock.pendingRenders.get(1)![3];
      const cancelledDarkCanvas = mock.renderCalls[3].canvas;

      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} theme="original" adaptPdfColors />);
      });
      await flushAsync();
      expect(cancelledDarkJob.cancel).toHaveBeenCalledTimes(1);
      expect(cancelledDarkCanvas.width).toBe(0);
      expect(page1Slot.querySelector("canvas")).toBe(lightReturnCanvas);
      expect(mock.renderCalls).toHaveLength(4);
    } finally {
      darkSpy.mockRestore();
    }
  });

  it("falls back to readable light surface and multiply highlights when applyImageSafeDarkTransform returns false", async () => {
    const darkSpy = vi
      .spyOn(pdfThemeModule, "applyImageSafeDarkTransform")
      .mockReturnValue(false);
    const mock = createMockPdf({ numPages: 1, deferRender: true });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, {
      zoom: 100,
      readingMode: "paginated",
      theme: "paper",
      adaptPdfColors: true,
    });
    const viewerRef = createRef<ReaderViewerHandle>();

    try {
      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} />);
      });
      await flushAsync();

      await act(async () => {
        mock.pendingRenders.get(1)![0].deferred.resolve();
      });
      await flushAsync();

      await act(async () => {
        await viewerRef.current!.addAnnotation({
          value: "pdf:v1:p1;r=1:40,700,240,720",
          color: "yellow",
        });
      });

      const page1Slot = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="1"]')!;
      const getHighlightGroup = () => page1Slot.querySelector<SVGGElement>(".quill-pdf-highlights g")!;

      // Switch adapted Sepia -> Dark, where dark pixel transform fails (returns false)
      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} theme="dark" adaptPdfColors />);
      });
      await flushAsync();
      expect(mock.renderCalls).toHaveLength(2);

      await act(async () => {
        mock.pendingRenders.get(1)![1].deferred.resolve();
      });
      await flushAsync();

      expect(darkSpy).toHaveBeenCalledTimes(1);
      // Installed white bitmap stays on a readable light surface with multiply highlights (never screen-on-white)
      expect(page1Slot.dataset.pdfPageTheme).toBe("original");
      expect(page1Slot.dataset.pdfPageDark).toBe("false");
      expect(page1Slot.dataset.pdfTint).toBeUndefined();
      expect(page1Slot.style.getPropertyValue("--pdf-page-bg")).toBe("#FFFFFF");
      expect(getHighlightGroup().getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.yellow);
      expect(getHighlightGroup().getAttribute("opacity")).toBe("0.7");
      expect(getHighlightGroup().style.mixBlendMode).toBe("multiply");

      // Switching back to Sepia reuses the fallback light canvas without re-rendering
      await act(async () => {
        root.render(<PdfViewer ref={viewerRef} {...props} theme="paper" adaptPdfColors />);
      });
      await flushAsync();
      expect(page1Slot.dataset.pdfTint).toBe("paper");
      expect(mock.renderCalls).toHaveLength(2);
    } finally {
      darkSpy.mockRestore();
    }
  });

  it("marks initial open and layout rebuilds as isInitialLayout while leaving deliberate navigation unmarked", async () => {
    const mock = createMockPdf({ numPages: 10 });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, {
      initialCfi: null,
      initialProgress: 100,
      readingMode: "paginated",
    });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    // Opening an unopened Finished PDF (NULL CFI, 100% progress) lands on page 10 as initial layout.
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p10",
        fraction: 1,
        pageInfo: { current: 10, total: 10 },
        isInitialLayout: true,
      }),
    );

    // Changing readingMode triggers a layout rebuild, still marked as initial/layout.
    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} readingMode="scrolling" />);
    });
    await flushAsync();
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p10",
        isInitialLayout: true,
      }),
    );

    // Deliberate navigation (e.g. stepping back to page 9 or jumping to page 1) omits isInitialLayout.
    await act(async () => {
      await viewerRef.current!.prev();
    });
    await flushAsync();
    const relocateCalls = vi.mocked(props.onRelocate).mock.calls;
    const lastCall = relocateCalls[relocateCalls.length - 1]?.[0];
    expect(lastCall).toEqual(
      expect.objectContaining({
        cfi: "pdf:v1:p9",
        pageInfo: { current: 9, total: 10 },
      }),
    );
    expect(lastCall?.isInitialLayout).toBeUndefined();
  });

  it("resumes iOS pdf:page positions without echo, renders/clicks/recolors/deletes iOS pdf:page highlight overlays under raw identity, and navigates cleanly", async () => {
    const mock = createMockPdf({ numPages: 20, pageSize: () => ({ width: 600, height: 800 }) });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, {
      initialCfi: "pdf:page:12",
      initialProgress: 58,
      readingMode: "paginated",
      zoom: 100,
    });
    const viewerRef = createRef<ReaderViewerHandle>();
    const phoneHighlight = "pdf:page:12:10.0,20.0,100.0,20.0";

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    // Resumes on page 12 with isInitialLayout: true (no echo revision on initial open)
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p12",
        pageInfo: { current: 12, total: 20 },
        isInitialLayout: true,
      }),
    );

    // Add iOS phone highlight -> renders SVG rect on page 12 converted from [10,20,w=100,h=20] to [10,20,110,40]
    await act(async () => {
      await viewerRef.current!.addAnnotation({
        value: phoneHighlight,
        color: "yellow",
        textContent: "Phone highlight text",
      });
    });

    const page12Slot = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="12"]')!;
    const rectEl = page12Slot.querySelector<SVGRectElement>(".quill-pdf-highlights g rect")!;
    const groupEl = page12Slot.querySelector<SVGGElement>(".quill-pdf-highlights g")!;
    expect(rectEl).not.toBeNull();
    expect(groupEl.dataset.annotationValue).toBe(phoneHighlight);
    expect(Number(rectEl.getAttribute("x"))).toBeCloseTo(10, 1);
    expect(Number(rectEl.getAttribute("y"))).toBeCloseTo(759, 1); // (800 - 40) - 1px pad
    expect(Number(rectEl.getAttribute("width"))).toBeCloseTo(100, 1);
    expect(Number(rectEl.getAttribute("height"))).toBeCloseTo(22, 1); // 20 + 2px pad
    expect(groupEl.getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.yellow);

    // Clicking the rendered overlay preserves exact raw phone locator value
    page12Slot.getBoundingClientRect = () =>
      ({
        left: 0,
        top: 0,
        right: 600,
        bottom: 800,
        width: 600,
        height: 800,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      }) as DOMRect;
    await act(async () => {
      page12Slot.dispatchEvent(
        new MouseEvent("click", { bubbles: true, clientX: 50, clientY: 770 }),
      );
    });
    expect(props.onShowAnnotation).toHaveBeenCalledWith(
      expect.objectContaining({
        value: phoneHighlight,
        sectionIndex: 11,
      }),
    );

    // Recoloring replaces the overlay in place under the raw locator identity
    await act(async () => {
      await viewerRef.current!.deleteAnnotation({ value: phoneHighlight });
      await viewerRef.current!.addAnnotation({
        value: phoneHighlight,
        color: "green",
        textContent: "Phone highlight text",
      });
    });
    const greenGroup = page12Slot.querySelector<SVGGElement>(".quill-pdf-highlights g")!;
    expect(greenGroup.getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.green);

    // Deleting removes the overlay cleanly
    await act(async () => {
      await viewerRef.current!.deleteAnnotation({ value: phoneHighlight });
    });
    expect(page12Slot.querySelector(".quill-pdf-highlights g")).toBeNull();

    // Same-page goTo to a phone highlight stays marked isInitialLayout: true (no needless rewrite)
    await act(async () => {
      const ok = await viewerRef.current!.goTo(phoneHighlight);
      expect(ok).toBe(true);
    });
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p12",
        pageInfo: { current: 12, total: 20 },
        isInitialLayout: true,
      }),
    );

    // Malformed iOS locator returns false without relocating
    const callsBeforeBad = vi.mocked(props.onRelocate).mock.calls.length;
    await act(async () => {
      const ok = await viewerRef.current!.goTo("pdf:page:12:10,20,0,20");
      expect(ok).toBe(false);
    });
    expect(vi.mocked(props.onRelocate).mock.calls.length).toBe(callsBeforeBad);

    // Deliberate cross-page goTo to an iOS pdf:page locator navigates and writes desktop pdf:v1:p5
    await act(async () => {
      const ok = await viewerRef.current!.goTo("pdf:page:5");
      expect(ok).toBe(true);
    });
    const relocateCalls = vi.mocked(props.onRelocate).mock.calls;
    const lastCall = relocateCalls[relocateCalls.length - 1]?.[0];
    expect(lastCall).toEqual(
      expect.objectContaining({
        cfi: "pdf:v1:p5",
        pageInfo: { current: 5, total: 20 },
      }),
    );
    expect(lastCall?.isInitialLayout).toBeUndefined();
  });

  it("skips clamped boundary prev/next steps without emitting a writable relocation or cancelling a pending boundary step, then allows a real turn", async () => {
    const mock = createMockPdf({
      numPages: 3,
      pageSize: () => ({ width: 600, height: 800 }),
      deferGetPages: [3],
    });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, {
      initialCfi: "pdf:page:1",
      initialProgress: 100,
      readingMode: "paginated",
      zoom: "fit",
    });
    const viewerRef = createRef<ReaderViewerHandle>();

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    // Initial open on page 1 is marked isInitialLayout: true.
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p1",
        pageInfo: { current: 1, total: 3 },
        isInitialLayout: true,
      }),
    );

    // Clamped prev() at page 1 must emit ZERO relocations (no phantom rewrite of pdf:page:1).
    vi.mocked(props.onRelocate).mockClear();
    await act(async () => {
      await viewerRef.current!.prev();
    });
    await flushAsync();
    expect(props.onRelocate).not.toHaveBeenCalled();

    const lastRelocatePayload = () => {
      const calls = vi.mocked(props.onRelocate).mock.calls;
      return calls[calls.length - 1]?.[0];
    };

    // Real next() from page 1 -> page 2 succeeds as a normal writable turn.
    await act(async () => {
      await viewerRef.current!.next();
    });
    await flushAsync();
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p2",
        pageInfo: { current: 2, total: 3 },
      }),
    );
    expect(lastRelocatePayload()?.isInitialLayout).toBeUndefined();

    // Start a real next() to the last boundary (page 3, deferred probe), then press next() again
    // while in flight: the clamped extra next() must NOT cancel the pending step to page 3!
    vi.mocked(props.onRelocate).mockClear();
    let stepTo3!: Promise<void>;
    await act(async () => {
      stepTo3 = viewerRef.current!.next();
      await viewerRef.current!.next();
    });
    expect(props.onRelocate).not.toHaveBeenCalled();

    await act(async () => {
      mock.pendingGetPages.get(3)!.resolve();
      await stepTo3;
    });
    await flushAsync();
    expect(props.onRelocate).toHaveBeenCalledTimes(1);
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p3",
        pageInfo: { current: 3, total: 3 },
      }),
    );
    expect(lastRelocatePayload()?.isInitialLayout).toBeUndefined();

    // Clamped next() on the last page (page 3) emits ZERO relocations.
    vi.mocked(props.onRelocate).mockClear();
    await act(async () => {
      await viewerRef.current!.next();
    });
    await flushAsync();
    expect(props.onRelocate).not.toHaveBeenCalled();

    // Real prev() back from page 3 -> page 2 still emits a normal writable turn.
    await act(async () => {
      await viewerRef.current!.prev();
    });
    await flushAsync();
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p2",
        pageInfo: { current: 2, total: 3 },
      }),
    );
    expect(lastRelocatePayload()?.isInitialLayout).toBeUndefined();
  });

  it("renders phone rect, desktop rect, and multi-page PDF ranges on both pages with identical geometry, preserves raw identity on click/recolor, and supports PDF bookmark jumps plus final real turn", async () => {
    const mock = createMockPdf({ numPages: 15, pageSize: () => ({ width: 600, height: 800 }) });
    const openImpl = vi.fn(async () => mock.opened);
    const props = makeBaseProps(openImpl, {
      initialCfi: "pdf:page:12",
      initialProgress: 80,
      readingMode: "scrolling",
      pageColumns: 1,
      zoom: 100,
    });
    const viewerRef = createRef<ReaderViewerHandle>();
    const phoneRect = "pdf:page:12:10.0,20.0,100.0,20.0";
    const desktopRect = "pdf:v1:p12;r=12:10,20,110,40";
    const multiPage = "pdf:v1:p12-13;r=12:10,20,110,40|12,4,100,16;13:30,680,66,702";

    await act(async () => {
      root.render(<PdfViewer ref={viewerRef} {...props} />);
    });
    await flushAsync();

    // Resumes at page 12 with isInitialLayout: true (zero echo).
    expect(props.onRelocate).toHaveBeenLastCalledWith(
      expect.objectContaining({
        cfi: "pdf:v1:p12",
        pageInfo: { current: 12, total: 15 },
        isInitialLayout: true,
      }),
    );

    await act(async () => {
      await viewerRef.current!.addAnnotation({
        value: phoneRect,
        color: "yellow",
        textContent: "Phone rect",
      });
      await viewerRef.current!.addAnnotation({
        value: desktopRect,
        color: "blue",
        textContent: "Desktop rect",
      });
      await viewerRef.current!.addAnnotation({
        value: multiPage,
        color: "pink",
        textContent: "Multi-page selection",
      });
    });

    const page12 = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="12"]')!;
    const page13 = host.querySelector<HTMLDivElement>('.quill-pdf-page[data-page-number="13"]')!;
    expect(page12).not.toBeNull();
    expect(page13).not.toBeNull();

    const p12Groups = Array.from(page12.querySelectorAll<SVGGElement>(".quill-pdf-highlights g"));
    const phoneGroup = p12Groups.find((g) => g.dataset.annotationValue === phoneRect)!;
    const desktopGroup = p12Groups.find((g) => g.dataset.annotationValue === desktopRect)!;
    const multiP12Group = p12Groups.find((g) => g.dataset.annotationValue === multiPage)!;
    const multiP13Group = Array.from(
      page13.querySelectorAll<SVGGElement>(".quill-pdf-highlights g"),
    ).find((g) => g.dataset.annotationValue === multiPage)!;

    expect(phoneGroup).toBeDefined();
    expect(desktopGroup).toBeDefined();
    expect(multiP12Group).toBeDefined();
    expect(multiP13Group).toBeDefined();

    // Phone [10,20,w=100,h=20] and Desktop [10,20,110,40] produce identical SVG rects on page 12.
    const phoneSvgRect = phoneGroup.querySelector<SVGRectElement>("rect")!;
    const desktopSvgRect = desktopGroup.querySelector<SVGRectElement>("rect")!;
    for (const attr of ["x", "y", "width", "height"]) {
      expect(Number(phoneSvgRect.getAttribute(attr))).toBeCloseTo(
        Number(desktopSvgRect.getAttribute(attr)),
        2,
      );
    }

    // Multi-page highlight renders 2 rects on page 12 and 1 rect on page 13.
    expect(multiP12Group.querySelectorAll("rect")).toHaveLength(2);
    expect(multiP13Group.querySelectorAll("rect")).toHaveLength(1);

    // Clicking the page-13 segment of the multi-page highlight emits exact raw multi-page locator.
    page13.getBoundingClientRect = () =>
      ({
        left: 0,
        top: 0,
        right: 600,
        bottom: 800,
        width: 600,
        height: 800,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      }) as DOMRect;
    // Page 13 rect [30,680,66,702] -> viewport y = 800 - 702 = 98..120, x = 30..66.
    await act(async () => {
      page13.dispatchEvent(
        new MouseEvent("click", { bubbles: true, clientX: 45, clientY: 110 }),
      );
    });
    expect(props.onShowAnnotation).toHaveBeenCalledWith(
      expect.objectContaining({
        value: multiPage,
        sectionIndex: 12,
      }),
    );

    // Recoloring the multi-page highlight updates overlays on BOTH page 12 and page 13 under raw identity.
    await act(async () => {
      await viewerRef.current!.deleteAnnotation({ value: multiPage });
      await viewerRef.current!.addAnnotation({
        value: multiPage,
        color: "purple",
        textContent: "Multi-page selection",
      });
    });
    const recoloredP12 = Array.from(
      page12.querySelectorAll<SVGGElement>(".quill-pdf-highlights g"),
    ).find((g) => g.dataset.annotationValue === multiPage)!;
    const recoloredP13 = Array.from(
      page13.querySelectorAll<SVGGElement>(".quill-pdf-highlights g"),
    ).find((g) => g.dataset.annotationValue === multiPage)!;
    expect(recoloredP12.getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.purple);
    expect(recoloredP13.getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.purple);

    // Same-page PDF bookmark jumps (`pdf:page:12` and `pdf:v1:p12`) keep isInitialLayout: true.
    for (const bm of ["pdf:page:12", "pdf:v1:p12"]) {
      await act(async () => {
        expect(await viewerRef.current!.goTo(bm)).toBe(true);
      });
      expect(props.onRelocate).toHaveBeenLastCalledWith(
        expect.objectContaining({
          cfi: "pdf:v1:p12",
          pageInfo: { current: 12, total: 15 },
          isInitialLayout: true,
        }),
      );
    }

    // Final real turn to page 13 emits desktop `pdf:v1:p13` with isInitialLayout omitted.
    await act(async () => {
      await viewerRef.current!.next();
    });
    await flushAsync();
    const calls = vi.mocked(props.onRelocate).mock.calls;
    const finalPayload = calls[calls.length - 1]?.[0];
    expect(finalPayload).toEqual(
      expect.objectContaining({
        cfi: "pdf:v1:p13",
        pageInfo: { current: 13, total: 15 },
      }),
    );
    expect(finalPayload?.isInitialLayout).toBeUndefined();
  });
});
