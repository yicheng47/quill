/** @vitest-environment jsdom */

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

import fs from "node:fs";
import path from "node:path";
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
  updateReadingProgress: vi.fn<(id: string, progress: number, cfi?: string, initialLayout?: boolean) => Promise<void>>(() => Promise.resolve()),
  getAllSettings: vi.fn(),
  viewGoTo: vi.fn<(target: string) => Promise<void>>(() => Promise.resolve()),
  viewInit: vi.fn(() => Promise.resolve()),
  viewOpen: vi.fn<(file?: unknown) => Promise<void>>(() => Promise.resolve()),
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
  updateReadingProgress: (id: string, progress: number, cfi?: string, initialLayout?: boolean) =>
    testState.updateReadingProgress(id, progress, cfi, initialLayout),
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
    await testState.viewOpen(file);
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
    testState.invoke.mockReset().mockResolvedValue([]);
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

    expect(testState.updateBookStatus).toHaveBeenCalledTimes(1);
    expect(testState.updateBookStatus).toHaveBeenCalledWith("book-unread", "reading");
    expect(testState.emitTo).toHaveBeenCalledWith("main", "book-status-changed", "book-unread");

    // Progress updates (relocate) do not re-trigger updateBookStatus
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
