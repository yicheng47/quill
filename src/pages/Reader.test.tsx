/** @vitest-environment jsdom */

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { act, forwardRef, useEffect, useImperativeHandle } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../i18n";
import { createPdfSavedItemPageResolver } from "../utils/savedItemPages";
import type { PdfViewerProps } from "../reader/pdf/PdfViewer";
import type { ReaderViewerHandle } from "../reader/types";

const testState = vi.hoisted(() => ({
  initialReaderTheme: "original",
  windowLabel: "reader-book-1",
  setWindowBackgroundColor: vi.fn<(color: string) => Promise<void>>(() => Promise.resolve()),
  emitTo: vi.fn<(windowLabel: string, event: string, payload?: unknown) => Promise<void>>(() => Promise.resolve()),
  focusWindow: vi.fn<(label: string) => Promise<boolean>>(() => Promise.resolve(true)),
  getBook: vi.fn(),
  updateBookStatus: vi.fn<(id: string, status: "reading" | "finished" | "unread") => Promise<void>>(() => Promise.resolve()),
  updateReadingProgress: vi.fn<
    (
      id: string,
      progress: number,
      cfi?: string,
      initialLayout?: boolean,
      sessionId?: string | null,
    ) => Promise<void>
  >(() => Promise.resolve()),
  getAllSettings: vi.fn(),
  viewGoTo: vi.fn<(target: string) => Promise<void>>(() => Promise.resolve()),
  viewInit: vi.fn(() => Promise.resolve()),
  viewOpen: vi.fn<(file?: unknown, view?: MockFoliateView) => Promise<void>>(() => Promise.resolve()),
  minimizeWindow: vi.fn<() => Promise<void>>(() => Promise.resolve()),
  toggleMaximizeWindow: vi.fn<() => Promise<void>>(() => Promise.resolve()),
  closeWindow: vi.fn<() => Promise<void>>(() => Promise.resolve()),
  resizeObservers: [] as Array<{ el: Element; cb: ResizeObserverCallback }>,
  navigateListeners: new Set<(e: { payload: unknown }) => void>(),
  invoke: vi.fn<(cmd: string, args?: unknown) => Promise<unknown>>(() => Promise.resolve([])),
  listenCallbacks: new Map<string, (e: { payload: unknown }) => void>(),
  lastBookmarksResolvePages: undefined as ((cfis: Iterable<string>) => Promise<Map<string, number>>) | undefined,
  lastBookmarksOnAsk: undefined as ((text: string, cfi?: string, page?: number | null) => void) | undefined,
  lastVocabResolvePages: undefined as ((cfis: Iterable<string>) => Promise<Map<string, number>>) | undefined,
  pdfViewerMountCount: 0,
  pdfViewerProps: null as PdfViewerProps | null,
  pdfViewerHandle: null as (ReaderViewerHandle & {
    goTo: ReturnType<typeof vi.fn>;
    prev: ReturnType<typeof vi.fn>;
    next: ReturnType<typeof vi.fn>;
    addAnnotation: ReturnType<typeof vi.fn>;
    deleteAnnotation: ReturnType<typeof vi.fn>;
    redrawAnnotations: ReturnType<typeof vi.fn>;
    deselect: ReturnType<typeof vi.fn>;
    setZoom: ReturnType<typeof vi.fn>;
    close: ReturnType<typeof vi.fn>;
    setPageCount: (n: number) => void;
    setCanGoBack: (v: boolean) => void;
  }) | null,
  pdfAutoReadyPages: 100,
}));

vi.mock("../platform", () => ({
  convertFileSrc: (p: string) => `quill-file://local/${p}`,
  emitTo: (windowLabel: string, event: string, payload?: unknown) => testState.emitTo(windowLabel, event, payload),
  focusWindow: (label: string) => testState.focusWindow(label),
  getCurrentWindowLabel: () => testState.windowLabel,
  getInitialReaderTheme: () => testState.initialReaderTheme,
  invoke: (cmd: string, args?: unknown) => testState.invoke(cmd, args),
  listen: (event: string, cb: (e: { payload: unknown }) => void) => {
    testState.listenCallbacks.set(event, cb);
    return Promise.resolve(() => {
      testState.listenCallbacks.delete(event);
    });
  },
  listenCurrentWindow: (event: string, cb: (e: { payload: unknown }) => void) => {
    if (event === "reader-navigate") {
      testState.navigateListeners.add(cb);
      return Promise.resolve(() => {
        testState.navigateListeners.delete(cb);
      });
    }
    return Promise.resolve(() => {});
  },
  onWindowResized: () => Promise.resolve(() => {}),
  setWindowBackgroundColor: testState.setWindowBackgroundColor,
  setWindowTitle: () => Promise.resolve(),
  setZoom: () => Promise.resolve(),
  setTitlebarZoom: () => Promise.resolve(),
  minimizeWindow: () => testState.minimizeWindow(),
  toggleMaximizeWindow: () => testState.toggleMaximizeWindow(),
  closeWindow: () => testState.closeWindow(),
  isWindowMaximized: () => Promise.resolve(false),
  onWindowMaximized: () => Promise.resolve(() => {}),
}));

vi.mock("../hooks/useBooks", () => ({
  getBook: (...args: unknown[]) => testState.getBook(...args),
  updateBookStatus: (id: string, status: "reading" | "finished" | "unread") => testState.updateBookStatus(id, status),
  updateReadingProgress: (
    ...args: [string, number, string?, boolean?, (string | null)?]
  ) => testState.updateReadingProgress(...args),
}));

vi.mock("../hooks/useSettings", () => ({
  getAllSettings: (...args: unknown[]) => testState.getAllSettings(...args),
}));

vi.mock("../components/AiPanel", () => ({
  default: (props: {
    context?: { text: string; cfi?: string; page?: number | null };
    initialChatId?: string;
    initialChatSeq?: number;
    visible?: boolean;
  }) => (
    <div
      data-testid="ai-panel-stub"
      data-quote={props.context?.text ?? ""}
      data-quote-cfi={props.context?.cfi ?? ""}
      data-quote-page={props.context?.page != null ? String(props.context.page) : ""}
      data-chat-id={props.initialChatId ?? ""}
      data-chat-seq={String(props.initialChatSeq ?? 0)}
      data-visible={String(props.visible ?? true)}
    >
      AI Panel
    </div>
  ),
}));

vi.mock("../components/DictionaryPanel", () => ({
  default: (props: { resolvePages?: (cfis: Iterable<string>) => Promise<Map<string, number>> }) => {
    testState.lastVocabResolvePages = props.resolvePages;
    return <div data-testid="vocab-panel-stub">Vocab Panel</div>;
  },
}));

vi.mock("../components/BookmarksPanel", () => ({
  default: (props: {
    resolvePages?: (cfis: Iterable<string>) => Promise<Map<string, number>>;
    onAsk?: (text: string, cfi?: string, page?: number | null) => void;
  }) => {
    testState.lastBookmarksResolvePages = props.resolvePages;
    testState.lastBookmarksOnAsk = props.onAsk;
    return <div data-testid="bookmarks-panel-stub">Bookmarks Panel</div>;
  },
}));

vi.mock("../reader/pdf/PdfViewer", () => ({
  default: forwardRef<ReaderViewerHandle, PdfViewerProps>(function MockPdfViewer(props, ref) {
    testState.pdfViewerProps = props;
    let pageCount = testState.pdfAutoReadyPages;
    let canGoBack = false;

    const handle = {
      goTo: vi.fn(async () => {}),
      prev: vi.fn(async () => {}),
      next: vi.fn(async () => {}),
      history: {
        get canGoBack() {
          return canGoBack;
        },
        canGoForward: false,
        back: vi.fn(),
        forward: vi.fn(),
      },
      addAnnotation: vi.fn(async () => {}),
      deleteAnnotation: vi.fn(async () => {}),
      redrawAnnotations: vi.fn(),
      deselect: vi.fn(),
      setResizeDragging: vi.fn(),
      setZoom: vi.fn(),
      relayout: vi.fn(),
      getPageCount: () => pageCount,
      close: vi.fn(),
      setPageCount: (n: number) => {
        pageCount = n;
      },
      setCanGoBack: (v: boolean) => {
        canGoBack = v;
      },
    };

    useImperativeHandle(ref, () => handle);

    useEffect(() => {
      testState.pdfViewerMountCount += 1;
      testState.pdfViewerHandle = handle;
      if (testState.pdfAutoReadyPages > 0) {
        const count = testState.pdfAutoReadyPages;
        props.onReady({
          chapters: [],
          pageCount: count,
          resolveSavedItemPages: createPdfSavedItemPageResolver(count),
        });
      }
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [props.fileUrl]);

    return (
      <div
        data-testid="pdf-viewer"
        data-reading-mode={props.readingMode}
        data-page-columns={String(props.pageColumns)}
        data-zoom={String(props.zoom)}
      />
    );
  }),
}));

import Reader, { getReaderScrollbarVars } from "./Reader";
import { getPageInfoFromRelocate } from "../utils/savedItemPages";
import { getThemeStyles } from "../components/ReaderSettings";
import { resolvePdfThemeAppearance } from "../reader/pdf/pdfTheme";

class MockFoliateView extends HTMLElement {
  book = { toc: [], sections: [] as Array<Record<string, unknown>> };
  renderer:
    | {
        setAttribute: ReturnType<typeof vi.fn>;
        setStyles: ReturnType<typeof vi.fn>;
        getContents: () => Array<{ index?: number }>;
      }
    | undefined = undefined;
  history = Object.assign(new EventTarget(), {
    canGoBack: false,
    canGoForward: false,
    back: vi.fn(),
    forward: vi.fn(),
  });
  lastLocation = null;
  open = async (file?: unknown) => {
    await testState.viewOpen(file, this);
    if (!this.renderer) {
      this.renderer = {
        setAttribute: vi.fn(),
        setStyles: vi.fn(),
        getContents: () => [],
      };
    }
  };
  init = testState.viewInit;
  goTo = testState.viewGoTo;
  prev = vi.fn(() => {
    if (!this.renderer) {
      throw new TypeError("Cannot read properties of undefined (reading 'prev')");
    }
    return Promise.resolve();
  });
  next = vi.fn(() => {
    if (!this.renderer) {
      throw new TypeError("Cannot read properties of undefined (reading 'next')");
    }
    return Promise.resolve();
  });
  close = vi.fn(() => {
    this.renderer = undefined;
  });
  getCFI = vi.fn<(index: number, _range?: Range) => string>(
    (index: number) => `epubcfi(/6/${(index + 1) * 2}!/4/2/1:0)`,
  );
  resolveCFI = vi.fn(() => null);
  getLocationOf = vi.fn(() => null);
  addAnnotation = vi.fn(() => Promise.resolve());
  deleteAnnotation = vi.fn(() => Promise.resolve());
  deselect = vi.fn(() => {
    // Mirror real foliate-js view.deselect(), which dereferences this.renderer.getContents().
    this.renderer!.getContents();
  });
}

if (!customElements.get("foliate-view")) {
  customElements.define("foliate-view", MockFoliateView);
}

function selectorSpecificity(selector: string): number {
  const cleaned = selector.trim();
  const idCount = (cleaned.match(/#[a-zA-Z0-9_-]+/g) ?? []).length;
  const classAttrPseudo = (cleaned.match(/(?:\.[a-zA-Z0-9_-]+|\[[^\]]+\]|:(?!not\()[a-zA-Z0-9_-]+)/g) ?? []).length;
  return idCount * 100 + classAttrPseudo;
}

function resolveInheritedCssVars(el: Element, sheet: CSSStyleSheet): Record<string, string> {
  const chain: Element[] = [];
  for (let cur: Element | null = el; cur; cur = cur.parentElement) {
    chain.unshift(cur);
  }
  const rules = Array.from(sheet.cssRules).filter(
    (r): r is CSSStyleRule => r.type === CSSRule.STYLE_RULE,
  );
  const resolved: Record<string, string> = {};
  for (const node of chain) {
    const matched = rules
      .map((rule, order) => ({ rule, order }))
      .filter(({ rule }) =>
        rule.selectorText.split(",").some((sel) => {
          try {
            return node.matches(sel.trim());
          } catch {
            return false;
          }
        }),
      )
      .sort((a, b) => {
        const diff = selectorSpecificity(a.rule.selectorText) - selectorSpecificity(b.rule.selectorText);
        return diff !== 0 ? diff : a.order - b.order;
      });
    for (const { rule } of matched) {
      for (let i = 0; i < rule.style.length; i++) {
        const name = rule.style[i];
        if (name.startsWith("--")) {
          resolved[name] = rule.style.getPropertyValue(name).trim();
        }
      }
    }
  }
  return resolved;
}

function extractCssRuleBlock(css: string, selector: string): string {
  const idx = css.indexOf(`${selector} {`);
  if (idx === -1) return "";
  let depth = 0;
  let start = -1;
  for (let i = idx; i < css.length; i++) {
    if (css[i] === "{") {
      if (depth === 0) start = i;
      depth++;
    } else if (css[i] === "}") {
      depth--;
      if (depth === 0 && start !== -1) {
        return css.slice(idx, i + 1);
      }
    }
  }
  return "";
}

function installReaderThemeStyles(): HTMLStyleElement {
  const cssPath = path.resolve(process.cwd(), "src/index.css");
  const raw = fs.readFileSync(cssPath, "utf8");
  const blocks = [
    extractCssRuleBlock(raw, "@theme").replace(/^@theme/, ":root"),
    extractCssRuleBlock(raw, ".dawn"),
    extractCssRuleBlock(raw, ".dawn.dark"),
    extractCssRuleBlock(raw, ".dark"),
  ]
    .filter(Boolean)
    .join("\n");
  const style = document.createElement("style");
  style.textContent = blocks;
  document.head.appendChild(style);
  return style;
}

describe("Reader shell themes, cascade, and startup navigation", () => {
  const stored = new Map<string, string>();
  const localStorageMock = {
    get length() {
      return stored.size;
    },
    clear: () => stored.clear(),
    key: (i: number) => Array.from(stored.keys())[i] ?? null,
    getItem: (k: string) => stored.get(k) ?? null,
    setItem: (k: string, v: string) => {
      stored.set(k, v);
    },
    removeItem: (k: string) => {
      stored.delete(k);
    },
  };

  let container: HTMLDivElement;
  let root: Root;
  let styleEl: HTMLStyleElement | null = null;

  beforeEach(async () => {
    vi.stubGlobal("localStorage", localStorageMock);
    localStorage.clear();
    testState.initialReaderTheme = "original";
    testState.windowLabel = "reader-book-1";
    testState.setWindowBackgroundColor.mockClear();
    testState.emitTo.mockReset().mockResolvedValue(undefined);
    testState.focusWindow.mockReset().mockResolvedValue(true);
    testState.getBook.mockReset();
    testState.updateBookStatus.mockReset().mockResolvedValue(undefined);
    testState.updateReadingProgress.mockReset().mockResolvedValue(undefined);
    testState.getAllSettings.mockReset();
    testState.viewGoTo.mockClear();
    testState.viewInit.mockClear();
    testState.viewOpen.mockClear();
    testState.minimizeWindow.mockClear();
    testState.toggleMaximizeWindow.mockClear();
    testState.closeWindow.mockClear();
    testState.resizeObservers = [];
    testState.navigateListeners.clear();
    testState.invoke.mockReset().mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === "sync_open_reading_session") {
        const bookId = (args as { bookId?: string } | undefined)?.bookId ?? "book-1";
        const lastRes = testState.getBook.mock.results[testState.getBook.mock.results.length - 1];
        const loaded = (await lastRes?.value) as
          | {
              id?: string;
              available?: boolean;
              status?: "unread" | "reading" | "finished";
              progress?: number;
              current_cfi?: string | null;
            }
          | null
          | undefined;
        if (loaded && loaded.available === false) {
          return {
            opened: false,
            sessionId: null,
            bookAvailability: "missing_local",
            coverAvailability: "none",
            errorCode: "missing",
            position: null,
            positions: null,
            survival: null,
          };
        }
        const status =
          loaded?.status === "unread" ? "reading" : (loaded?.status ?? "reading");
        return {
          opened: true,
          sessionId: `sess-test-${bookId}`,
          bookAvailability: "ready",
          coverAvailability: "ready",
          errorCode: null,
          position: {
            status,
            progress: loaded?.progress ?? 0,
            locator: loaded?.current_cfi ?? null,
          },
          positions: null,
          survival: null,
        };
      }
      return [];
    });
    testState.listenCallbacks.clear();
    testState.lastBookmarksResolvePages = undefined;
    testState.lastBookmarksOnAsk = undefined;
    testState.lastVocabResolvePages = undefined;
    testState.pdfViewerMountCount = 0;
    testState.pdfViewerProps = null;
    testState.pdfViewerHandle = null;
    testState.pdfAutoReadyPages = 100;

    vi.stubGlobal(
      "fetch",
      vi.fn(async () => ({ blob: async () => new Blob(["epub"]) })),
    );
    vi.stubGlobal(
      "ResizeObserver",
      class {
        cb: ResizeObserverCallback;
        constructor(cb: ResizeObserverCallback) {
          this.cb = cb;
        }
        observe(el: Element) {
          testState.resizeObservers.push({ el, cb: this.cb });
        }
        disconnect() {}
        unobserve() {}
      },
    );

    document.documentElement.classList.remove("dawn", "dark");
    delete document.documentElement.dataset.readerTheme;
    await i18n.changeLanguage("en");

    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    container.remove();
    styleEl?.remove();
    styleEl = null;
    document.documentElement.classList.remove("dawn", "dark");
    delete document.documentElement.dataset.readerTheme;
    vi.unstubAllGlobals();
  });

  async function renderReader(initialUrl: string) {
    window.history.replaceState({}, "", initialUrl);
    await act(async () => {
      root.render(
        <MemoryRouter initialEntries={[initialUrl]}>
          <Routes>
            <Route path="/reader/:bookId" element={<Reader />} />
          </Routes>
        </MemoryRouter>,
      );
    });
  }

  async function flushAsync() {
    for (let i = 0; i < 6; i++) {
      await act(async () => {
        await Promise.resolve();
      });
    }
  }

  it("inherits Nocturne tokens down into Reader toolbar and content without a nested .dawn reset", async () => {
    styleEl = installReaderThemeStyles();
    testState.initialReaderTheme = "dark";
    localStorage.setItem("reader-settings-book-1", JSON.stringify({ theme: "dark" }));
    testState.getBook.mockResolvedValue({
      id: "book-1",
      title: "Notes from Underground",
      author: "Dostoevsky",
      format: "epub",
      file_path: "/tmp/notes.epub",
      progress: 0,
      available: true,
    });
    testState.getAllSettings.mockResolvedValue({ reader_theme: "original" });

    await renderReader("/reader/book-1");
    await flushAsync();

    expect(document.documentElement.classList.contains("dawn")).toBe(true);
    expect(document.documentElement.classList.contains("dark")).toBe(true);

    const rootWrapper = container.firstElementChild as HTMLElement;
    expect(rootWrapper.className).not.toContain("dawn ");
    expect(rootWrapper.className.split(/\s+/)).not.toContain("dawn");

    const titleEl = container.querySelector("h1")!;
    expect(titleEl.textContent).toBe("Notes from Underground");
    const vars = resolveInheritedCssVars(titleEl, styleEl.sheet!);
    expect(vars["--color-text-primary"]).toBe("#f0eae1");
    expect(vars["--color-text-secondary"]).toBe("#b6aea2");
    expect(vars["--color-accent"]).toBe("#6f62da");
    expect(vars["--color-accent-fg"]).toBe("#a193f5");

    // Verify nested .dawn on rootWrapper WOULD override inherited Nocturne colors if reintroduced
    rootWrapper.classList.add("dawn");
    expect(resolveInheritedCssVars(titleEl, styleEl.sheet!)["--color-text-primary"]).toBe("#15151a");
    rootWrapper.classList.remove("dawn");
  });

  it("applies global page theme on frame 0 before getAllSettings resolves and preserves per-book override", async () => {
    testState.initialReaderTheme = "dark";
    testState.getBook.mockReturnValue(new Promise(() => {}));
    testState.getAllSettings.mockReturnValue(new Promise(() => {}));

    await renderReader("/reader/book-2");

    // First frame must already be Nocturne dark (#0D0C0B), never flashing light #EEEBF8
    expect(document.documentElement.classList.contains("dawn")).toBe(true);
    expect(document.documentElement.classList.contains("dark")).toBe(true);
    expect(testState.setWindowBackgroundColor).toHaveBeenCalledWith("#0D0C0B");
    expect(testState.setWindowBackgroundColor).not.toHaveBeenCalledWith("#EEEBF8");

    await act(async () => {
      root.unmount();
    });
    testState.setWindowBackgroundColor.mockClear();

    // Per-book localStorage override takes precedence over global initialReaderTheme
    localStorage.setItem("reader-settings-book-3", JSON.stringify({ theme: "paper" }));
    root = createRoot(container);
    await renderReader("/reader/book-3");
    expect(document.documentElement.classList.contains("dark")).toBe(false);
    expect(testState.setWindowBackgroundColor).toHaveBeenCalledWith("#F0E7D4");
    expect((container.firstElementChild as HTMLElement).className).toContain("reader-shell-sepia");
  });

  it("does not replay ?openVocab or ?openChat navigation when resizing across the dual-island breakpoint", async () => {
    testState.getBook.mockResolvedValue({
      id: "book-1",
      title: "Mock EPUB",
      author: "Author",
      format: "epub",
      file_path: "/tmp/book.epub",
      progress: 0,
      available: true,
    });
    testState.getAllSettings.mockResolvedValue({});

    // Start wide (1440px -> 1400px workspace) with ?openVocab=true&cfi=epubcfi(/6/4)
    Object.defineProperty(window, "innerWidth", { writable: true, configurable: true, value: 1440 });
    await renderReader("/reader/book-1?openVocab=true&cfi=epubcfi(/6/4)");
    await flushAsync();

    expect(testState.viewGoTo).toHaveBeenCalledTimes(1);
    expect(testState.viewGoTo).toHaveBeenCalledWith("epubcfi(/6/4)");
    expect(container.querySelector('[data-testid="vocab-panel-stub"]')).not.toBeNull();
    expect(
      container.querySelector('[data-testid="vocab-panel-stub"]')?.parentElement?.className.split(/\s+/),
    ).not.toContain("hidden");

    // User closes Vocab panel, then resizes window across dual-island threshold (1440 -> 700 -> 1440)
    const vocabBtn = container.querySelector<HTMLButtonElement>('button[aria-label="Vocab in Book"]')!;
    await act(async () => {
      vocabBtn.click();
    });
    expect(container.querySelector('[data-testid="vocab-panel-stub"]')).toBeNull();

    for (const width of [700, 1440]) {
      Object.defineProperty(window, "innerWidth", { writable: true, configurable: true, value: width });
      await act(async () => {
        window.dispatchEvent(new Event("resize"));
        for (const obs of testState.resizeObservers) {
          Object.defineProperty(obs.el, "clientWidth", { configurable: true, value: width });
          obs.cb([], {} as ResizeObserver);
        }
      });
    }
    await flushAsync();

    expect(testState.viewGoTo).toHaveBeenCalledTimes(1);
    expect(container.querySelector('[data-testid="vocab-panel-stub"]')).toBeNull();

    // Same invariant for ?openChat=true&chatId=chat-9
    await act(async () => {
      root.unmount();
    });
    testState.viewGoTo.mockClear();
    root = createRoot(container);
    await renderReader("/reader/book-4?openChat=true&chatId=chat-9");
    await flushAsync();

    const aiContainer = container.querySelector('[data-testid="ai-panel-stub"]')?.parentElement;
    expect(aiContainer?.className.split(/\s+/)).not.toContain("hidden");

    const askBtn = container.querySelector<HTMLButtonElement>('button[aria-label="AI Assistant"]')!;
    await act(async () => {
      askBtn.click();
    });
    expect(aiContainer?.className.split(/\s+/)).toContain("hidden");

    Object.defineProperty(window, "innerWidth", { writable: true, configurable: true, value: 700 });
    await act(async () => {
      window.dispatchEvent(new Event("resize"));
    });
    await flushAsync();
    expect(aiContainer?.className.split(/\s+/)).toContain("hidden");
  });

  it("handles standalone ?cfi=, ?quote= Ask Quill deep links, and reader-navigate events on an open window", async () => {
    testState.getBook.mockResolvedValue({
      id: "book-1",
      title: "Invisible Cities",
      author: "Italo Calvino",
      format: "epub",
      file_path: "/tmp/ic.epub",
      progress: 0,
      available: true,
    });
    testState.getAllSettings.mockResolvedValue({});

    // Standalone ?cfi= jumps to location without opening side panels (AiPanel stays mounted but hidden)
    await renderReader("/reader/book-1?cfi=epubcfi%28%2F6%2F6%21%2F4%2F2%29");
    await flushAsync();
    expect(testState.viewGoTo).toHaveBeenCalledWith("epubcfi(/6/6!/4/2)");
    const hiddenAi = container.querySelector('[data-testid="ai-panel-stub"]')?.parentElement;
    expect(hiddenAi?.className.split(/\s+/)).toContain("hidden");
    expect(container.querySelector('[data-testid="vocab-panel-stub"]')).toBeNull();

    // Deliver reader-navigate event carrying quote + cfi to already-open reader window
    testState.viewGoTo.mockClear();
    await act(async () => {
      for (const cb of testState.navigateListeners) {
        cb({
          payload: {
            openChat: true,
            cfi: "epubcfi(/6/8!/4/2)",
            quote: "Cities, like dreams, are made of desires.",
          },
        });
      }
    });
    await flushAsync();
    expect(testState.viewGoTo).toHaveBeenCalledWith("epubcfi(/6/8!/4/2)");
    const aiStub = container.querySelector('[data-testid="ai-panel-stub"]')!;
    expect(aiStub.parentElement?.className.split(/\s+/)).not.toContain("hidden");
    expect(aiStub.getAttribute("data-quote")).toBe("Cities, like dreams, are made of desires.");
    expect(aiStub.getAttribute("data-quote-cfi")).toBe("epubcfi(/6/8!/4/2)");

    // Opening directly with ?quote=...&cfi=...&openChat=true quotes into AI panel and jumps to CFI
    await act(async () => {
      root.unmount();
    });
    testState.viewGoTo.mockClear();
    root = createRoot(container);
    await renderReader(
      "/reader/book-1?openChat=true&cfi=epubcfi%28%2F6%2F10%21%2F4%2F2%29&quote=Memory%20vs%20blueprint",
    );
    await flushAsync();
    expect(testState.viewGoTo).toHaveBeenCalledWith("epubcfi(/6/10!/4/2)");
    const directAiStub = container.querySelector('[data-testid="ai-panel-stub"]')!;
    expect(directAiStub.getAttribute("data-quote")).toBe("Memory vs blueprint");
    expect(directAiStub.getAttribute("data-quote-cfi")).toBe("epubcfi(/6/10!/4/2)");

    // Repeated reader-navigate for the same chatId bumps initialChatSeq so AiPanel reloads it (R8)
    await act(async () => {
      for (const cb of testState.navigateListeners) {
        cb({ payload: { openChat: true, chatId: "chat-A" } });
      }
    });
    await flushAsync();
    const seq1 = Number(directAiStub.getAttribute("data-chat-seq"));
    expect(directAiStub.getAttribute("data-chat-id")).toBe("chat-A");

    await act(async () => {
      for (const cb of testState.navigateListeners) {
        cb({ payload: { openChat: true, chatId: "chat-A" } });
      }
    });
    await flushAsync();
    expect(directAiStub.getAttribute("data-chat-id")).toBe("chat-A");
    expect(Number(directAiStub.getAttribute("data-chat-seq"))).toBeGreaterThan(seq1);
  });

  it("marks unread books as reading once on open and leaves reading/finished untouched", async () => {
    testState.getAllSettings.mockResolvedValue({});

    testState.getBook.mockResolvedValue({
      id: "book-unread",
      title: "Unread Book",
      author: "Author",
      format: "epub",
      file_path: "/tmp/unread.epub",
      status: "unread",
      progress: 0,
      available: true,
    });

    await renderReader("/reader/book-unread");
    await flushAsync();

    expect(testState.invoke).toHaveBeenCalledWith("sync_open_reading_session", {
      bookId: "book-unread",
    });
    expect(testState.updateBookStatus).not.toHaveBeenCalled();
    expect(testState.emitTo).toHaveBeenCalledWith("main", "book-status-changed", "book-unread");

    // Progress updates (relocate) do not re-trigger updateBookStatus or book-status-changed
    testState.updateBookStatus.mockClear();
    testState.emitTo.mockClear();
    const viewEl = container.querySelector("foliate-view");
    await act(async () => {
      viewEl?.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.2, cfi: "epubcfi(/6/4!/2)" },
        }),
      );
    });
    await flushAsync();
    expect(testState.updateBookStatus).not.toHaveBeenCalled();
    expect(testState.emitTo).not.toHaveBeenCalledWith("main", "book-status-changed", expect.anything());

    // Reopening a book already in "reading" does not call updateBookStatus
    await act(async () => {
      root.unmount();
    });
    testState.updateBookStatus.mockClear();
    testState.emitTo.mockClear();
    testState.getBook.mockResolvedValue({
      id: "book-reading",
      title: "Reading Book",
      author: "Author",
      format: "epub",
      file_path: "/tmp/reading.epub",
      status: "reading",
      progress: 35,
      available: true,
    });
    root = createRoot(container);
    await renderReader("/reader/book-reading");
    await flushAsync();

    expect(testState.updateBookStatus).not.toHaveBeenCalled();
    expect(testState.emitTo).not.toHaveBeenCalledWith("main", "book-status-changed", expect.anything());

    // Reopening a "finished" book keeps it finished (e.g. looking up a quote)
    await act(async () => {
      root.unmount();
    });
    testState.updateBookStatus.mockClear();
    testState.emitTo.mockClear();
    testState.getBook.mockResolvedValue({
      id: "book-finished",
      title: "Finished Book",
      author: "Author",
      format: "epub",
      file_path: "/tmp/finished.epub",
      status: "finished",
      progress: 100,
      available: true,
    });
    root = createRoot(container);
    await renderReader("/reader/book-finished");
    await flushAsync();

    expect(testState.updateBookStatus).not.toHaveBeenCalled();
    expect(testState.emitTo).not.toHaveBeenCalledWith("main", "book-status-changed", expect.anything());
  });

  it("renders Reader toolbar drag region without window controls on macOS, and with WindowControls on Windows", async () => {
    testState.getBook.mockResolvedValue({
      id: "book-1",
      title: "Notes from Underground",
      author: "Fyodor Dostoevsky",
      format: "epub",
      file_path: "/tmp/notes.epub",
      progress: 0,
      available: true,
    });
    testState.getAllSettings.mockResolvedValue({});

    const origUa = navigator.userAgent;
    try {
      Object.defineProperty(window.navigator, "userAgent", {
        value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_0)",
        configurable: true,
      });
      await renderReader("/reader/book-1");
      await flushAsync();

      const macHeader = container.querySelector("header")!;
      expect(macHeader.hasAttribute("data-drag-region")).toBe(true);
      expect(macHeader.querySelector(".w-\\[60px\\]")).not.toBeNull();
      expect(macHeader.querySelector('button[aria-label="Minimize"]')).toBeNull();
      expect(macHeader.querySelector('button[aria-label="Close"]')).toBeNull();

      await act(async () => {
        root.unmount();
      });
      root = createRoot(container);

      Object.defineProperty(window.navigator, "userAgent", {
        value: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
        configurable: true,
      });
      await renderReader("/reader/book-1");
      await flushAsync();

      const winHeader = container.querySelector("header")!;
      expect(winHeader.hasAttribute("data-drag-region")).toBe(true);
      expect(winHeader.className).toContain("px-3 sm:px-6");
      expect(winHeader.className).not.toMatch(/\bz-\d/);
      expect(winHeader.querySelector(".w-\\[60px\\]")).toBeNull();
      const rightCluster = winHeader.lastElementChild as HTMLElement;
      const minBtn = rightCluster.querySelector<HTMLButtonElement>('button[aria-label="Minimize"]')!;
      const maxBtn = rightCluster.querySelector<HTMLButtonElement>('button[aria-label="Maximize"]')!;
      const closeBtn = rightCluster.querySelector<HTMLButtonElement>('button[aria-label="Close"]')!;
      expect(minBtn).not.toBeNull();
      expect(maxBtn).not.toBeNull();
      expect(closeBtn).not.toBeNull();
      expect(minBtn.parentElement?.className).toContain("z-[55]");

      // Opening Typography popover puts a z-40 dismiss backdrop in place while WindowControls stays above at z-[55].
      const typographyBtn = rightCluster.querySelector<HTMLButtonElement>('button[aria-label="Typography"]')!;
      await act(async () => {
        typographyBtn.click();
      });
      const backdrop = container.querySelector<HTMLElement>(".fixed.inset-0.z-40");
      expect(backdrop).not.toBeNull();
      expect(container.querySelector('[role="dialog"][aria-label="Typography"]')).not.toBeNull();

      // Clicking Minimize (full mousedown -> mouseup -> click sequence) operates the window.
      await act(async () => {
        minBtn.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
        minBtn.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
        minBtn.click();
      });
      expect(testState.minimizeWindow).toHaveBeenCalledTimes(1);

      // Re-open Typography and verify backdrop mousedown still dismisses the popover.
      await act(async () => {
        typographyBtn.click();
      });
      const reopenedBackdrop = container.querySelector<HTMLElement>(".fixed.inset-0.z-40")!;
      expect(reopenedBackdrop).not.toBeNull();
      await act(async () => {
        reopenedBackdrop.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, cancelable: true }));
      });
      expect(container.querySelector('[role="dialog"][aria-label="Typography"]')).toBeNull();
    } finally {
      Object.defineProperty(window.navigator, "userAgent", {
        value: origUa,
        configurable: true,
      });
    }
  });

  it("keeps a draggable header with working WindowControls on Windows when getBook is pending or fails", async () => {
    testState.getAllSettings.mockResolvedValue({});
    const origUa = navigator.userAgent;

    try {
      // Pending getBook() on Windows still mounts draggable header and caption buttons (no divider).
      Object.defineProperty(window.navigator, "userAgent", {
        value: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
        configurable: true,
      });
      testState.getBook.mockReturnValue(new Promise(() => {}));
      await renderReader("/reader/book-pending");

      const pendingHeader = container.querySelector("header")!;
      expect(pendingHeader).not.toBeNull();
      expect(pendingHeader.hasAttribute("data-drag-region")).toBe(true);
      expect(pendingHeader.querySelector("span[aria-hidden='true']")).toBeNull();
      const pendingMin = pendingHeader.querySelector<HTMLButtonElement>('button[aria-label="Minimize"]')!;
      const pendingClose = pendingHeader.querySelector<HTMLButtonElement>('button[aria-label="Close"]')!;
      expect(pendingMin).not.toBeNull();
      expect(pendingClose).not.toBeNull();
      await act(async () => {
        pendingMin.click();
        pendingClose.click();
      });
      expect(testState.minimizeWindow).toHaveBeenCalledTimes(1);
      expect(testState.closeWindow).toHaveBeenCalledTimes(1);

      // Rejected getBook() on Windows keeps draggable header and working controls on the error screen.
      await act(async () => {
        root.unmount();
      });
      root = createRoot(container);
      testState.minimizeWindow.mockClear();
      testState.closeWindow.mockClear();
      testState.getBook.mockRejectedValue(new Error("not found"));
      await renderReader("/reader/book-missing");
      await flushAsync();

      const failedHeader = container.querySelector("header")!;
      expect(failedHeader).not.toBeNull();
      expect(failedHeader.hasAttribute("data-drag-region")).toBe(true);
      expect(failedHeader.querySelector("span[aria-hidden='true']")).toBeNull();
      const failedClose = failedHeader.querySelector<HTMLButtonElement>('button[aria-label="Close"]')!;
      expect(failedClose).not.toBeNull();
      await act(async () => {
        failedClose.click();
      });
      expect(testState.closeWindow).toHaveBeenCalledTimes(1);

      // macOS loading/failed screens remain header-free.
      await act(async () => {
        root.unmount();
      });
      root = createRoot(container);
      Object.defineProperty(window.navigator, "userAgent", {
        value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_0)",
        configurable: true,
      });
      await renderReader("/reader/book-missing");
      await flushAsync();
      expect(container.querySelector("header")).toBeNull();
    } finally {
      Object.defineProperty(window.navigator, "userAgent", {
        value: origUa,
        configurable: true,
      });
    }
  });
  it("passes visible=false to mounted AiPanel on ordinary book open and visible=true when Ask Quill opens (#358)", async () => {
    testState.getBook.mockResolvedValue({
      id: "book-1",
      title: "Dune",
      author: "Frank Herbert",
      format: "epub",
      file_path: "/tmp/dune.epub",
      current_cfi: null,
      progress: 0,
      status: "reading",
    });
    testState.getAllSettings.mockResolvedValue({
      theme: "light",
      reader_theme: "original",
      ai_auth_mode: "codex",
    });

    await renderReader("/reader/book-1");
    await flushAsync();

    const aiStub = container.querySelector('[data-testid="ai-panel-stub"]');
    expect(aiStub?.getAttribute("data-visible")).toBe("false");

    const askBtn = container.querySelector<HTMLButtonElement>('button[aria-label="AI Assistant"]');
    expect(askBtn).not.toBeNull();
    await act(async () => {
      askBtn!.click();
    });
    await flushAsync();

    expect(container.querySelector('[data-testid="ai-panel-stub"]')?.getAttribute("data-visible")).toBe(
      "true",
    );
  });

  it("injects transparent-track inset iframe scrollbar CSS on both macOS and Windows", async () => {
    const originalUA = navigator.userAgent;
    const epubBook = {
      id: "book-1",
      title: "Stoner",
      author: "John Williams",
      format: "epub",
      file_path: "/tmp/stoner.epub",
      progress: 0,
      status: "reading",
      current_cfi: null,
    };

    try {
      for (const ua of [
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36",
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
      ]) {
        Object.defineProperty(window.navigator, "userAgent", {
          configurable: true,
          value: ua,
        });
        testState.getBook.mockResolvedValue(epubBook);
        testState.getAllSettings.mockResolvedValue({ reader_theme: "dark" });

        await renderReader("/reader/book-1");
        await flushAsync();

        const view = container.querySelector("foliate-view") as MockFoliateView | null;
        const calls = view?.renderer?.setStyles.mock.calls ?? [];
        const css = calls[calls.length - 1]?.[0] as string;
        expect(css).toContain("color-scheme: dark;");
        expect(css).toContain("::-webkit-scrollbar { width: 8px; height: 8px; }");
        expect(css).toContain("::-webkit-scrollbar-track");
        expect(css).toContain("::-webkit-scrollbar-corner { background: transparent; }");
        expect(css).toContain("border: 2px solid transparent;");
        expect(css).toContain("background-clip: content-box;");
        expect(css).toContain("::-webkit-scrollbar-thumb:hover");
        expect(css).toContain("::-webkit-scrollbar-thumb:active");

        await act(async () => {
          root.unmount();
        });
        root = createRoot(container);
      }
    } finally {
      Object.defineProperty(window.navigator, "userAgent", {
        configurable: true,
        value: originalUA,
      });
    }
  });

  it("mounts direct PdfViewer (not foliate-view) for PDFs, displays real page/spread labels and jump-back, and wires one resolver to both islands", async () => {
    testState.getBook.mockResolvedValue({
      id: "pdf-1",
      title: "US Budget Appendix",
      author: "OMB",
      format: "pdf",
      file_path: "/tmp/budget.pdf",
      pages: 100,
      progress: 0,
      status: "reading",
      current_cfi: null,
      available: true,
    });
    testState.getAllSettings.mockResolvedValue({
      reading_mode: "scrolling",
      page_columns: "1",
    });

    await renderReader("/reader/pdf-1");
    await flushAsync();

    expect(container.querySelector("foliate-view")).toBeNull();
    expect(container.querySelector('[data-testid="pdf-viewer"]')).not.toBeNull();
    expect(testState.pdfViewerProps).not.toBeNull();

    // Relocate to page 51 of 100 with pdf:v1:p51
    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p51",
        fraction: 0.5,
        pageInfo: { current: 51, total: 100 },
        spreadRange: { start: 51, end: 51 },
      });
    });
    await flushAsync();

    expect(container.textContent).toContain("Page 51 of 100");
    expect(container.textContent).not.toContain("Page 34 of 67");

    // Triggering an internal link jump records real PDF page 51 on the Back button
    await act(async () => {
      testState.pdfViewerProps!.onLinkJump();
      testState.pdfViewerHandle!.setCanGoBack(true);
      testState.pdfViewerProps!.onHistoryChange({ canGoBack: true, canGoForward: false });
    });
    expect(container.textContent).toContain("Back to p. 51");
    expect(container.textContent).not.toContain("Back to p. 34");

    // Both islands receive the same per-book resolvePages function supporting pdf:v1 and legacy epubcfi
    const bookmarksBtn = container.querySelector<HTMLButtonElement>('button[aria-label="Highlights & Bookmarks"]')!;
    await act(async () => {
      bookmarksBtn.click();
    });
    const bmResolver = testState.lastBookmarksResolvePages;
    expect(typeof bmResolver).toBe("function");

    const vocabBtn = container.querySelector<HTMLButtonElement>('button[aria-label="Vocab in Book"]')!;
    await act(async () => {
      vocabBtn.click();
    });
    const vocabResolver = testState.lastVocabResolvePages;
    expect(vocabResolver).toBe(bmResolver);

    const resolved = await bmResolver!([
      "epubcfi(/6/102!/4/2/1:0)",
      "pdf:v1:p51-52;r=51:72,100,500,114;52:72,700,300,714",
    ]);
    expect(resolved.get("epubcfi(/6/102!/4/2/1:0)")).toBe(51);
    expect(resolved.get("pdf:v1:p51-52;r=51:72,100,500,114;52:72,700,300,714")).toBe(51);

    // Two-page scrolling spread uses real PDF page numbers (Pages 51–52 of 100)
    await act(async () => {
      root.unmount();
    });
    localStorage.clear();
    root = createRoot(container);
    testState.getAllSettings.mockResolvedValue({
      reading_mode: "scrolling",
      page_columns: "2",
    });
    await renderReader("/reader/pdf-1");
    await flushAsync();

    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p51",
        fraction: 0.5,
        pageInfo: { current: 51, total: 100 },
        spreadRange: { start: 51, end: 52 },
      });
    });
    await flushAsync();
    expect(container.textContent).toContain("Pages 51–52 of 100");
    expect(container.textContent).not.toContain("of 67");

    // Two-page paginated spread uses real PDF total (Pages 50–51 of 100)
    await act(async () => {
      root.unmount();
    });
    localStorage.clear();
    root = createRoot(container);
    testState.getAllSettings.mockResolvedValue({
      reading_mode: "paginated",
      page_columns: "2",
    });
    await renderReader("/reader/pdf-1");
    await flushAsync();

    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p50",
        fraction: 0.49,
        pageInfo: { current: 50, total: 100 },
        spreadRange: { start: 50, end: 51 },
      });
    });
    await flushAsync();
    expect(container.textContent).toContain("Pages 50–51 of 100");
    expect(container.textContent).not.toContain("of 67");
  });

  it("uses the quoted PDF passage's own page across context menu, explain, highlight toolbar, and highlights island when active and quoted pages differ", async () => {
    testState.getBook.mockResolvedValue({
      id: "pdf-spread",
      title: "US Budget Appendix",
      author: "OMB",
      format: "pdf",
      file_path: "/tmp/budget.pdf",
      pages: 100,
      progress: 0,
      status: "reading",
      current_cfi: null,
      available: true,
    });
    testState.getAllSettings.mockResolvedValue({
      reading_mode: "paginated",
      page_columns: "2",
    });

    await renderReader("/reader/pdf-spread");
    await flushAsync();

    expect(container.querySelector("foliate-view")).toBeNull();
    expect(testState.pdfViewerProps).not.toBeNull();

    // Active page is 50 in a 50–51 spread
    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p50",
        fraction: 0.49,
        pageInfo: { current: 50, total: 100 },
        spreadRange: { start: 50, end: 51 },
      });
    });
    await flushAsync();
    expect(container.textContent).toContain("Pages 50–51 of 100");

    const page51Cfi = "pdf:v1:p51;r=51:72,700,240,714";

    // 1. Context menu -> Quote in Chat on page 51 reports page 51 (not active page 50)
    await act(async () => {
      testState.pdfViewerProps!.onSelectionContextMenu({
        x: 40,
        y: 40,
        text: "Budget authority",
        sentence: "Budget authority for page fifty-one.",
        sentenceOffset: 0,
        cfiRange: page51Cfi,
        sectionIndex: 50,
      });
    });
    const quoteBtn = Array.from(container.querySelectorAll("button")).find((el) =>
      el.textContent?.includes("Quote in Chat"),
    );
    expect(quoteBtn).toBeDefined();
    await act(async () => {
      quoteBtn!.click();
    });
    const aiStub = container.querySelector('[data-testid="ai-panel-stub"]')!;
    expect(aiStub.getAttribute("data-quote")).toBe("Budget authority");
    expect(aiStub.getAttribute("data-quote-cfi")).toBe(page51Cfi);
    expect(aiStub.getAttribute("data-quote-page")).toBe("51");

    // 2. Context menu -> Look Up / Explain -> Quote in Chat on page 51 also reports page 51
    let explainRequestId = "";
    testState.invoke.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === "lookup_dictionary") {
        return {
          term: "Budget authority",
          lang: "en",
          lemma: "Budget authority",
          lemmatized: false,
          alternate_lemmas: [],
          entries: [],
          has_builtin: true,
        };
      }
      if (cmd === "check_vocab_lemma") {
        return { exists: false, count: 0, exact_exists: false };
      }
      if (cmd === "ai_explain") {
        explainRequestId = String((args as { requestId?: string })?.requestId ?? "");
        return null;
      }
      if (cmd === "list_highlights") {
        return [
          {
            id: "hl-51",
            book_id: "pdf-spread",
            cfi_range: page51Cfi,
            color: "yellow",
            note: null,
            text_content: "Saved highlight on page 51",
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
          },
        ];
      }
      return [];
    });

    await act(async () => {
      testState.pdfViewerProps!.onSelectionContextMenu({
        x: 40,
        y: 40,
        text: "Budget authority",
        sentence: "Budget authority for page fifty-one.",
        sentenceOffset: 0,
        cfiRange: page51Cfi,
        sectionIndex: 50,
      });
    });
    const inspectBtn = Array.from(container.querySelectorAll("button")).find((el) =>
      el.textContent?.includes("Look Up") || el.textContent?.includes("Explain"),
    );
    expect(inspectBtn).toBeDefined();
    await act(async () => {
      inspectBtn!.click();
    });
    await flushAsync();

    const switchToExplainBtn = Array.from(container.querySelectorAll("button")).find((el) =>
      el.textContent?.includes("Explain passage"),
    );
    expect(switchToExplainBtn).toBeDefined();
    await act(async () => {
      switchToExplainBtn!.click();
    });
    await flushAsync();

    const explainCb = testState.listenCallbacks.get(`ai-lookup-chunk-${explainRequestId}`);
    expect(explainCb).toBeDefined();
    await act(async () => {
      explainCb!({ payload: { delta: "Authority to incur obligations.", done: false } });
      explainCb!({ payload: { delta: "", done: true } });
    });
    await flushAsync();

    const explainQuoteBtn = Array.from(container.querySelectorAll("button")).find((el) =>
      el.textContent?.includes("Quote in Chat"),
    );
    expect(explainQuoteBtn).toBeDefined();
    await act(async () => {
      explainQuoteBtn!.click();
    });
    expect(aiStub.getAttribute("data-quote-page")).toBe("51");

    // 3. HighlightToolbar -> Ask on a saved highlight on page 51 (even without sectionIndex) reports page 51
    await act(async () => {
      testState.pdfViewerProps!.onShowAnnotation({
        value: page51Cfi,
        x: 60,
        y: 20,
      });
    });
    await flushAsync();

    const toolbarAskBtn = Array.from(container.querySelectorAll("button")).find(
      (el) => el.textContent?.trim() === "Ask",
    );
    expect(toolbarAskBtn).toBeDefined();
    await act(async () => {
      toolbarAskBtn!.click();
    });
    expect(aiStub.getAttribute("data-quote")).toBe("Saved highlight on page 51");
    expect(aiStub.getAttribute("data-quote-page")).toBe("51");

    // 4. Highlights island Ask forwards its resolved page (e.g. page 12 while reading page 50)
    const bookmarksBtn = container.querySelector<HTMLButtonElement>('button[aria-label="Highlights & Bookmarks"]')!;
    await act(async () => {
      bookmarksBtn.click();
    });
    expect(typeof testState.lastBookmarksOnAsk).toBe("function");
    await act(async () => {
      testState.lastBookmarksOnAsk!("Earlier passage", "pdf:v1:p12;r=12:72,500,300,514", 12);
    });
    expect(aiStub.getAttribute("data-quote")).toBe("Earlier passage");
    expect(aiStub.getAttribute("data-quote-page")).toBe("12");
  });

  it("resolves context-menu CFI from the current DOM Range rather than reusing a stale mouseup CFI", async () => {
    testState.getBook.mockResolvedValue({
      id: "book-1",
      title: "Mock EPUB",
      author: "Author",
      format: "epub",
      file_path: "/tmp/book.epub",
      progress: 0,
      available: true,
    });
    testState.getAllSettings.mockResolvedValue({});
    await renderReader("/reader/book-1");
    await flushAsync();

    const view = container.querySelector("foliate-view") as unknown as MockFoliateView;
    const iframeDoc = document.implementation.createHTMLDocument("chapter");
    const p1 = iframeDoc.createElement("p");
    p1.textContent = "First mortified occurrence on page one.";
    const p2 = iframeDoc.createElement("p");
    p2.textContent = "Second mortified occurrence on page two.";
    iframeDoc.body.append(p1, p2);

    const range1 = iframeDoc.createRange();
    range1.setStart(p1.firstChild!, 6);
    range1.setEnd(p1.firstChild!, 15);
    const range2 = iframeDoc.createRange();
    range2.setStart(p2.firstChild!, 7);
    range2.setEnd(p2.firstChild!, 16);

    let activeRange = range1;
    let activeText = "mortified";
    Object.defineProperty(iframeDoc, "getSelection", {
      configurable: true,
      value: () => ({
        toString: () => activeText,
        rangeCount: 1,
        getRangeAt: () => activeRange,
      }),
    });

    view.getCFI.mockImplementation((_idx: number, range?: Range) =>
      range === range1 ? "epubcfi(/6/2!/4/2/1:6)" : "epubcfi(/6/2!/4/4/1:7)",
    );

    await act(async () => {
      view.dispatchEvent(new CustomEvent("load", { detail: { doc: iframeDoc, index: 0 } }));
    });
    await flushAsync();

    // First selection records mouseup CFI for range1
    await act(async () => {
      iframeDoc.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });

    // Selection changes to range2 WITHOUT another mouseup (e.g. keyboard / programmatic selection)
    activeRange = range2;
    activeText = "mortified";
    await act(async () => {
      iframeDoc.dispatchEvent(
        new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 60, clientY: 80 }),
      );
    });
    await flushAsync();

    // Clicking Look Up opens popover and uses range2's freshly resolved CFI (NOT stale range1 CFI)
    expect(view.getCFI).toHaveBeenLastCalledWith(0, range2);
    const lookUpBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
      (b) => b.textContent?.includes("Look Up"),
    );
    expect(lookUpBtn).toBeTruthy();

    // If getCFI throws for the current range, never fall back to the stale cached CFI
    // (Highlight requires a valid CFI, so its swatch button is omitted while Look Up remains usable)
    view.getCFI.mockImplementationOnce(() => {
      throw new Error("detached range");
    });
    await act(async () => {
      iframeDoc.dispatchEvent(
        new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 60, clientY: 80 }),
      );
    });
    await flushAsync();
    const highlightBtn = container.querySelector<HTMLButtonElement>('button[title*="Yellow"]');
    expect(highlightBtn).toBeNull();
    const lookUpBtnAfterError = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
      (b) => b.textContent?.includes("Look Up"),
    );
    expect(lookUpBtnAfterError).toBeTruthy();
  });

  it("shows generic open-failed error screen when local book file is missing or unreadable and allows safe interaction and return to Library", async () => {
    const windowCloseSpy = vi.spyOn(window, "close").mockImplementation(() => {});
    const consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      testState.getBook.mockResolvedValue({
        id: "book-missing",
        title: "Missing Book",
        author: "Author",
        format: "epub",
        file_path: "/tmp/missing.epub",
        progress: 0,
        available: false,
      });
      testState.getAllSettings.mockResolvedValue({ reader_theme: "original" });

      await renderReader("/reader/book-missing");
      await flushAsync();

      expect(container.textContent).toContain("Couldn't open this book");
      expect(container.textContent).toContain("Back to Library");
      expect(container.textContent).not.toContain("iCloud");
      expect(testState.viewOpen).not.toHaveBeenCalled();
      expect(container.querySelector("foliate-view")).toBeNull();

      // Unmount and verify a fetch failure (HTTP 404) never mounts a partial foliate-view
      await act(async () => {
        root.unmount();
      });
      root = createRoot(container);
      vi.stubGlobal(
        "fetch",
        vi.fn(async () => ({ ok: false, status: 404, blob: async () => new Blob([]) })),
      );
      testState.getBook.mockResolvedValue({
        id: "book-404",
        title: "Missing File",
        author: "Author",
        format: "epub",
        file_path: "/tmp/gone.epub",
        progress: 0,
        available: true,
      });

      await renderReader("/reader/book-404");
      await flushAsync();

      expect(container.textContent).toContain("Couldn't open this book");
      expect(container.querySelector("foliate-view")).toBeNull();

      // Unmount and verify a view.open() parse failure disposes the partial view so
      // clicking the overlay, pressing arrow keys, and clicking Back to Library do not throw
      await act(async () => {
        root.unmount();
      });
      root = createRoot(container);
      vi.stubGlobal(
        "fetch",
        vi.fn(async () => ({ ok: true, status: 200, blob: async () => new Blob(["corrupt"]) })),
      );
      testState.getBook.mockResolvedValue({
        id: "book-corrupt",
        title: "Corrupt Book",
        author: "Author",
        format: "epub",
        file_path: "/tmp/corrupt.epub",
        progress: 0,
        available: true,
      });
      testState.viewOpen.mockRejectedValueOnce(new Error("corrupt archive"));

      await renderReader("/reader/book-corrupt");
      await flushAsync();

      expect(container.textContent).toContain("Couldn't open this book");
      expect(container.textContent).toContain("Back to Library");
      expect(container.textContent).not.toContain("iCloud");
      expect(container.querySelector("foliate-view")).toBeNull();

      // Arrow keys and clicking the error surface must not throw on an uninitialized view
      await act(async () => {
        document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true }));
        document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
        container.querySelector("main")?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
      });

      const backBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
        (b) => b.textContent?.includes("Back to Library"),
      );
      expect(backBtn).toBeTruthy();
      await act(async () => {
        backBtn!.click();
      });
      await flushAsync();

      expect(testState.focusWindow).toHaveBeenCalledWith("main");
      expect(windowCloseSpy).toHaveBeenCalledTimes(1);
    } finally {
      windowCloseSpy.mockRestore();
      consoleErrorSpy.mockRestore();
    }
  });

  it("keeps direct PdfViewer mounted across reading-mode updates, routes zoom/keyboard actions, and handles PDF open errors safely", async () => {
    const pdfBook = {
      id: "pdf-race",
      title: "Race PDF",
      author: "Author",
      format: "pdf",
      file_path: "/tmp/race.pdf",
      pages: 10,
      progress: 0,
      status: "reading",
      current_cfi: null,
      available: true,
    };

    let resolveSettings!: (v: Record<string, string>) => void;
    testState.getBook.mockResolvedValue(pdfBook);
    testState.getAllSettings.mockReturnValueOnce(
      new Promise((resolve) => {
        resolveSettings = resolve;
      }),
    );

    await renderReader("/reader/pdf-race");
    await flushAsync();

    expect(container.querySelector("foliate-view")).toBeNull();
    expect(testState.pdfViewerMountCount).toBe(1);
    expect(container.querySelector('[data-testid="pdf-viewer"]')?.getAttribute("data-reading-mode")).toBe("scrolling");

    // Settings resolve with paginated mode — PdfViewer updates props in place without remounting
    await act(async () => {
      resolveSettings({ reading_mode: "paginated" });
    });
    await flushAsync();

    expect(testState.pdfViewerMountCount).toBe(1);
    expect(container.querySelector('[data-testid="pdf-viewer"]')?.getAttribute("data-reading-mode")).toBe("paginated");

    // Keyboard navigation and zoom controls route directly to PdfViewer handle
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "=", code: "Equal", metaKey: true, bubbles: true }));
    });
    expect(testState.pdfViewerHandle!.next).toHaveBeenCalledTimes(1);
    expect(testState.pdfViewerHandle!.setZoom).toHaveBeenCalledWith(110);

    // Triggering a PDF error unmounts PdfViewer, shows the error overlay, and keeps keys/clicks safe
    await act(async () => {
      testState.pdfViewerProps!.onError(new Error("corrupt pdf"));
    });
    await flushAsync();

    expect(container.querySelector('[data-testid="pdf-viewer"]')).toBeNull();
    expect(container.textContent).toContain("Couldn't open this book");
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true }));
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
      container.querySelector("main")?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
  });

  it("clears the PDF header chapter label when relocating to a pre-outline cover page (chapterIndex=-1)", async () => {
    testState.getBook.mockResolvedValue({
      id: "pdf-outline",
      title: "Budget Appendix",
      author: "OMB",
      format: "pdf",
      file_path: "/tmp/budget.pdf",
      pages: 100,
      progress: 0,
      status: "reading",
      current_cfi: null,
      available: true,
    });
    testState.getAllSettings.mockResolvedValue({ reading_mode: "scrolling", page_columns: "1" });

    await renderReader("/reader/pdf-outline");
    await flushAsync();

    await act(async () => {
      testState.pdfViewerProps!.onReady({
        chapters: [
          { title: "Legislative Branch", href: "pdf:dest:1", targetHref: "pdf:dest:1", depth: 0 },
          { title: "Judicial Branch", href: "pdf:dest:2", targetHref: "pdf:dest:2", depth: 0 },
        ],
        pageCount: 100,
        resolveSavedItemPages: async () => new Map(),
      });
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p53",
        fraction: 0.52,
        pageInfo: { current: 53, total: 100 },
        spreadRange: { start: 53, end: 53 },
        chapterIndex: 1,
        timeLeftMinutes: null,
      });
    });

    const header = container.querySelector("header")!;
    expect(header.textContent).toContain("Judicial Branch");
    expect(header.textContent).toContain("Page 53 of 100");

    // Returning to cover page emits chapterIndex: -1 and clears the stale chapter label
    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p1",
        fraction: 0,
        pageInfo: { current: 1, total: 100 },
        spreadRange: { start: 1, end: 1 },
        chapterIndex: -1,
        timeLeftMinutes: null,
      });
    });

    expect(header.textContent).not.toContain("Judicial Branch");
    expect(header.textContent).toContain("Page 1 of 100");
  });

  it("renders PDF without viewport-wide z-10 overlays, inherits global pdf_adapt_page_colors, persists per-book override, and triggers redrawAnnotations", async () => {
    testState.getBook.mockResolvedValue({
      id: "pdf-theme-1",
      title: "Visual Field Guide",
      author: "Naturalist",
      format: "pdf",
      file_path: "/tmp/field-guide.pdf",
      pages: 12,
      progress: 0,
      status: "reading",
      current_cfi: null,
      available: true,
    });
    testState.getAllSettings.mockResolvedValue({
      reader_theme: "dark",
      pdf_adapt_page_colors: "false",
    });

    await renderReader("/reader/pdf-theme-1");
    await flushAsync();

    // No legacy z-10 blend overlays over the PDF stage
    const main = container.querySelector("main")!;
    expect(main.querySelectorAll(".z-10.pointer-events-none")).toHaveLength(0);
    expect(main.style.backgroundColor).toBe("rgb(15, 14, 13)"); // #0F0E0D dark gutter

    // Inherited global pdf_adapt_page_colors="false" without recording a per-book override
    expect(testState.pdfViewerProps?.theme).toBe("dark");
    expect(testState.pdfViewerProps?.adaptPdfColors).toBe(false);
    const storedBeforeOverride = JSON.parse(
      localStorage.getItem("reader-settings-pdf-theme-1") ?? "{}",
    ) as Record<string, unknown>;
    expect(storedBeforeOverride).not.toHaveProperty("pdfAdaptPageColors");

    // Live global settings-changed updates a book with no per-book override
    testState.getAllSettings.mockResolvedValue({
      reader_theme: "dark",
      pdf_adapt_page_colors: "true",
    });
    await act(async () => {
      testState.listenCallbacks.get("settings-changed")?.({ payload: null });
    });
    await flushAsync();
    expect(testState.pdfViewerProps?.adaptPdfColors).toBe(true);

    // Open Aa popover and toggle Adapt page colors OFF -> persists per-book override & redraws annotations
    testState.pdfViewerHandle!.redrawAnnotations.mockClear();
    const aaBtn = container.querySelector<HTMLButtonElement>('button[aria-label="Typography"]')!;
    await act(async () => {
      aaBtn.click();
    });
    const adaptSwitch = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Adapt page colors"]',
    )!;
    expect(adaptSwitch).not.toBeNull();
    expect(adaptSwitch.getAttribute("aria-checked")).toBe("true");

    await act(async () => {
      adaptSwitch.click();
    });
    await flushAsync();

    expect(testState.pdfViewerProps?.adaptPdfColors).toBe(false);
    expect(testState.pdfViewerHandle!.redrawAnnotations).toHaveBeenCalled();
    const storedAfterOverride = JSON.parse(
      localStorage.getItem("reader-settings-pdf-theme-1") ?? "{}",
    ) as Record<string, unknown>;
    expect(storedAfterOverride.pdfAdaptPageColors).toBe(false);

    // Subsequent global settings-changed does NOT clobber the explicit per-book override
    testState.getAllSettings.mockResolvedValue({
      reader_theme: "dark",
      pdf_adapt_page_colors: "true",
    });
    await act(async () => {
      testState.listenCallbacks.get("settings-changed")?.({ payload: null });
    });
    await flushAsync();
    expect(testState.pdfViewerProps?.adaptPdfColors).toBe(false);

    // Switching theme to Sepia updates gutter color and triggers redrawAnnotations
    testState.pdfViewerHandle!.redrawAnnotations.mockClear();
    const sepiaBtn = Array.from(container.querySelectorAll("button")).find((el) =>
      el.textContent?.includes("Sepia"),
    )!;
    await act(async () => {
      sepiaBtn.click();
    });
    await flushAsync();
    expect(testState.pdfViewerProps?.theme).toBe("paper");
    expect(main.style.backgroundColor).toBe("rgb(234, 224, 204)"); // #EAE0CC sepia gutter
    expect(testState.pdfViewerHandle!.redrawAnnotations).toHaveBeenCalled();
  });

  it("captures settings-changed during deferred getBook load and drops out-of-order refreshes while preserving explicit book overrides", async () => {
    let resolveBook!: (b: Record<string, unknown>) => void;
    testState.getBook.mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveBook = resolve;
        }),
    );

    let resolveRefreshA!: (s: Record<string, string>) => void;
    let resolveRefreshB!: (s: Record<string, string>) => void;
    let settingsCall = 0;
    testState.getAllSettings.mockImplementation(() => {
      settingsCall += 1;
      if (settingsCall === 1) {
        return Promise.resolve({ reader_theme: "dark", pdf_adapt_page_colors: "true" });
      }
      if (settingsCall === 2) {
        return new Promise<Record<string, string>>((resolve) => {
          resolveRefreshA = resolve;
        });
      }
      return new Promise<Record<string, string>>((resolve) => {
        resolveRefreshB = resolve;
      });
    });

    await renderReader("/reader/pdf-deferred-1");
    await flushAsync();

    // getBook is still pending, yet settings-changed listener is already subscribed.
    expect(testState.listenCallbacks.has("settings-changed")).toBe(true);

    // Fire two overlapping settings-changed events while getBook is still pending.
    await act(async () => {
      testState.listenCallbacks.get("settings-changed")?.({ payload: null });
      testState.listenCallbacks.get("settings-changed")?.({ payload: null });
    });
    expect(settingsCall).toBe(3);

    // Newer refresh B resolves first with "false", then older stale refresh A resolves with "true".
    await act(async () => {
      resolveRefreshB({ reader_theme: "dark", pdf_adapt_page_colors: "false" });
    });
    await flushAsync();
    await act(async () => {
      resolveRefreshA({ reader_theme: "dark", pdf_adapt_page_colors: "true" });
    });
    await flushAsync();

    // Now resolve getBook -> PdfViewer opens with latest "false" (neither missed nor reverted by stale A).
    await act(async () => {
      resolveBook({
        id: "pdf-deferred-1",
        title: "Deferred Book",
        author: "Author",
        format: "pdf",
        file_path: "/tmp/deferred.pdf",
        pages: 10,
        progress: 0,
        status: "reading",
        current_cfi: null,
        available: true,
      });
    });
    await flushAsync();

    expect(testState.pdfViewerProps?.theme).toBe("dark");
    expect(testState.pdfViewerProps?.adaptPdfColors).toBe(false);

    // Explicit per-book override stays authoritative across deferred load + settings-changed.
    await act(async () => {
      root.unmount();
    });
    localStorage.setItem(
      "reader-settings-pdf-deferred-override",
      JSON.stringify({ theme: "dark", pdfAdaptPageColors: true }),
    );
    let resolveBook2!: (b: Record<string, unknown>) => void;
    testState.getBook.mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveBook2 = resolve;
        }),
    );
    testState.getAllSettings.mockResolvedValue({
      reader_theme: "dark",
      pdf_adapt_page_colors: "false",
    });

    root = createRoot(container);
    await renderReader("/reader/pdf-deferred-override");
    await flushAsync();
    await act(async () => {
      testState.listenCallbacks.get("settings-changed")?.({ payload: null });
    });
    await flushAsync();
    await act(async () => {
      resolveBook2({
        id: "pdf-deferred-override",
        title: "Override Book",
        author: "Author",
        format: "pdf",
        file_path: "/tmp/override.pdf",
        pages: 10,
        progress: 0,
        status: "reading",
        current_cfi: null,
        available: true,
      });
    });
    await flushAsync();

    expect(testState.pdfViewerProps?.adaptPdfColors).toBe(true);
  });

  it("preserves an in-session Adapt page colors toggle made after getBook resolves while initial getAllSettings is still pending", async () => {
    localStorage.setItem(
      "reader-settings-pdf-early-toggle",
      JSON.stringify({ theme: "dark" }),
    );
    testState.getBook.mockResolvedValue({
      id: "pdf-early-toggle",
      title: "Early Toggle Guide",
      author: "Author",
      format: "pdf",
      file_path: "/tmp/early-toggle.pdf",
      pages: 10,
      progress: 0,
      status: "reading",
      current_cfi: null,
      available: true,
    });
    let resolveInitialSettings!: (s: Record<string, string>) => void;
    testState.getAllSettings.mockImplementation(
      () =>
        new Promise<Record<string, string>>((resolve) => {
          resolveInitialSettings = resolve;
        }),
    );

    await renderReader("/reader/pdf-early-toggle");
    await flushAsync();

    // getBook finished so Aa is interactive, while initial getAllSettings is still pending.
    expect(testState.pdfViewerProps?.theme).toBe("dark");
    expect(testState.pdfViewerProps?.adaptPdfColors).toBe(true);

    const aaBtn = container.querySelector<HTMLButtonElement>('button[aria-label="Typography"]')!;
    await act(async () => {
      aaBtn.click();
    });
    const adaptSwitch = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Adapt page colors"]',
    )!;
    expect(adaptSwitch.getAttribute("aria-checked")).toBe("true");

    // User toggles Adapt OFF before getAllSettings finishes.
    await act(async () => {
      adaptSwitch.click();
    });
    await flushAsync();
    expect(adaptSwitch.getAttribute("aria-checked")).toBe("false");
    expect(testState.pdfViewerProps?.adaptPdfColors).toBe(false);

    // Initial getAllSettings now resolves with global default ON ("true").
    await act(async () => {
      resolveInitialSettings({ reader_theme: "dark", pdf_adapt_page_colors: "true" });
    });
    await flushAsync();

    // The explicit in-session choice must remain OFF, persist to localStorage, and survive later global events.
    expect(adaptSwitch.getAttribute("aria-checked")).toBe("false");
    expect(testState.pdfViewerProps?.adaptPdfColors).toBe(false);
    const persisted = JSON.parse(
      localStorage.getItem("reader-settings-pdf-early-toggle") ?? "{}",
    ) as Record<string, unknown>;
    expect(persisted.pdfAdaptPageColors).toBe(false);

    testState.getAllSettings.mockResolvedValue({
      reader_theme: "dark",
      pdf_adapt_page_colors: "true",
    });
    await act(async () => {
      testState.listenCallbacks.get("settings-changed")?.({ payload: null });
    });
    await flushAsync();
    expect(testState.pdfViewerProps?.adaptPdfColors).toBe(false);
  });

  it("forwards initialLayout flag for PDF and EPUB opens/reflows and clears it on deliberate navigation", async () => {
    // 1. PDF initial layout vs deliberate navigation
    testState.getBook.mockResolvedValue({
      id: "pdf-fin-1",
      title: "Finished PDF",
      author: "Author",
      format: "pdf",
      file_path: "/tmp/fin.pdf",
      pages: 100,
      progress: 100,
      status: "finished",
      current_cfi: null,
      available: true,
    });
    testState.getAllSettings.mockResolvedValue({});

    await renderReader("/reader/pdf-fin-1");
    await flushAsync();

    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p100",
        fraction: 1,
        pageInfo: { current: 100, total: 100 },
        isInitialLayout: true,
      });
    });
    expect(testState.updateReadingProgress).toHaveBeenLastCalledWith(
      "pdf-fin-1",
      100,
      "pdf:v1:p100",
      true,
      "sess-test-pdf-fin-1",
    );
    expect(testState.updateBookStatus).not.toHaveBeenCalled();

    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p99",
        fraction: 0.99,
        pageInfo: { current: 99, total: 100 },
      });
    });
    expect(testState.updateReadingProgress).toHaveBeenLastCalledWith(
      "pdf-fin-1",
      99,
      "pdf:v1:p99",
      false,
      "sess-test-pdf-fin-1",
    );

    // 2. EPUB initial view.init() relocate + anchor reflow vs deliberate page turn
    await act(async () => {
      root.unmount();
    });
    testState.updateReadingProgress.mockClear();
    testState.getBook.mockResolvedValue({
      id: "epub-fin-1",
      title: "Finished EPUB",
      author: "Author",
      format: "epub",
      file_path: "/tmp/fin.epub",
      pages: 10,
      progress: 100,
      status: "finished",
      current_cfi: null,
      available: true,
    });
    testState.viewInit.mockImplementationOnce(async () => {
      const viewEl = container.querySelector("foliate-view")!;
      viewEl.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0, cfi: "epubcfi(/6/4!/4/2)", reason: "navigation" },
        }),
      );
    });

    root = createRoot(container);
    await renderReader("/reader/epub-fin-1");
    await flushAsync();

    // Initial relocate during view.init() is tagged initialLayout = true.
    expect(testState.updateReadingProgress).toHaveBeenLastCalledWith(
      "epub-fin-1",
      0,
      "epubcfi(/6/4!/4/2)",
      true,
      "sess-test-epub-fin-1",
    );

    const viewEl = container.querySelector("foliate-view")!;
    // Anchor reflow after init stays initialLayout = true.
    await act(async () => {
      viewEl.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.01, cfi: "epubcfi(/6/4!/4/2/1:4)", reason: "anchor" },
        }),
      );
    });
    expect(testState.updateReadingProgress).toHaveBeenLastCalledWith(
      "epub-fin-1",
      1,
      "epubcfi(/6/4!/4/2/1:4)",
      true,
      "sess-test-epub-fin-1",
    );

    // Deliberate page turn clears initialLayout = false.
    await act(async () => {
      viewEl.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.05, cfi: "epubcfi(/6/4!/4/8)", reason: "page" },
        }),
      );
    });
    expect(testState.updateReadingProgress).toHaveBeenLastCalledWith(
      "epub-fin-1",
      5,
      "epubcfi(/6/4!/4/8)",
      false,
      "sess-test-epub-fin-1",
    );

    // 3. One-page chapter turn in foliate-js (paginator.js:995-1014):
    // `view.load()` updates `#index` and fires `onExpand -> #scrollToAnchor`
    // (`reason = "anchor"`) at chapter 2's CFI BEFORE `scrollToAnchor(0)`
    // emits `reason = "navigation"` at that exact SAME chapter 2 CFI.
    // The `"anchor"` stays initialLayout = true, the immediately following
    // `"navigation"` MUST be initialLayout = false, and a later `"anchor"`
    // reflow MUST stay initialLayout = true.
    await act(async () => {
      root.unmount();
    });
    testState.updateReadingProgress.mockClear();
    testState.getBook.mockResolvedValue({
      id: "epub-chapter-turn-1",
      title: "One-Page Chapter EPUB",
      author: "Author",
      format: "epub",
      file_path: "/tmp/chapter-turn.epub",
      pages: 8,
      progress: 0,
      status: "unread",
      current_cfi: null,
      available: true,
    });

    let paginatorEl: HTMLDivElement | null = null;
    testState.viewOpen.mockImplementationOnce(async () => {
      const viewEl2 = container.querySelector("foliate-view") as MockFoliateView;
      const paginator = document.createElement("div");
      Object.assign(paginator, {
        setAttribute: vi.fn(),
        setStyles: vi.fn(),
        getContents: () => [],
      });
      paginatorEl = paginator;
      viewEl2.renderer = paginator as unknown as MockFoliateView["renderer"];
      // Mirrors public/foliate-js/view.js:268 + #onRelocate stripping `reason`.
      paginator.addEventListener("relocate", (ev: Event) => {
        const d = (ev as CustomEvent).detail;
        viewEl2.dispatchEvent(
          new CustomEvent("relocate", {
            detail: { fraction: d.fraction, cfi: d.cfi },
          }),
        );
      });
    });
    testState.viewInit.mockImplementationOnce(async () => {
      paginatorEl!.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0, cfi: "epubcfi(/6/2!/4/2)", reason: "navigation" },
        }),
      );
    });

    root = createRoot(container);
    await renderReader("/reader/epub-chapter-turn-1");
    await flushAsync();

    // Init relocate at chapter 1 is tagged initialLayout = true.
    expect(testState.updateReadingProgress).toHaveBeenLastCalledWith(
      "epub-chapter-turn-1",
      0,
      "epubcfi(/6/2!/4/2)",
      true,
      "sess-test-epub-chapter-turn-1",
    );

    // Unreasoned duplicate relocate at initial chapter 1 CFI stays initialLayout = true.
    await act(async () => {
      paginatorEl!.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0, cfi: "epubcfi(/6/2!/4/2)" },
        }),
      );
    });
    expect(testState.updateReadingProgress).toHaveBeenLastCalledWith(
      "epub-chapter-turn-1",
      0,
      "epubcfi(/6/2!/4/2)",
      true,
      "sess-test-epub-chapter-turn-1",
    );

    // Chapter 2 `onExpand` emits `"anchor"` at chapter 2 13% CFI BEFORE explicit navigation.
    await act(async () => {
      paginatorEl!.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.13, cfi: "epubcfi(/6/4!/4/2)", reason: "anchor" },
        }),
      );
    });
    expect(testState.updateReadingProgress).toHaveBeenLastCalledWith(
      "epub-chapter-turn-1",
      13,
      "epubcfi(/6/4!/4/2)",
      true,
      "sess-test-epub-chapter-turn-1",
    );

    // Immediately following `"navigation"` to that exact SAME chapter 2 13% CFI MUST persist (false)!
    await act(async () => {
      paginatorEl!.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.13, cfi: "epubcfi(/6/4!/4/2)", reason: "navigation" },
        }),
      );
    });
    expect(testState.updateReadingProgress).toHaveBeenLastCalledWith(
      "epub-chapter-turn-1",
      13,
      "epubcfi(/6/4!/4/2)",
      false,
      "sess-test-epub-chapter-turn-1",
    );

    // Later reflow (`"anchor"`) on chapter 2 stays initialLayout = true.
    await act(async () => {
      paginatorEl!.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.13, cfi: "epubcfi(/6/4!/4/2)", reason: "anchor" },
        }),
      );
    });
    expect(testState.updateReadingProgress).toHaveBeenLastCalledWith(
      "epub-chapter-turn-1",
      13,
      "epubcfi(/6/4!/4/2)",
      true,
      "sess-test-epub-chapter-turn-1",
    );
  });

  it("waits cleanly when a synced book is downloading, auto-opens on arrival while waiting, and ignores late events after unmount", async () => {
    let bookAvailable = false;
    testState.getAllSettings.mockResolvedValue({});
    testState.getBook.mockImplementation(async () => ({
      id: "book-sync-wait",
      title: "Cloud Book",
      author: "Author",
      format: "epub",
      file_path: "/tmp/cloud.epub",
      progress: 14,
      status: "reading",
      current_cfi: "epubcfi(/6/4!/2/1:0)",
      available: bookAvailable,
    }));
    testState.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "sync_open_reading_session") {
        if (!bookAvailable) {
          return {
            opened: false,
            sessionId: null,
            bookAvailability: "downloading",
            coverAvailability: "downloading",
            errorCode: null,
            position: { status: "reading", progress: 14, locator: "epubcfi(/6/4!/2/1:0)" },
            positions: null,
            survival: null,
          };
        }
        return {
          opened: true,
          sessionId: "sess-arrived-1",
          bookAvailability: "ready",
          coverAvailability: "ready",
          errorCode: null,
          position: { status: "reading", progress: 14, locator: "epubcfi(/6/4!/2/1:0)" },
          positions: {
            bookId: "book-sync-wait",
            stateToken: "st1.ready",
            hasConflict: false,
            allVersionTokens: ["v1.a"],
            options: [],
          },
          survival: null,
        };
      }
      if (cmd === "library_sync_get_status") {
        return { controlsEnabled: true, state: "syncing" };
      }
      return [];
    });

    await renderReader("/reader/book-sync-wait");
    await flushAsync();

    // Waiting state rendered; foliate viewer NOT initialized yet
    expect(container.querySelector('[data-testid="book-waiting-view"]')).not.toBeNull();
    expect(container.textContent).toContain("Downloading this book");
    expect(testState.viewOpen).not.toHaveBeenCalled();

    // File arrives via sync:library-updated while reader is still mounted -> transitions to open!
    bookAvailable = true;
    const syncCb = testState.listenCallbacks.get("sync:library-updated");
    expect(syncCb).toBeDefined();
    await act(async () => {
      syncCb?.({ payload: { bookFileIds: ["book-sync-wait"] } });
    });
    await flushAsync();

    expect(container.querySelector('[data-testid="book-waiting-view"]')).toBeNull();
    expect(testState.viewOpen).toHaveBeenCalledTimes(1);

    // Unmounting closes session cleanly and unregisters listener (no popup after leaving)
    await act(async () => {
      root.unmount();
    });
    await flushAsync();
    expect(testState.invoke).toHaveBeenCalledWith("sync_close_reading_session", {
      sessionId: "sess-arrived-1",
    });
  });

  it("never jumps an open reader on remote position updates, resolves chosen position, and passes sessionId on turns", async () => {
    testState.getAllSettings.mockResolvedValue({});
    testState.getBook.mockResolvedValue({
      id: "book-pos-conflict",
      title: "Conflict Book",
      author: "Author",
      format: "epub",
      file_path: "/tmp/conflict.epub",
      progress: 20,
      status: "reading",
      current_cfi: "epubcfi(/6/6!/2/1:0)",
      available: true,
    });

    let remoteConflictArrived = false;
    const conflictState = {
      bookId: "book-pos-conflict",
      stateToken: "st1.conflict-2",
      hasConflict: true,
      allVersionTokens: ["v1.a", "v1.b"],
      options: [
        {
          status: "reading",
          progress: 20,
          locator: "epubcfi(/6/6!/2/1:0)",
          versionTokens: ["v1.a"],
          isProjected: true,
          isCurrentSession: true,
          origin: "this_device",
        },
        {
          status: "reading",
          progress: 68,
          locator: "epubcfi(/6/14!/2/1:0)",
          versionTokens: ["v1.b"],
          isProjected: false,
          isCurrentSession: false,
          origin: "other_device",
        },
      ],
    };

    testState.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "sync_open_reading_session") {
        return {
          opened: true,
          sessionId: "sess-pos-1",
          bookAvailability: "ready",
          coverAvailability: "ready",
          errorCode: null,
          position: { status: "reading", progress: 20, locator: "epubcfi(/6/6!/2/1:0)" },
          positions: {
            bookId: "book-pos-conflict",
            stateToken: "st1.single",
            hasConflict: false,
            allVersionTokens: ["v1.a"],
            options: [conflictState.options[0]],
          },
          survival: null,
        };
      }
      if (cmd === "sync_get_reading_positions") {
        return remoteConflictArrived ? conflictState : { ...conflictState, hasConflict: false };
      }
      if (cmd === "sync_resolve_reading_position") {
        return {
          status: "resolved",
          position: { status: "reading", progress: 68, locator: "epubcfi(/6/14!/2/1:0)" },
          positions: {
            bookId: "book-pos-conflict",
            stateToken: "st1.resolved",
            hasConflict: false,
            allVersionTokens: ["v1.c"],
            options: [conflictState.options[1]],
          },
        };
      }
      if (cmd === "sync_get_book_states") {
        return [];
      }
      return [];
    });

    await renderReader("/reader/book-pos-conflict");
    await flushAsync();

    // Opening uses projected locator; viewInit called once, no jump yet
    expect(testState.viewOpen).toHaveBeenCalledTimes(1);
    expect(container.querySelector('[data-testid="reader-positions-trigger"]')).toBeNull();
    testState.viewGoTo.mockClear();

    // Remote position arrives while reader is open: MUST NOT jump open viewer!
    remoteConflictArrived = true;
    const syncCb = testState.listenCallbacks.get("sync:library-updated");
    await act(async () => {
      syncCb?.({ payload: { bookIds: ["book-pos-conflict"] } });
    });
    await flushAsync();

    expect(testState.viewOpen).toHaveBeenCalledTimes(1);
    expect(testState.viewGoTo).not.toHaveBeenCalled();

    // Position trigger appears cleanly in bottom pill; open picker and choose remote 68%
    const trigger = container.querySelector<HTMLButtonElement>(
      '[data-testid="reader-positions-trigger"]',
    );
    expect(trigger?.textContent).toContain("2 positions");
    await act(async () => {
      trigger!.click();
    });
    const radios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    expect(radios).toHaveLength(2);
    await act(async () => {
      radios[1].click();
    });
    const confirmBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Use this position"),
    );
    await act(async () => {
      confirmBtn!.click();
    });
    await flushAsync();

    expect(testState.invoke).toHaveBeenCalledWith("sync_resolve_reading_position", {
      bookId: "book-pos-conflict",
      sessionId: "sess-pos-1",
      status: "reading",
      progress: 68,
      locator: "epubcfi(/6/14!/2/1:0)",
      shownVersionTokens: ["v1.a", "v1.b"],
      expectedStateToken: "st1.conflict-2",
    });
    expect(testState.viewGoTo).toHaveBeenCalledWith("epubcfi(/6/14!/2/1:0)");
    expect(container.querySelector('[data-testid="reader-positions-trigger"]')).toBeNull();

    // Programmatic goTo echo at the chosen locator is suppressed (no echo write)
    testState.updateReadingProgress.mockClear();
    const viewEl = container.querySelector("foliate-view");
    await act(async () => {
      viewEl?.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.68, cfi: "epubcfi(/6/14!/2/1:0)", reason: "navigation" },
        }),
      );
    });
    await flushAsync();
    expect(testState.updateReadingProgress).not.toHaveBeenCalled();

    // A genuine user page turn to a new locator passes sessionId through updateReadingProgress
    await act(async () => {
      viewEl?.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.72, cfi: "epubcfi(/6/16!/2/1:0)", reason: "page" },
        }),
      );
    });
    await flushAsync();
    expect(testState.updateReadingProgress).toHaveBeenCalledWith(
      "book-pos-conflict",
      72,
      "epubcfi(/6/16!/2/1:0)",
      false,
      "sess-pos-1",
    );
  });

  it("submits rapid turns and close immediately before first reply resolves and ignores post-close callbacks", async () => {
    testState.getAllSettings.mockResolvedValue({});
    testState.getBook.mockResolvedValue({
      id: "book-rapid-quit",
      title: "Rapid Quit",
      author: "Author",
      format: "epub",
      file_path: "/tmp/rapid.epub",
      progress: 10,
      status: "reading",
      current_cfi: "epubcfi(/6/2!)",
      available: true,
    });

    // Defer the very first updateReadingProgress reply so it stays unresolved across turns 2, 3, and pagehide!
    let resolveTurn1!: () => void;
    testState.updateReadingProgress.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          resolveTurn1 = resolve;
        }),
    );

    await renderReader("/reader/book-rapid-quit");
    await flushAsync();
    testState.updateReadingProgress.mockClear();

    const viewEl = container.querySelector("foliate-view")!;
    await act(async () => {
      viewEl.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.2, cfi: "epubcfi(/6/4!)", reason: "page" },
        }),
      );
      viewEl.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.3, cfi: "epubcfi(/6/6!)", reason: "page" },
        }),
      );
      viewEl.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.4, cfi: "epubcfi(/6/8!)", reason: "page" },
        }),
      );
      window.dispatchEvent(new Event("pagehide"));
    });

    // All 3 turns AND close must ALREADY have been submitted immediately without waiting for turn 1!
    expect(testState.updateReadingProgress).toHaveBeenCalledTimes(3);
    expect(testState.updateReadingProgress).toHaveBeenNthCalledWith(
      1,
      "book-rapid-quit",
      20,
      "epubcfi(/6/4!)",
      false,
      "sess-test-book-rapid-quit",
    );
    expect(testState.updateReadingProgress).toHaveBeenNthCalledWith(
      3,
      "book-rapid-quit",
      40,
      "epubcfi(/6/8!)",
      false,
      "sess-test-book-rapid-quit",
    );
    expect(testState.invoke).toHaveBeenCalledWith("sync_close_reading_session", {
      sessionId: "sess-test-book-rapid-quit",
    });

    // Any late callback after pagehide MUST be ignored (no sessionless writes)!
    await act(async () => {
      viewEl.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { fraction: 0.5, cfi: "epubcfi(/6/10!)", reason: "page" },
        }),
      );
    });
    expect(testState.updateReadingProgress).toHaveBeenCalledTimes(3);
    resolveTurn1?.();
  });

  it("fails safely on open error, drops reverse-completing overlapping opens, and aborts retry after unmount", async () => {
    testState.getAllSettings.mockResolvedValue({});
    testState.getBook.mockResolvedValue({
      id: "book-err-open",
      title: "Error Open",
      author: "Author",
      format: "epub",
      file_path: "/tmp/err.epub",
      progress: 0,
      status: "unread",
      available: true,
    });
    testState.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "sync_open_reading_session") {
        throw new Error("verification error");
      }
      return [];
    });

    await renderReader("/reader/book-err-open");
    await flushAsync();
    // MUST fail safely: viewer never opened, never flipped Unread -> Reading!
    expect(testState.viewOpen).not.toHaveBeenCalled();
    expect(testState.updateBookStatus).not.toHaveBeenCalled();
    expect(container.textContent).toContain("Couldn't open this book");

    // Overlapping opens completing in reverse order: pending open A completes AFTER open B opened!
    await act(async () => {
      root.unmount();
    });
    root = createRoot(container);
    testState.viewOpen.mockClear();
    testState.invoke.mockReset();

    let openCallCount = 0;
    let resolvePendingA!: (v: unknown) => void;
    testState.getBook.mockResolvedValue({
      id: "book-race",
      title: "Race Book",
      author: "Author",
      format: "epub",
      file_path: "/tmp/race.epub",
      progress: 10,
      status: "reading",
      available: false,
    });
    testState.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "sync_open_reading_session") {
        openCallCount += 1;
        if (openCallCount === 1) {
          return {
            opened: false,
            sessionId: null,
            bookAvailability: "downloading",
            coverAvailability: "ready",
            errorCode: null,
            position: null,
            positions: null,
            survival: null,
          };
        }
        if (openCallCount === 2) {
          return await new Promise((resolve) => {
            resolvePendingA = resolve;
          });
        }
        return {
          opened: true,
          sessionId: "sess-winner-B",
          bookAvailability: "ready",
          coverAvailability: "ready",
          errorCode: null,
          position: { status: "reading", progress: 10, locator: "epubcfi(/6/2!)" },
          positions: null,
          survival: null,
        };
      }
      if (cmd === "library_sync_get_status") {
        return { controlsEnabled: true, state: "syncing" };
      }
      return [];
    });

    await renderReader("/reader/book-race");
    await flushAsync();
    expect(container.querySelector('[data-testid="book-waiting-view"]')).not.toBeNull();

    const syncLibCb = testState.listenCallbacks.get("sync:library-updated");
    const syncStatusCb = testState.listenCallbacks.get("sync:status-changed");
    // Fire open A (hangs) and then open B (resolves immediately with sess-winner-B)
    await act(async () => {
      syncLibCb?.({ payload: { bookFileIds: ["book-race"] } });
    });
    await act(async () => {
      syncStatusCb?.({ payload: {} });
    });
    await flushAsync();
    expect(container.querySelector('[data-testid="book-waiting-view"]')).toBeNull();

    // Now resolve stale open A with an earlier session -> MUST be discarded & closed, never replacing winner B!
    await act(async () => {
      resolvePendingA({
        opened: true,
        sessionId: "sess-stale-A",
        bookAvailability: "ready",
        coverAvailability: "ready",
        errorCode: null,
        position: { status: "reading", progress: 10, locator: "epubcfi(/6/2!)" },
        positions: null,
        survival: null,
      });
    });
    await flushAsync();
    expect(testState.invoke).toHaveBeenCalledWith("sync_close_reading_session", {
      sessionId: "sess-stale-A",
    });

    // Unmount during retryLibrarySyncBook -> MUST NOT call sync_open_reading_session after unmount!
    await act(async () => {
      root.unmount();
    });
    root = createRoot(container);
    testState.invoke.mockReset();
    let resolveRetry!: () => void;
    let openCallsAfterRetry = 0;
    testState.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "sync_open_reading_session") {
        openCallsAfterRetry += 1;
        return {
          opened: false,
          sessionId: null,
          bookAvailability: "failed",
          coverAvailability: "ready",
          errorCode: "verification_failed",
          position: null,
          positions: null,
          survival: null,
        };
      }
      if (cmd === "library_sync_get_status") {
        return { controlsEnabled: true, state: "up_to_date" };
      }
      if (cmd === "library_sync_retry_book") {
        return await new Promise<void>((resolve) => {
          resolveRetry = resolve;
        });
      }
      return [];
    });

    await renderReader("/reader/book-retry-close");
    await flushAsync();
    expect(openCallsAfterRetry).toBe(1);

    const retryBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Retry download"),
    )!;
    await act(async () => {
      retryBtn.click();
    });
    // Close reader while retry is still pending!
    await act(async () => {
      root.unmount();
    });
    await act(async () => {
      resolveRetry();
    });
    await flushAsync();
    expect(openCallsAfterRetry).toBe(1);
    root = createRoot(container);
  });

  it("isolates picker Left/Right navigation, preserves selection on duplicate events, suppresses reflowed goTo CFIs, and reconciles open-reader annotations", async () => {
    testState.getAllSettings.mockResolvedValue({});
    testState.getBook.mockResolvedValue({
      id: "book-picker-ann",
      title: "Picker & Annotations",
      author: "Author",
      format: "pdf",
      file_path: "/tmp/picker.pdf",
      pages: 100,
      progress: 20,
      status: "reading",
      current_cfi: "pdf:v1:p20",
      available: true,
    });

    let currentHighlights = [
      {
        id: "hl-keep",
        book_id: "book-picker-ann",
        cfi_range: "pdf:v1:p20;r=20:1,1,10,10",
        color: "yellow",
        note: null,
        text_content: "Initial highlight",
        created_at: 1,
        updated_at: 1,
      },
      {
        id: "hl-del",
        book_id: "book-picker-ann",
        cfi_range: "pdf:v1:p20;r=20:20,20,30,30",
        color: "pink",
        note: null,
        text_content: "To be deleted remotely",
        created_at: 2,
        updated_at: 2,
      },
    ];

    const conflictPositions = {
      bookId: "book-picker-ann",
      stateToken: "st1.same",
      hasConflict: true,
      allVersionTokens: ["v1.a", "v1.b"],
      options: [
        {
          status: "reading",
          progress: 20,
          locator: "pdf:v1:p20",
          versionTokens: ["v1.a"],
          isProjected: true,
          isCurrentSession: true,
          origin: "this_device",
        },
        {
          status: "finished",
          progress: 100,
          locator: "pdf:v1:p100",
          versionTokens: ["v1.b"],
          isProjected: false,
          isCurrentSession: false,
          origin: "other_device",
        },
      ],
    };

    testState.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "sync_open_reading_session") {
        return {
          opened: true,
          sessionId: "sess-picker-1",
          bookAvailability: "ready",
          coverAvailability: "ready",
          errorCode: null,
          position: { status: "reading", progress: 20, locator: "pdf:v1:p20" },
          positions: conflictPositions,
          survival: null,
        };
      }
      if (cmd === "sync_get_reading_positions") {
        // Return a fresh object clone with the SAME stateToken (simulating duplicate notification!)
        return JSON.parse(JSON.stringify(conflictPositions));
      }
      if (cmd === "sync_resolve_reading_position") {
        return {
          status: "resolved",
          position: { status: "finished", progress: 100, locator: "pdf:v1:p100" },
          positions: {
            bookId: "book-picker-ann",
            stateToken: "st1.fin",
            hasConflict: false,
            allVersionTokens: ["v1.c"],
            options: [conflictPositions.options[1]],
          },
        };
      }
      if (cmd === "list_highlights") {
        return currentHighlights;
      }
      return [];
    });

    await renderReader("/reader/book-picker-ann");
    await flushAsync();

    // Open picker, press ArrowRight -> must NOT call pdfViewerHandle.next() or write progress!
    const trigger = container.querySelector<HTMLButtonElement>(
      '[data-testid="reader-positions-trigger"]',
    )!;
    await act(async () => {
      trigger.click();
    });
    const radios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    testState.pdfViewerHandle!.next.mockClear();
    testState.updateReadingProgress.mockClear();
    await act(async () => {
      radios[0].dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
    });
    expect(radios[1].getAttribute("aria-checked")).toBe("true");
    expect(testState.pdfViewerHandle!.next).not.toHaveBeenCalled();
    expect(testState.updateReadingProgress).not.toHaveBeenCalled();

    // Deliver duplicate sync:library-updated with same stateToken -> selection MUST stay on option 2!
    const syncCb = testState.listenCallbacks.get("sync:library-updated");
    await act(async () => {
      syncCb?.({ payload: { bookIds: ["book-picker-ann"] } });
    });
    await flushAsync();
    const radiosAfterDup = Array.from(
      container.querySelectorAll<HTMLButtonElement>('[role="radio"]'),
    );
    expect(radiosAfterDup[1].getAttribute("aria-checked")).toBe("true");

    // Clicking Later closes picker with ZERO turns or progress writes!
    const laterBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Later"),
    )!;
    await act(async () => {
      laterBtn.click();
    });
    expect(testState.updateReadingProgress).not.toHaveBeenCalled();

    // Reopen picker and confirm Finished (pdf:v1:p100), where goTo resolves asynchronously and
    // emits a DIFFERENT reflowed CFI (pdf:v1:p99) -> MUST NOT write progress or undo Finished!
    await act(async () => {
      trigger.click();
    });
    const radios2 = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    await act(async () => {
      radios2[1].click();
    });
    let resolveGoTo!: () => void;
    testState.pdfViewerHandle!.goTo.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          resolveGoTo = resolve;
        }),
    );
    const confirmBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Use this position"),
    )!;
    await act(async () => {
      confirmBtn.click();
    });
    await flushAsync();
    // Simulate reflowed different CFI arriving synchronously DURING goTo (as PdfViewer does)
    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p99",
        fraction: 0.99,
        pageInfo: { current: 99, total: 100 },
      });
      resolveGoTo();
    });
    await flushAsync();
    expect(testState.updateReadingProgress).not.toHaveBeenCalled();

    // Because PDF already emitted its in-flight relocate during goTo, the VERY NEXT real
    // user navigation immediately after goTo settles MUST be persisted (not swallowed)!
    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p98",
        fraction: 0.98,
        pageInfo: { current: 98, total: 100 },
      });
    });
    expect(testState.updateReadingProgress).toHaveBeenCalledWith(
      "book-picker-ann",
      98,
      "pdf:v1:p98",
      false,
      "sess-picker-1",
    );

    // Remote highlight add/recolor/delete reconciles open PDF viewer annotations without echo writes!
    testState.pdfViewerHandle!.addAnnotation.mockClear();
    testState.pdfViewerHandle!.deleteAnnotation.mockClear();
    currentHighlights = [
      {
        id: "hl-keep",
        book_id: "book-picker-ann",
        cfi_range: "pdf:v1:p20;r=20:1,1,10,10",
        color: "blue",
        note: null,
        text_content: "Initial highlight",
        created_at: 1,
        updated_at: 5,
      },
      {
        id: "hl-new",
        book_id: "book-picker-ann",
        cfi_range: "pdf:v1:p21;r=21:5,5,15,15",
        color: "green",
        note: null,
        text_content: "Added remotely",
        created_at: 6,
        updated_at: 6,
      },
    ];
    await act(async () => {
      syncCb?.({ payload: { highlightIds: ["hl-keep", "hl-del", "hl-new"] } });
    });
    await flushAsync();

    expect(testState.pdfViewerHandle!.deleteAnnotation).toHaveBeenCalledWith({
      value: "pdf:v1:p20;r=20:20,20,30,30",
    });
    expect(testState.pdfViewerHandle!.deleteAnnotation).toHaveBeenCalledWith({
      value: "pdf:v1:p20;r=20:1,1,10,10",
    });
    expect(testState.pdfViewerHandle!.addAnnotation).toHaveBeenCalledWith({
      value: "pdf:v1:p20;r=20:1,1,10,10",
      color: "blue",
      textContent: "Initial highlight",
    });
    expect(testState.pdfViewerHandle!.addAnnotation).toHaveBeenCalledWith({
      value: "pdf:v1:p21;r=21:5,5,15,15",
      color: "green",
      textContent: "Added remotely",
    });

    // Closing via pagehide closes the reading session cleanly after the immediate post-goTo turn
    await act(async () => {
      window.dispatchEvent(new Event("pagehide"));
    });
    expect(testState.invoke).toHaveBeenCalledWith("sync_close_reading_session", {
      sessionId: "sess-picker-1",
    });
  });

  it("closes positionPickerOpen and unlocks arrow keys when conflict disappears remotely, and drops reverse-order sync refresh replies", async () => {
    const book = {
      id: "book-conflict-clear",
      title: "Conflict Clear PDF",
      author: "Author",
      format: "pdf" as const,
      file_path: "/tmp/clear.pdf",
      pages: 100,
      progress: 20,
      status: "reading" as const,
      current_cfi: "pdf:v1:p20",
      available: true,
    };
    const conflictPositions = {
      bookId: "book-conflict-clear",
      stateToken: "st1.conflict-1",
      hasConflict: true,
      allVersionTokens: ["v1.a", "v1.b"],
      options: [
        {
          status: "reading",
          progress: 20,
          locator: "pdf:v1:p20",
          versionTokens: ["v1.a"],
          isProjected: true,
          isCurrentSession: true,
          origin: "this_device",
        },
        {
          status: "reading",
          progress: 60,
          locator: "pdf:v1:p60",
          versionTokens: ["v1.b"],
          isProjected: false,
          isCurrentSession: false,
          origin: "other_device",
        },
      ],
    };
    const resolvedPositions = {
      bookId: "book-conflict-clear",
      stateToken: "st1.resolved-2",
      hasConflict: false,
      allVersionTokens: ["v1.res"],
      options: [
        {
          status: "reading",
          progress: 20,
          locator: "pdf:v1:p20",
          versionTokens: ["v1.res"],
          isProjected: true,
          isCurrentSession: true,
          origin: "this_device",
        },
      ],
    };

    const pendingPosReads: Array<(val: unknown) => void> = [];
    testState.getBook.mockResolvedValue(book);
    testState.getAllSettings.mockResolvedValue({});
    testState.invoke.mockImplementation((cmd: string) => {
      if (cmd === "sync_open_reading_session") {
        return Promise.resolve({
          opened: true,
          sessionId: "sess-clear-1",
          bookAvailability: "ready",
          coverAvailability: "ready",
          errorCode: null,
          position: { status: "reading", progress: 20, locator: "pdf:v1:p20" },
          positions: conflictPositions,
          survival: null,
        });
      }
      if (cmd === "sync_get_reading_positions") {
        return new Promise((resolve) => {
          pendingPosReads.push(resolve);
        });
      }
      if (cmd === "sync_get_book_states") {
        return Promise.resolve([
          {
            bookId: "book-conflict-clear",
            bookAvailability: "ready",
            coverAvailability: "ready",
            errorCode: null,
            positionVariantCount: 1,
            hasPositionConflict: false,
            survival: null,
          },
        ]);
      }
      if (cmd === "list_highlights") return Promise.resolve([]);
      return Promise.resolve([]);
    });

    await renderReader("/reader/book-conflict-clear");
    await flushAsync();

    // Open the position picker so positionPickerOpenRef.current === true (ArrowRight blocked)
    const trigger = container.querySelector<HTMLButtonElement>(
      '[data-testid="reader-positions-trigger"]',
    )!;
    await act(async () => {
      trigger.click();
    });
    // Resolve the picker-open refresh with conflictPositions
    await act(async () => {
      pendingPosReads.shift()?.(conflictPositions);
    });
    await flushAsync();

    testState.pdfViewerHandle!.next.mockClear();
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
    });
    expect(testState.pdfViewerHandle!.next).not.toHaveBeenCalled();

    // Trigger TWO back-to-back sync:library-updated events:
    // Read #1 (stale conflict) will resolve LATE; Read #2 (resolved on peer!) resolves FIRST!
    const syncCb = testState.listenCallbacks.get("sync:library-updated");
    await act(async () => {
      syncCb?.({ payload: { bookIds: ["book-conflict-clear"] } });
      syncCb?.({ payload: { bookIds: ["book-conflict-clear"] } });
    });
    expect(pendingPosReads).toHaveLength(2);

    // Resolve NEWER Read #2 first with hasConflict: false -> closes picker & unlocks ArrowRight!
    await act(async () => {
      pendingPosReads[1](resolvedPositions);
    });
    await flushAsync();

    expect(container.querySelector('[data-testid="reader-positions-trigger"]')).toBeNull();
    testState.pdfViewerHandle!.next.mockClear();
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
    });
    expect(testState.pdfViewerHandle!.next).toHaveBeenCalledTimes(1);

    // Now resolve OLDER Read #1 late with conflictPositions -> MUST be discarded!
    await act(async () => {
      pendingPosReads[0](conflictPositions);
    });
    await flushAsync();

    expect(container.querySelector('[data-testid="reader-positions-trigger"]')).toBeNull();
  });

  it("pins HighlightToolbar deleteStateToken at display time, rejects delayed mismatched metadata, and refuses newer edits before delete click", async () => {
    const book = {
      id: "book-hl-pin",
      title: "Highlight Pin PDF",
      author: "Author",
      format: "pdf" as const,
      file_path: "/tmp/hl.pdf",
      pages: 100,
      progress: 10,
      status: "reading" as const,
      current_cfi: "pdf:v1:p10",
      available: true,
    };
    const hl = {
      id: "hl-pin-1",
      book_id: "book-hl-pin",
      cfi_range: "pdf:v1:p10;r=10:1,1,10,10",
      color: "yellow",
      note: "N1",
      text_content: "Pinned quote",
      created_at: 1,
      updated_at: 1,
    };

    const pendingMeta: Array<(rows: unknown[]) => void> = [];
    let highlightStateCalls = 0;
    let rejectDeleteAsStale = false;
    testState.getBook.mockResolvedValue(book);
    testState.getAllSettings.mockResolvedValue({});
    testState.invoke.mockImplementation((cmd: string) => {
      if (cmd === "sync_open_reading_session") {
        return Promise.resolve({
          opened: true,
          sessionId: "sess-hl-pin",
          bookAvailability: "ready",
          coverAvailability: "ready",
          errorCode: null,
          position: { status: "reading", progress: 10, locator: "pdf:v1:p10" },
          positions: null,
          survival: null,
        });
      }
      if (cmd === "list_highlights") return Promise.resolve([hl]);
      if (cmd === "sync_get_highlight_states") {
        highlightStateCalls += 1;
        return new Promise((resolve) => {
          pendingMeta.push(resolve);
        });
      }
      if (cmd === "remove_highlight") {
        if (rejectDeleteAsStale) {
          return Promise.reject(new Error("sync_error:delete_stale"));
        }
        return Promise.resolve(null);
      }
      return Promise.resolve([]);
    });

    await renderReader("/reader/book-hl-pin");
    await flushAsync();

    // Case A: Open HighlightToolbar with delayed metadata that arrives mismatched (N2 instead of N1)
    await act(async () => {
      testState.pdfViewerProps!.onShowAnnotation({
        value: hl.cfi_range,
        x: 120,
        y: 120,
        sectionIndex: 9,
      });
    });
    await flushAsync();

    const getToolbarDeleteBtn = () =>
      container.querySelector<HTMLButtonElement>('button[aria-label="Delete"]')!;
    // While display-time sync_get_highlight_states is pending, Delete MUST be disabled!
    expect(getToolbarDeleteBtn().disabled).toBe(true);

    // Delayed metadata returns mismatched N2 note -> toolbar MUST route to panel without calling remove_highlight!
    await act(async () => {
      pendingMeta.shift()?.([
        {
          highlightId: hl.id,
          bookId: book.id,
          noteStateToken: "st1.N2",
          deleteStateToken: "dt1.N2-unseen",
          hasNoteConflict: false,
          noteVariants: [{ value: "N2 unseen", versionTokens: ["v1.n2"], origin: "other_device" }],
          allNoteVersionTokens: ["v1.n2"],
          color: "yellow",
          survival: null,
        },
      ]);
    });
    await flushAsync();
    expect(getToolbarDeleteBtn().disabled).toBe(false);

    await act(async () => {
      getToolbarDeleteBtn().click();
    });
    await flushAsync();
    expect(testState.invoke).not.toHaveBeenCalledWith("remove_highlight", expect.anything());
    // Routed to bookmarks/highlights side panel
    expect(container.querySelector('[data-testid="bookmarks-panel-stub"]')).not.toBeNull();

    // Case B: Display-time metadata matches (dt1.N1), then remote edit makes server reject delete_stale.
    // Clicking Delete MUST submit pinned dt1.N1 (NEVER refetch a fresh token on click!) and route to panel!
    rejectDeleteAsStale = true;
    await act(async () => {
      testState.pdfViewerProps!.onShowAnnotation({
        value: hl.cfi_range,
        x: 120,
        y: 120,
        sectionIndex: 9,
      });
    });
    await flushAsync();
    await act(async () => {
      pendingMeta.shift()?.([
        {
          highlightId: hl.id,
          bookId: book.id,
          noteStateToken: "st1.N1",
          deleteStateToken: "dt1.N1-pinned",
          hasNoteConflict: false,
          noteVariants: [{ value: "N1", versionTokens: ["v1.n1"], origin: "this_device" }],
          allNoteVersionTokens: ["v1.n1"],
          color: "yellow",
          survival: null,
        },
      ]);
    });
    await flushAsync();

    const callsBeforeDeleteClick = highlightStateCalls;
    testState.pdfViewerHandle!.deleteAnnotation.mockClear();
    await act(async () => {
      getToolbarDeleteBtn().click();
    });
    await flushAsync();

    expect(highlightStateCalls).toBe(callsBeforeDeleteClick);
    expect(testState.invoke).toHaveBeenCalledWith("remove_highlight", {
      id: hl.id,
      expectedDeleteToken: "dt1.N1-pinned",
    });
    expect(testState.pdfViewerHandle!.deleteAnnotation).not.toHaveBeenCalled();
    expect(container.querySelector('[data-testid="bookmarks-panel-stub"]')).not.toBeNull();
  });

  it("labels EPUB reading position options only when the conflict picker is open, preserves keyboard focus across delayed doc loads, and skips chapter loads on non-conflict turns", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const epubBook = {
      id: "book-epub-chapters",
      title: "Frankenstein",
      author: "Mary Shelley",
      format: "epub" as const,
      file_path: "/tmp/frankenstein.epub",
      pages: 39,
      progress: 6,
      status: "reading" as const,
      current_cfi: "epubcfi(/6/16!/4/2/2/1:0)",
      available: true,
    };

    const nonConflictPositions = {
      bookId: epubBook.id,
      stateToken: "st1.single",
      hasConflict: false,
      allVersionTokens: ["v1.a"],
      options: [
        {
          status: "reading",
          progress: 6,
          locator: "epubcfi(/6/16!/4/2/2/1:0)",
          versionTokens: ["v1.a"],
          isProjected: true,
          isCurrentSession: true,
          origin: "this_device",
        },
      ],
    };

    let activePositions = nonConflictPositions;
    const parser = new DOMParser();
    const letter1Doc = parser.parseFromString(
      "<html><body><p id='a'>L1A</p><p id='b'>L1B</p></body></html>",
      "text/html",
    );
    const letter2Doc = parser.parseFromString(
      "<html><body><p id='c'>L2</p></body></html>",
      "text/html",
    );
    const chapter24Doc = parser.parseFromString(
      "<html><body><p id='d'>C24</p></body></html>",
      "text/html",
    );
    const titleDoc = parser.parseFromString("<html><body><h1>Title</h1></body></html>", "text/html");

    let resolveDelayedLetter2Doc: ((doc: Document) => void) | null = null;
    const createTitleDoc = vi.fn(async () => titleDoc);
    const createLetter1Doc = vi.fn(async () => letter1Doc);
    const createLetter2Doc = vi.fn(
      () =>
        new Promise<Document>((resolve) => {
          resolveDelayedLetter2Doc = resolve;
        }),
    );
    const createChapter24Doc = vi.fn(async () => chapter24Doc);
    const resolveCFISpy = vi.fn((cfi: string) => {
      if (cfi === "epubcfi(/6/16!/4/2/2/1:0)") {
        return { index: 1, anchor: (d: Document) => d.getElementById("a") };
      }
      if (cfi === "epubcfi(/6/16!/4/2/12/1:0)") {
        return { index: 1, anchor: (d: Document) => d.getElementById("b") };
      }
      if (cfi === "epubcfi(/6/18!/4/2/2/1:0)") {
        return { index: 2, anchor: (d: Document) => d.getElementById("c") };
      }
      if (cfi === "epubcfi(/6/40!/4/2/2/1:0)") {
        return { index: 3, anchor: (d: Document) => d.getElementById("d") };
      }
      if (cfi === "epubcfi(/6/2!/4/2/2/1:0)") {
        return { index: 0, anchor: (d: Document) => d.querySelector("h1") };
      }
      throw new Error("invalid cfi");
    });

    testState.getBook.mockResolvedValue(epubBook);
    testState.getAllSettings.mockResolvedValue({});
    testState.viewOpen.mockImplementation(async (_file, view) => {
      if (!view) return;
      view.book = {
        sections: [
          { createDocument: createTitleDoc },
          { createDocument: createLetter1Doc },
          { createDocument: createLetter2Doc },
          { createDocument: createChapter24Doc },
        ],
        toc: [
          { label: "Letter I", href: "text/letter-1.xhtml" },
          { label: "Letter II", href: "text/letter-2.xhtml" },
          { label: "Chapter XXIV", href: "text/chapter-24.xhtml" },
        ],
      } as unknown as typeof view.book;
      view.resolveCFI = resolveCFISpy as unknown as typeof view.resolveCFI;
      (view as unknown as {
        getProgressOf: (index: number) => { tocItem: { label: string } | null };
      }).getProgressOf = (index: number) => {
        if (index === 1) return { tocItem: { label: "Letter I" } };
        if (index === 2) return { tocItem: { label: "Letter II" } };
        if (index === 3) return { tocItem: { label: "Chapter XXIV" } };
        return { tocItem: null };
      };
    });
    testState.invoke.mockImplementation((cmd: string) => {
      if (cmd === "sync_open_reading_session") {
        return Promise.resolve({
          opened: true,
          sessionId: "sess-epub-ch",
          bookAvailability: "ready",
          coverAvailability: "ready",
          errorCode: null,
          position: { status: "reading", progress: 6, locator: "epubcfi(/6/16!/4/2/2/1:0)" },
          positions: activePositions,
          survival: null,
        });
      }
      if (cmd === "sync_get_reading_positions") {
        return Promise.resolve(activePositions);
      }
      if (cmd === "sync_get_book_states") {
        return Promise.resolve([
          {
            bookId: epubBook.id,
            bookAvailability: "ready",
            coverAvailability: "ready",
            errorCode: null,
            positionVariantCount: activePositions.options.length,
            hasPositionConflict: activePositions.hasConflict,
            survival: null,
          },
        ]);
      }
      if (cmd === "list_highlights") return Promise.resolve([]);
      return Promise.resolve([]);
    });

    try {
      await renderReader("/reader/book-epub-chapters");
      await flushAsync();

      // 1. Ordinary non-conflict open + page turn does ZERO chapter document loads or resolveCFI calls
      const viewEl = container.querySelector("foliate-view")!;
      await act(async () => {
        viewEl.dispatchEvent(
          new CustomEvent("relocate", {
            detail: {
              reason: "page",
              cfi: "epubcfi(/6/16!/4/2/4/1:0)",
              fraction: 0.07,
              tocItem: { label: "Letter I", href: "text/letter-1.xhtml" },
            },
          }),
        );
      });
      await flushAsync();
      expect(resolveCFISpy).not.toHaveBeenCalled();
      expect(createLetter1Doc).not.toHaveBeenCalled();
      expect(createLetter2Doc).not.toHaveBeenCalled();

      // 2. Remote conflict arrives while picker is still CLOSED -> still zero chapter document loads
      activePositions = {
        bookId: epubBook.id,
        stateToken: "st1.same-letter",
        hasConflict: true,
        allVersionTokens: ["v1.a", "v1.b"],
        options: [
          {
            status: "reading",
            progress: 6,
            locator: "epubcfi(/6/16!/4/2/2/1:0)",
            versionTokens: ["v1.a"],
            isProjected: true,
            isCurrentSession: true,
            origin: "this_device",
          },
          {
            status: "reading",
            progress: 6,
            locator: "epubcfi(/6/16!/4/2/12/1:0)",
            versionTokens: ["v1.b"],
            isProjected: false,
            isCurrentSession: false,
            origin: "other_device",
          },
        ],
      };
      const syncCb = testState.listenCallbacks.get("sync:library-updated");
      await act(async () => {
        syncCb?.({ payload: { bookIds: [epubBook.id] } });
      });
      await flushAsync();
      expect(createLetter1Doc).not.toHaveBeenCalled();

      // 3. Opening the picker resolves the same-chapter equal 6% CFIs (Letter I) with one doc load
      testState.viewGoTo.mockClear();
      const trigger = container.querySelector<HTMLButtonElement>(
        '[data-testid="reader-positions-trigger"]',
      )!;
      await act(async () => {
        trigger.click();
      });
      await flushAsync();
      await new Promise((r) => window.requestAnimationFrame(() => r(undefined)));

      const sameRadios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
      expect(sameRadios).toHaveLength(2);
      expect(document.activeElement).toBe(sameRadios[0]);
      expect(sameRadios[0].textContent).toContain("Letter I · 6%");
      expect(sameRadios[0].textContent).toContain("Saved location 1");
      expect(sameRadios[1].textContent).toContain("Letter I · 6%");
      expect(sameRadios[1].textContent).toContain("Saved location 2");
      expect(createLetter1Doc).toHaveBeenCalledTimes(1);
      expect(testState.viewGoTo).not.toHaveBeenCalled();

      // 4. Different chapters + single Finished with known locator + unknown locator fallback,
      // with a delayed section document load: moving keyboard focus to option 2 while pending
      // MUST leave option 2 focused and selected after the delayed document resolves.
      activePositions = {
        bookId: epubBook.id,
        stateToken: "st1.diff-chapters",
        hasConflict: true,
        allVersionTokens: ["v1.a", "v1.c", "v1.f", "v1.u"],
        options: [
          {
            status: "reading",
            progress: 6,
            locator: "epubcfi(/6/16!/4/2/2/1:0)",
            versionTokens: ["v1.a"],
            isProjected: true,
            isCurrentSession: true,
            origin: "this_device",
          },
          {
            status: "reading",
            progress: 6,
            locator: "epubcfi(/6/18!/4/2/2/1:0)",
            versionTokens: ["v1.c"],
            isProjected: false,
            isCurrentSession: false,
            origin: "other_device",
          },
          {
            status: "finished",
            progress: 100,
            locator: "epubcfi(/6/40!/4/2/2/1:0)",
            versionTokens: ["v1.f"],
            isProjected: false,
            isCurrentSession: false,
            origin: "other_device",
          },
          {
            status: "reading",
            progress: 6,
            locator: "epubcfi(/6/2!/4/2/2/1:0)",
            versionTokens: ["v1.u"],
            isProjected: false,
            isCurrentSession: false,
            origin: "other_device",
          },
        ],
      };
      await act(async () => {
        syncCb?.({ payload: { bookIds: [epubBook.id] } });
      });
      await flushAsync();

      expect(resolveDelayedLetter2Doc).not.toBeNull();
      const pendingRadios = Array.from(
        container.querySelectorAll<HTMLButtonElement>('[role="radio"]'),
      );
      await act(async () => {
        pendingRadios[0].focus();
        pendingRadios[0].dispatchEvent(
          new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }),
        );
      });
      expect(document.activeElement).toBe(pendingRadios[1]);
      expect(pendingRadios[1].getAttribute("aria-checked")).toBe("true");

      // Complete the delayed section document load and let any rAF run
      await act(async () => {
        resolveDelayedLetter2Doc?.(letter2Doc);
      });
      await flushAsync();
      await new Promise((r) => window.requestAnimationFrame(() => r(undefined)));

      const diffRadios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
      expect(diffRadios).toHaveLength(4);
      expect(diffRadios[0].textContent).toContain("Letter I · 6%");
      expect(diffRadios[0].textContent).not.toContain("Saved location");
      expect(diffRadios[1].textContent).toContain("Letter II · 6%");
      expect(diffRadios[1].textContent).not.toContain("Saved location");
      expect(diffRadios[2].textContent).toContain("Finished (100%) · Chapter XXIV");
      expect(diffRadios[3].textContent).toContain("6% through");
      expect(document.activeElement).toBe(diffRadios[1]);
      expect(diffRadios[1].getAttribute("aria-checked")).toBe("true");
      expect(testState.viewGoTo).not.toHaveBeenCalled();
      expect(errorSpy).not.toHaveBeenCalled();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("interoperates with iOS pdf:page positions, highlights, bookmarks, picker labels, recolor, and initial-layout no-echo in PDF Reader", async () => {
    const phonePage = "pdf:page:12";
    const phoneHighlight = "pdf:page:12:10.0,20.0,100.0,20.0";
    const pdfBook = {
      id: "book-pdf-ios-interop",
      title: "Phone Synced PDF",
      author: "Author",
      format: "pdf" as const,
      file_path: "/tmp/corpus-05.pdf",
      pages: 25,
      progress: 48,
      status: "reading" as const,
      current_cfi: phonePage,
      available: true,
    };

    let currentHighlights = [
      {
        id: "hl-phone-1",
        book_id: pdfBook.id,
        cfi_range: phoneHighlight,
        color: "yellow",
        note: "Saved on phone",
        text_content: "Phone highlighted sentence",
        created_at: 100,
        updated_at: 100,
      },
    ];

    const conflictPositions = {
      bookId: pdfBook.id,
      stateToken: "st1.ios-pdf",
      hasConflict: true,
      allVersionTokens: ["v1.phone", "v1.mac"],
      options: [
        {
          status: "reading",
          progress: 48,
          locator: phonePage,
          versionTokens: ["v1.phone"],
          isProjected: true,
          isCurrentSession: true,
          origin: "other_device",
        },
        {
          status: "reading",
          progress: 80,
          locator: "pdf:v1:p20",
          versionTokens: ["v1.mac"],
          isProjected: false,
          isCurrentSession: false,
          origin: "this_device",
        },
      ],
    };

    testState.getBook.mockResolvedValue(pdfBook);
    testState.getAllSettings.mockResolvedValue({});
    testState.invoke.mockImplementation((cmd: string, rawArgs?: unknown) => {
      const args = (rawArgs ?? {}) as Record<string, unknown>;
      if (cmd === "sync_open_reading_session") {
        return Promise.resolve({
          opened: true,
          sessionId: "sess-ios-pdf",
          bookAvailability: "ready",
          coverAvailability: "ready",
          errorCode: null,
          position: { status: "reading", progress: 48, locator: phonePage },
          positions: conflictPositions,
          survival: null,
        });
      }
      if (cmd === "sync_get_reading_positions") {
        return Promise.resolve(conflictPositions);
      }
      if (cmd === "sync_resolve_reading_position") {
        return Promise.resolve({
          status: "resolved",
          position: {
            status: args?.status ?? "reading",
            progress: args?.progress ?? 48,
            locator: args?.locator ?? phonePage,
          },
          positions: {
            bookId: pdfBook.id,
            stateToken: "st1.ios-pdf-resolved",
            hasConflict: false,
            allVersionTokens: ["v1.res"],
            options: [
              {
                status: "reading",
                progress: 48,
                locator: phonePage,
                versionTokens: ["v1.res"],
                isProjected: true,
                isCurrentSession: true,
                origin: "this_device",
              },
            ],
          },
        });
      }
      if (cmd === "sync_get_highlight_states") {
        return Promise.resolve([
          {
            highlightId: "hl-phone-1",
            color: currentHighlights[0]?.color ?? "yellow",
            hasNoteConflict: false,
            noteVariants: [{ value: "Saved on phone", versionTokens: ["v1.n1"] }],
            survival: null,
            deleteStateToken: "dt1.phone-1",
          },
        ]);
      }
      if (cmd === "update_highlight_color") {
        currentHighlights = currentHighlights.map((h) =>
          h.id === args?.id ? { ...h, color: String(args?.color ?? h.color) } : h,
        );
        return Promise.resolve();
      }
      if (cmd === "list_highlights") return Promise.resolve(currentHighlights);
      return Promise.resolve([]);
    });

    await renderReader(`/reader/${pdfBook.id}`);
    await flushAsync();

    // 1. PdfViewer receives raw phone initialCfi and adds phone highlight overlay under exact raw value
    expect(testState.pdfViewerProps?.initialCfi).toBe(phonePage);
    expect(testState.pdfViewerHandle?.addAnnotation).toHaveBeenCalledWith({
      value: phoneHighlight,
      color: "yellow",
      textContent: "Phone highlighted sentence",
    });

    // 2. Initial layout relocate passes initialLayout=true so core writes zero echo revision
    testState.updateReadingProgress.mockClear();
    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p12",
        fraction: 11 / 24,
        pageInfo: { current: 12, total: 25 },
        isInitialLayout: true,
      });
    });
    expect(testState.updateReadingProgress).toHaveBeenCalledWith(
      pdfBook.id,
      46,
      "pdf:v1:p12",
      true,
      "sess-ios-pdf",
    );

    // 3. Saved-position picker labels iOS pdf:page:12 as Page 12 and confirms it without echo
    const trigger = container.querySelector<HTMLButtonElement>(
      '[data-testid="reader-positions-trigger"]',
    )!;
    await act(async () => {
      trigger.click();
    });
    await flushAsync();
    const radios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    expect(radios[0].textContent).toContain("Page 12 · 48%");
    expect(radios[1].textContent).toContain("Page 20 · 80%");

    testState.updateReadingProgress.mockClear();
    testState.pdfViewerHandle!.goTo.mockImplementation(async (target: string | number) => {
      expect(target).toBe(phonePage);
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p12",
        fraction: 11 / 24,
        pageInfo: { current: 12, total: 25 },
        isInitialLayout: true,
      });
      return true;
    });
    const confirmBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Use this position"),
    )!;
    expect(confirmBtn).toBeDefined();
    await act(async () => {
      confirmBtn.click();
    });
    await flushAsync();
    expect(testState.invoke).toHaveBeenCalledWith(
      "sync_resolve_reading_position",
      expect.objectContaining({
        bookId: pdfBook.id,
        locator: phonePage,
      }),
    );
    expect(testState.updateReadingProgress).not.toHaveBeenCalled();

    // 4. BookmarksPanel page resolver resolves both phone page & phone highlight locators to page 12
    const bookmarksBtn = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Highlights & Bookmarks"]',
    )!;
    expect(bookmarksBtn).not.toBeNull();
    await act(async () => {
      bookmarksBtn.click();
    });
    await flushAsync();
    expect(testState.lastBookmarksResolvePages).toBeDefined();
    const resolvedPages = await testState.lastBookmarksResolvePages!([phonePage, phoneHighlight]);
    expect(resolvedPages.get(phonePage)).toBe(12);
    expect(resolvedPages.get(phoneHighlight)).toBe(12);

    // 5. Clicking and recoloring the phone highlight preserves hl-phone-1 ID and raw phone locator
    await act(async () => {
      testState.pdfViewerProps!.onShowAnnotation({
        value: phoneHighlight,
        x: 120,
        y: 220,
        sectionIndex: 11,
      });
    });
    await flushAsync();

    testState.pdfViewerHandle!.deleteAnnotation.mockClear();
    testState.pdfViewerHandle!.addAnnotation.mockClear();
    const greenColorBtn = container.querySelector<HTMLButtonElement>('button[aria-label="green"]')!;
    expect(greenColorBtn).not.toBeNull();
    await act(async () => {
      greenColorBtn.click();
    });
    await flushAsync();
    expect(testState.invoke).toHaveBeenCalledWith("update_highlight_color", {
      id: "hl-phone-1",
      color: "green",
    });
    expect(testState.pdfViewerHandle!.deleteAnnotation).toHaveBeenCalledWith({
      value: phoneHighlight,
    });
    expect(testState.pdfViewerHandle!.addAnnotation).toHaveBeenCalledWith({
      value: phoneHighlight,
      color: "green",
      textContent: "Phone highlighted sentence",
    });
  });

  it("handles M6 PDF multi-page ranges, desktop+phone rects, PDF bookmarks, missing cover, recolor, no-echo resume, and final real page turn", async () => {
    const phonePage = "pdf:page:12";
    const phoneRect = "pdf:page:12:10.0,20.0,100.0,20.0";
    const desktopRect = "pdf:v1:p12;r=12:10,20,110,40";
    const multiPage = "pdf:v1:p12-13;r=12:10,20,110,40|12,4,100,16;13:30,680,66,702";
    const pdfBook = {
      id: "book-m6-pdf-interop",
      title: "Coverless Interop PDF",
      author: "Author",
      format: "pdf" as const,
      file_path: "/tmp/corpus-05.pdf",
      cover_data: null,
      pages: 25,
      progress: 48,
      status: "reading" as const,
      current_cfi: phonePage,
      available: true,
    };

    let highlights = [
      {
        id: "hl-phone-rect",
        book_id: pdfBook.id,
        cfi_range: phoneRect,
        color: "yellow",
        note: "Phone rect",
        textContent: undefined,
        text_content: "Phone rect text",
        created_at: 100,
        updated_at: 100,
      },
      {
        id: "hl-desktop-rect",
        book_id: pdfBook.id,
        cfi_range: desktopRect,
        color: "blue",
        note: "Desktop rect",
        text_content: "Desktop rect text",
        created_at: 101,
        updated_at: 101,
      },
      {
        id: "hl-multipage",
        book_id: pdfBook.id,
        cfi_range: multiPage,
        color: "pink",
        note: "Multi-page",
        text_content: "Cross-page text",
        created_at: 102,
        updated_at: 102,
      },
    ];
    const bookmarks = [
      { id: "bm-phone-12", book_id: pdfBook.id, cfi: phonePage, label: "Phone p12", created_at: 103 },
      { id: "bm-desktop-12", book_id: pdfBook.id, cfi: "pdf:v1:p12", label: "Mac p12", created_at: 104 },
    ];

    testState.getBook.mockResolvedValue(pdfBook);
    testState.getAllSettings.mockResolvedValue({});
    testState.invoke.mockImplementation((cmd: string, rawArgs?: unknown) => {
      const args = (rawArgs ?? {}) as Record<string, unknown>;
      if (cmd === "sync_open_reading_session") {
        return Promise.resolve({
          opened: true,
          sessionId: "sess-m6-pdf",
          bookAvailability: "ready",
          coverAvailability: "missing",
          errorCode: null,
          position: { status: "reading", progress: 48, locator: phonePage },
          positions: null,
          survival: null,
        });
      }
      if (cmd === "list_highlights") return Promise.resolve(highlights);
      if (cmd === "list_bookmarks") return Promise.resolve(bookmarks);
      if (cmd === "sync_get_highlight_states") {
        return Promise.resolve(
          highlights.map((h) => ({
            highlightId: h.id,
            color: h.color,
            hasNoteConflict: false,
            noteVariants: [{ value: h.note, versionTokens: [`v1.${h.id}`] }],
            survival: null,
            deleteStateToken: `dt1.${h.id}`,
          })),
        );
      }
      if (cmd === "update_highlight_color") {
        highlights = highlights.map((h) =>
          h.id === args.id ? { ...h, color: String(args.color) } : h,
        );
        return Promise.resolve();
      }
      return Promise.resolve([]);
    });

    await renderReader(`/reader/${pdfBook.id}`);
    await flushAsync();

    // All three highlight locators attach under exact raw values even with cover missing.
    for (const h of highlights) {
      expect(testState.pdfViewerHandle?.addAnnotation).toHaveBeenCalledWith({
        value: h.cfi_range,
        color: h.color,
        textContent: h.text_content,
      });
    }

    // Initial layout relocate forwards initialLayout=true (no echo).
    testState.updateReadingProgress.mockClear();
    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p12",
        fraction: 11 / 24,
        pageInfo: { current: 12, total: 25 },
        isInitialLayout: true,
      });
    });
    expect(testState.updateReadingProgress).toHaveBeenCalledWith(
      pdfBook.id,
      46,
      "pdf:v1:p12",
      true,
      "sess-m6-pdf",
    );

    // BookmarksPanel resolves all PDF highlight + bookmark locators to page 12.
    const panelBtn = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Highlights & Bookmarks"]',
    )!;
    await act(async () => {
      panelBtn.click();
    });
    await flushAsync();
    const resolved = await testState.lastBookmarksResolvePages!([
      phonePage,
      "pdf:v1:p12",
      phoneRect,
      desktopRect,
      multiPage,
    ]);
    expect(resolved.get(phonePage)).toBe(12);
    expect(resolved.get("pdf:v1:p12")).toBe(12);
    expect(resolved.get(phoneRect)).toBe(12);
    expect(resolved.get(desktopRect)).toBe(12);
    expect(resolved.get(multiPage)).toBe(12);

    // Recolor the multi-page highlight -> preserves hl-multipage ID and raw multi-page locator!
    await act(async () => {
      testState.pdfViewerProps!.onShowAnnotation({
        value: multiPage,
        x: 150,
        y: 260,
        sectionIndex: 12,
      });
    });
    await flushAsync();
    testState.pdfViewerHandle!.deleteAnnotation.mockClear();
    testState.pdfViewerHandle!.addAnnotation.mockClear();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="purple"]')!.click();
    });
    await flushAsync();
    expect(testState.invoke).toHaveBeenCalledWith("update_highlight_color", {
      id: "hl-multipage",
      color: "purple",
    });
    expect(testState.pdfViewerHandle!.deleteAnnotation).toHaveBeenCalledWith({ value: multiPage });
    expect(testState.pdfViewerHandle!.addAnnotation).toHaveBeenCalledWith({
      value: multiPage,
      color: "purple",
      textContent: "Cross-page text",
    });

    // Final real page turn writes pdf:v1:p13 with initialLayout=false.
    testState.updateReadingProgress.mockClear();
    await act(async () => {
      testState.pdfViewerProps!.onRelocate({
        cfi: "pdf:v1:p13",
        fraction: 12 / 24,
        pageInfo: { current: 13, total: 25 },
      });
    });
    expect(testState.updateReadingProgress).toHaveBeenCalledWith(
      pdfBook.id,
      50,
      "pdf:v1:p13",
      false,
      "sess-m6-pdf",
    );
  });

  it("exercises pinned foliate-js epubcfi parsing/resolution and mocked Reader relocate/recolor wiring for EPUB ranges, NFD locators, missing cover, and real page turn", async () => {
    // Valid EPUB3/Foliate CFIs: two-comma range `(parent,start,end)` and bracketed NFD ID assertion.
    const epubInitial = "epubcfi(/6/8!/4/2[cafe\u0301]/2/1:0)";
    const epubRange = "epubcfi(/6/4!/4/2/2,/1:0,/1:24)";
    const epubNext = "epubcfi(/6/10!/4/2/2/1:0)";

    // Verify all three CFIs directly against the pinned `public/foliate-js/epubcfi.js` parser & DOM resolver.
    const epubcfiUrl = pathToFileURL(
      path.resolve(process.cwd(), "public/foliate-js/epubcfi.js"),
    ).href;
    const epubcfi = (await import(/* @vite-ignore */ epubcfiUrl)) as {
      parse: (cfi: string) => unknown;
      collapse: (cfi: string, toEnd?: boolean) => string;
      toRange: (doc: Document, parts: unknown) => Range;
      fromRange: (range: Range) => string;
    };

    const parsedRange = epubcfi.parse(epubRange) as {
      parent: unknown[];
      start: unknown[];
      end: unknown[];
    };
    expect(parsedRange.parent).toHaveLength(2);
    expect(parsedRange.start).toHaveLength(1);
    expect(parsedRange.end).toHaveLength(1);
    expect(epubcfi.collapse(epubRange, false)).toBe("epubcfi(/6/4!/4/2/2/1:0)");
    expect(epubcfi.collapse(epubRange, true)).toBe("epubcfi(/6/4!/4/2/2/1:24)");
    expect(epubcfi.collapse(epubInitial, false)).toBe(epubInitial);
    expect(epubcfi.collapse(epubInitial, true)).toBe(epubInitial);
    expect(epubcfi.collapse(epubNext, false)).toBe(epubNext);
    expect(epubcfi.collapse(epubInitial, false)).not.toContain("NaN");

    const xhtml = new DOMParser().parseFromString(
      `<html><head></head><body><section id="cafe\u0301"><p>Fear is the mind-killer. Still waters.</p></section></body></html>`,
      "application/xhtml+xml",
    );
    const resolvedRange = epubcfi.toRange(xhtml, {
      parent: [parsedRange.parent[1]],
      start: parsedRange.start,
      end: parsedRange.end,
    });
    expect(resolvedRange.toString()).toBe("Fear is the mind-killer.");
    const parsedInitial = epubcfi.parse(epubInitial) as unknown[];
    const resolvedInitial = epubcfi.toRange(xhtml, [parsedInitial[1]]);
    expect(resolvedInitial.collapsed).toBe(true);
    expect(resolvedInitial.startOffset).toBe(0);
    expect(resolvedInitial.startContainer.textContent).toBe(
      "Fear is the mind-killer. Still waters.",
    );

    const epubBook = {
      id: "book-m6-epub-interop",
      title: "Coverless Interop EPUB",
      author: "Author",
      format: "epub" as const,
      file_path: "/tmp/corpus-01.epub",
      cover_data: null,
      pages: null,
      progress: 34,
      status: "reading" as const,
      current_cfi: epubInitial,
      available: true,
    };

    let highlights = [
      {
        id: "hl-epub-range",
        book_id: epubBook.id,
        cfi_range: epubRange,
        color: "yellow",
        note: "EPUB range note",
        text_content: "Fear is the mind-killer.",
        created_at: 200,
        updated_at: 200,
      },
    ];

    testState.getBook.mockResolvedValue(epubBook);
    testState.getAllSettings.mockResolvedValue({});
    testState.invoke.mockImplementation((cmd: string, rawArgs?: unknown) => {
      const args = (rawArgs ?? {}) as Record<string, unknown>;
      if (cmd === "sync_open_reading_session") {
        return Promise.resolve({
          opened: true,
          sessionId: "sess-m6-epub",
          bookAvailability: "ready",
          coverAvailability: "missing",
          errorCode: null,
          position: { status: "reading", progress: 34, locator: epubInitial },
          positions: null,
          survival: null,
        });
      }
      if (cmd === "list_highlights") return Promise.resolve(highlights);
      if (cmd === "sync_get_highlight_states") {
        return Promise.resolve([
          {
            highlightId: "hl-epub-range",
            color: highlights[0].color,
            hasNoteConflict: false,
            noteVariants: [{ value: "EPUB range note", versionTokens: ["v1.epub"] }],
            survival: null,
            deleteStateToken: "dt1.epub",
          },
        ]);
      }
      if (cmd === "update_highlight_color") {
        highlights = highlights.map((h) =>
          h.id === args.id ? { ...h, color: String(args.color) } : h,
        );
        return Promise.resolve();
      }
      return Promise.resolve([]);
    });

    // Mocked foliate-view relocate & command wiring (real live corpus 01 EPUB rendering runs in QA).
    testState.viewInit.mockImplementationOnce(async () => {
      const viewEl = container.querySelector("foliate-view")!;
      viewEl.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { cfi: epubInitial, fraction: 0.34, tocItem: { label: "Ch 1" }, reason: "navigation" },
        }),
      );
    });

    await renderReader(`/reader/${epubBook.id}`);
    await flushAsync();
    const view = container.querySelector("foliate-view") as HTMLElement & {
      addAnnotation: ReturnType<typeof vi.fn>;
      deleteAnnotation: ReturnType<typeof vi.fn>;
    };
    expect(view).not.toBeNull();
    // Initial EPUB relocate during view.init() forwards initialLayout=true (zero echo).
    expect(testState.updateReadingProgress).toHaveBeenCalledWith(
      epubBook.id,
      34,
      epubInitial,
      true,
      "sess-m6-epub",
    );

    await act(async () => {
      view.dispatchEvent(new CustomEvent("create-overlay", { detail: { index: 0 } }));
    });
    await flushAsync();
    expect(view.addAnnotation).toHaveBeenCalledWith({
      value: epubRange,
      color: "yellow",
    });

    // Anchor reflow after init continues to stay initialLayout=true (zero echo).
    testState.updateReadingProgress.mockClear();
    await act(async () => {
      view.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { cfi: epubInitial, fraction: 0.34, tocItem: { label: "Ch 1" }, reason: "anchor" },
        }),
      );
    });
    expect(testState.updateReadingProgress).toHaveBeenCalledWith(
      epubBook.id,
      34,
      epubInitial,
      true,
      "sess-m6-epub",
    );

    // Recolor EPUB range highlight -> preserves exact original ID and raw EPUB CFI range.
    await act(async () => {
      view.dispatchEvent(
        new CustomEvent("show-annotation", {
          detail: {
            value: epubRange,
            index: 0,
            range: {
              getBoundingClientRect: () => ({ left: 80, top: 120, width: 100, height: 18 }),
            },
          },
        }),
      );
    });
    await flushAsync();
    view.deleteAnnotation.mockClear();
    view.addAnnotation.mockClear();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="green"]')!.click();
    });
    await flushAsync();
    expect(testState.invoke).toHaveBeenCalledWith("update_highlight_color", {
      id: "hl-epub-range",
      color: "green",
    });
    expect(view.deleteAnnotation).toHaveBeenCalledWith({ value: epubRange });
    expect(view.addAnnotation).toHaveBeenCalledWith({ value: epubRange, color: "green" });

    // Final real EPUB page turn emits initialLayout=false.
    testState.updateReadingProgress.mockClear();
    await act(async () => {
      view.dispatchEvent(
        new CustomEvent("relocate", {
          detail: { cfi: epubNext, fraction: 0.42, tocItem: { label: "Ch 2" }, reason: "page" },
        }),
      );
    });
    expect(testState.updateReadingProgress).toHaveBeenCalledWith(
      epubBook.id,
      42,
      epubNext,
      false,
      "sess-m6-epub",
    );
  });
});

describe("getPageInfoFromRelocate", () => {
  it("maps PDF relocate section index 50 of 100 to 51 of 100 regardless of location", () => {
    expect(
      getPageInfoFromRelocate(
        { section: { current: 50, total: 100 }, location: { current: 33, total: 67 } },
        "pdf",
      ),
    ).toEqual({ current: 51, total: 100 });
  });

  it("keeps foliate location mapping for EPUBs", () => {
    expect(
      getPageInfoFromRelocate(
        { section: { current: 2, total: 10 }, location: { current: 33, total: 67 } },
        "epub",
      ),
    ).toEqual({ current: 34, total: 67 });
  });

  it("returns null for missing or invalid page bounds", () => {
    expect(getPageInfoFromRelocate({ location: { current: 0, total: 10 } }, "pdf")).toBeNull();
    expect(getPageInfoFromRelocate({ section: { current: -1, total: 100 } }, "pdf")).toBeNull();
    expect(getPageInfoFromRelocate({ section: { current: 0, total: 0 } }, "pdf")).toBeNull();
    expect(getPageInfoFromRelocate({}, "epub")).toBeNull();
  });
});

function parseHexChannelTuple(hex: string): [number, number, number] {
  const clean = hex.replace(/^#/, "");
  return [
    parseInt(clean.slice(0, 2), 16),
    parseInt(clean.slice(2, 4), 16),
    parseInt(clean.slice(4, 6), 16),
  ];
}

describe("getReaderScrollbarVars", () => {
  const luminance = ([r, g, b]: [number, number, number]) => {
    const lin = (c: number) => {
      const v = c / 255;
      return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
    };
    return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
  };
  const contrast = (a: [number, number, number], b: [number, number, number]) => {
    const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
    return (hi + 0.05) / (lo + 0.05);
  };
  const over = (hexWithAlpha: string, backdrop: [number, number, number]) => {
    const rgb = parseHexChannelTuple(hexWithAlpha.slice(0, 7));
    const alpha = parseInt(hexWithAlpha.slice(7, 9), 16) / 255;
    return rgb.map((c, i) => Math.round(c * alpha + backdrop[i] * (1 - alpha))) as [number, number, number];
  };

  it.each(["original", "paper", "quiet", "dark"] as const)(
    "uses theme text ink and keeps the thumb distinguishable in %s for EPUB and PDF",
    (theme) => {
      const expectedInk = getThemeStyles(theme).text;
      const epub = getReaderScrollbarVars("epub", theme);
      const pdf = getReaderScrollbarVars("pdf", theme);
      expect(epub).toEqual({
        "--scrollbar-thumb": `${expectedInk}33`,
        "--scrollbar-thumb-hover": `${expectedInk}55`,
      });
      expect(pdf).toEqual(epub);

      const epubBg = parseHexChannelTuple(getThemeStyles(theme).body);
      const pdfGutterBg = parseHexChannelTuple(resolvePdfThemeAppearance(theme, true).gutterBg);
      for (const key of ["--scrollbar-thumb", "--scrollbar-thumb-hover"]) {
        expect(contrast(over(epub[key], epubBg), epubBg)).toBeGreaterThan(1.25);
        expect(contrast(over(pdf[key], pdfGutterBg), pdfGutterBg)).toBeGreaterThan(1.25);
      }
    },
  );
});
