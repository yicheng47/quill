import { useState, useRef, useCallback, useEffect, useLayoutEffect, useMemo } from "react";
import { useParams, useNavigate, useLocation } from "react-router-dom";
import { useTranslation } from "react-i18next";
import {
  AlertCircle,
  ArrowLeft,
  Bookmark,
  ChevronLeft,
  Languages,
  List,
  Loader2,
  Sparkles,
  Type,
} from "lucide-react";
import Button from "../components/ui/Button";
import IconButton from "../components/ui/IconButton";
import WindowControls from "../components/WindowControls";
import AiPanel, { type AiQuoteContext } from "../components/AiPanel";
import BookmarksPanel from "../components/BookmarksPanel";
import ReaderBottomPills from "../components/ReaderBottomPills";
import ReaderSettings, {
  getFontFamily,
  getStoredReaderSettings,
  getThemeStyles,
  nudgeFontSize,
  type ReaderSettingsState,
  type ReaderTheme,
} from "../components/ReaderSettings";
import ReaderContextMenu from "../components/ReaderContextMenu";
import HighlightToolbar from "../components/HighlightToolbar";
import ExplainSelectionPopover from "../components/ExplainSelectionPopover";
import DictionaryPanel from "../components/DictionaryPanel";
import type { SelectionClassification } from "../utils/selectionRouting";
import TranslationPopover from "../components/TranslationPopover";
import TableOfContents from "../components/TableOfContents";
import { getBook, updateBookStatus, updateReadingProgress, type Book } from "../hooks/useBooks";
import { getAllSettings } from "../hooks/useSettings";
import type { Highlight } from "../hooks/useBookmarks";
import {
  convertFileSrc,
  emitTo,
  focusWindow,
  getCurrentWindowLabel,
  getInitialReaderTheme,
  invoke,
  listen,
  listenCurrentWindow,
  onWindowResized,
  setWindowBackgroundColor,
  setWindowTitle,
} from "../platform";
import {
  parseReaderNavigation,
  READER_NAVIGATE_EVENT,
  type ReaderWindowOptions,
} from "../utils/openReaderWindow";
import { extractRangeSelectionContext } from "../utils/aiStream";
import {
  createSavedItemPageResolver,
  getPageInfoFromRelocate,
  resolvePdfPageFromCfi,
  resolveQuotedPage,
  type ResolveSavedItemPages,
  type SavedItemPageResolvedCfi,
} from "../utils/savedItemPages";
import {
  handleAppZoomShortcut,
  refreshAppZoom,
  zoomShortcutActionForEvent,
} from "../lib/appZoom";
import {
  isMacOS,
  isWindows,
  MAC_TRAFFIC_LIGHT_SPACER_CLASS,
} from "../lib/platformEnv";
import { createAnnotationDrawCallback } from "../lib/highlightPalette";
import {
  canShowDualIslands,
  READER_SHELL_BG_BY_THEME,
  readerShellClassForTheme,
  WORKSPACE_PADDING_X,
} from "../lib/readerLayout";
import PdfViewer from "../reader/pdf/PdfViewer";
import { resolvePdfThemeAppearance } from "../reader/pdf/pdfTheme";
import type {
  ReaderViewerHandle,
  TocChapter,
  ViewerHistoryChangePayload,
  ViewerReadyPayload,
  ViewerRelocatePayload,
  ViewerSelectionContextMenuPayload,
  ViewerShowAnnotationPayload,
} from "../reader/types";

// foliate-js <foliate-view> web component interface
/* eslint-disable @typescript-eslint/no-explicit-any -- foliate-js has no TS definitions */
interface FoliateView extends HTMLElement {
  open(file: string | File | Blob): Promise<void>;
  init(opts: { lastLocation?: string; showTextStart?: boolean }): Promise<void>;
  goTo(target: string | number): Promise<any>;
  prev(): Promise<void>;
  next(): Promise<void>;
  close(): void;
  book: any;
  renderer: any;
  lastLocation: any;
  history: { back(): void; forward(): void; canGoBack: boolean; canGoForward: boolean; addEventListener: EventTarget["addEventListener"]; removeEventListener: EventTarget["removeEventListener"] };
  getCFI(index: number, range: Range): string;
  resolveCFI(cfi: string): SavedItemPageResolvedCfi | null | undefined;
  getLocationOf(index: number, fraction?: number): { current: number; next?: number; total: number } | null;
  addAnnotation(annotation: { value: string; color?: string }): Promise<any>;
  deleteAnnotation(annotation: { value: string }): Promise<void>;
  deselect(): void;
}
/* eslint-enable @typescript-eslint/no-explicit-any */

export function getReaderScrollbarVars(_format: string, theme: ReaderTheme): Record<string, string> {
  const ink = getThemeStyles(theme).text;
  return { "--scrollbar-thumb": `${ink}33`, "--scrollbar-thumb-hover": `${ink}55` };
}

let cachedLiterataFontCss: string | null = null;

function getLiterataFontFaceCSS(): string {
  if (cachedLiterataFontCss !== null) return cachedLiterataFontCss;
  const rules: string[] = [];
  try {
    for (const sheet of Array.from(document.styleSheets)) {
      let cssRules: CSSRuleList;
      try {
        cssRules = sheet.cssRules;
      } catch {
        continue;
      }
      const baseHref = sheet.href || document.baseURI;
      for (const rule of Array.from(cssRules)) {
        if (typeof CSSFontFaceRule !== "undefined" && rule instanceof CSSFontFaceRule) {
          const family = rule.style.getPropertyValue("font-family");
          if (family.includes("Literata")) {
            const rewritten = rule.cssText.replace(
              /url\((['"]?)([^'")]+)\1\)/g,
              (_match, _quote, url: string) => {
                try {
                  return `url("${new URL(url, baseHref).href}")`;
                } catch {
                  return `url("${url}")`;
                }
              },
            );
            rules.push(rewritten);
          }
        }
      }
    }
  } catch {
    // Fallback to Georgia if stylesheet inspection is unavailable
  }
  cachedLiterataFontCss = rules.join("\n");
  return cachedLiterataFontCss;
}

const getReaderCSS = (settings: ReaderSettingsState) => {
  const themeColors = getThemeStyles(settings.theme);
  const fontFamily = getFontFamily(settings.font);
  const fontFaceCSS = settings.font === "literata" ? getLiterataFontFaceCSS() : "";
  const letterSpacing = settings.charSpacing === 0 ? "normal" : `${settings.charSpacing * 0.01}em`;
  const wordSpacing = settings.wordSpacing === 0 ? "normal" : `${settings.wordSpacing * 0.01}em`;
  // The book's iframe cannot see Quill's CSS variables, so this repeats the
  // --color-focus-ring values for light and dark pages.
  const focusRing = settings.theme === "dark" ? "rgba(161, 147, 245, 0.5)" : "rgba(111, 99, 210, 0.4)";
  const colorScheme = settings.theme === "dark" ? "dark" : "light";
  const scrollbarCSS = `
    ::-webkit-scrollbar { width: 8px; height: 8px; }
    ::-webkit-scrollbar-track,
    ::-webkit-scrollbar-corner { background: transparent; }
    ::-webkit-scrollbar-thumb {
      background-color: ${themeColors.text}33;
      border: 2px solid transparent;
      background-clip: content-box;
      border-radius: 9999px;
    }
    ::-webkit-scrollbar-thumb:hover,
    ::-webkit-scrollbar-thumb:active { background-color: ${themeColors.text}55; }
  `;
  return `
    ${fontFaceCSS}
    :root {
      color-scheme: ${colorScheme};
    }
    :focus-visible {
      outline: 3px solid ${focusRing} !important;
      outline-offset: 0 !important;
    }
    body {
      background-color: ${themeColors.body} !important;
      color: ${themeColors.text} !important;
      font-family: ${fontFamily} !important;
      font-size: ${settings.fontSize}px !important;
      line-height: ${settings.lineSpacing} !important;
      letter-spacing: ${letterSpacing} !important;
      word-spacing: ${wordSpacing} !important;
    }
    p, span, div, li, td, th, h1, h2, h3, h4, h5, h6 {
      color: ${themeColors.text} !important;
      font-family: ${fontFamily} !important;
      line-height: ${settings.lineSpacing} !important;
    }
    ${scrollbarCSS}
    img, svg, video {
      max-width: 100% !important;
      height: auto !important;
      object-fit: contain !important;
      box-sizing: border-box !important;
    }
    figure {
      max-width: 100% !important;
      overflow: hidden !important;
    }
  `;
};

const PANEL_MIN_WIDTH = 320;
const PANEL_MAX_WIDTH = 700;
const PANEL_DEFAULT_WIDTH = 420;

type SidePanel = "ai" | "bookmarks" | "vocab" | null;

const windowLabel = getCurrentWindowLabel();
const isMainWindow = windowLabel === "main";
const isStandaloneWindow = windowLabel.startsWith("reader-");

function normalizeReaderTheme(theme: unknown): ReaderTheme | null {
  if (
    theme === "original" ||
    theme === "paper" ||
    theme === "quiet" ||
    theme === "dark"
  ) {
    return theme;
  }
  return null;
}

function readInitialBookTheme(bookId: string | undefined): ReaderTheme {
  if (bookId) {
    try {
      const raw = localStorage.getItem(`reader-settings-${bookId}`);
      if (raw) {
        const parsed = JSON.parse(raw) as { theme?: unknown };
        const override = normalizeReaderTheme(parsed.theme);
        if (override) return override;
      }
    } catch {
      // Ignore malformed localStorage state
    }
  }
  return normalizeReaderTheme(getInitialReaderTheme()) ?? "original";
}

function readInitialPdfAdaptPageColors(bookId: string | undefined): boolean {
  if (bookId) {
    try {
      const raw = localStorage.getItem(`reader-settings-${bookId}`);
      if (raw) {
        const parsed = JSON.parse(raw) as { pdfAdaptPageColors?: unknown };
        if (typeof parsed.pdfAdaptPageColors === "boolean") {
          return parsed.pdfAdaptPageColors;
        }
      }
    } catch {
      // Ignore malformed localStorage state
    }
  }
  return true;
}

// One-time migration of `reader-zoom-${bookId}` keys written by PR #199.
// That PR saved "100" on every default open, so every pre-upgrade book has
// it even when the user never touched zoom. Under the new scheme, the
// default is "fit" and "100" should mean the user explicitly chose 100%.
// Rewrite legacy "100" → "fit" once, guarded by a global marker so new
// explicit 100% saves aren't clobbered on subsequent opens.
(() => {
  try {
    if (localStorage.getItem("reader-zoom-v2")) return;
    for (let i = localStorage.length - 1; i >= 0; i--) {
      const k = localStorage.key(i);
      if (k?.startsWith("reader-zoom-") && localStorage.getItem(k) === "100") {
        localStorage.setItem(k, "fit");
      }
    }
    localStorage.setItem("reader-zoom-v2", "1");
  } catch { /* private-mode storage failures are non-fatal */ }
})();

function readInitialBookZoom(bookId: string | undefined): number | "fit" {
  if (!bookId) return "fit";
  try {
    const savedZoom = localStorage.getItem(`reader-zoom-${bookId}`);
    if (savedZoom === "fit") return "fit";
    if (savedZoom) {
      const parsedZoom = parseInt(savedZoom, 10);
      if (Number.isFinite(parsedZoom) && parsedZoom >= 50 && parsedZoom <= 300) {
        return parsedZoom;
      }
    }
  } catch {
    // Ignore malformed localStorage state
  }
  return "fit";
}

function createFoliateViewerHandle(view: FoliateView): ReaderViewerHandle {
  const historyHandle = {
    get canGoBack() {
      return Boolean(view.history?.canGoBack);
    },
    get canGoForward() {
      return Boolean(view.history?.canGoForward);
    },
    back() {
      view.history?.back();
    },
    forward() {
      view.history?.forward();
    },
  };

  return {
    async goTo(target) {
      await view.goTo(target);
    },
    async prev() {
      if (!view.renderer) return;
      await view.prev();
    },
    async next() {
      if (!view.renderer) return;
      await view.next();
    },
    history: historyHandle,
    async addAnnotation(annotation) {
      await view.addAnnotation({ value: annotation.value, color: annotation.color });
    },
    async deleteAnnotation(annotation) {
      await view.deleteAnnotation({ value: annotation.value });
    },
    redrawAnnotations() {
      const contents = view.renderer?.getContents?.() as
        | Array<{ overlayer?: { redraw?: () => void } }>
        | undefined;
      contents?.forEach((c) => c.overlayer?.redraw?.());
    },
    deselect() {
      if (!view.renderer) return;
      view.deselect?.();
    },
    setResizeDragging(dragging) {
      const renderer = (view as unknown as HTMLElement).shadowRoot?.querySelector(
        "foliate-paginator, foliate-fxl, foliate-pdf-scroll",
      );
      if (!renderer) return;
      if (dragging) {
        renderer.setAttribute("resize-dragging", "");
      } else {
        renderer.removeAttribute("resize-dragging");
      }
    },
    getPageCount() {
      return view.book?.sections?.length ?? 0;
    },
    close() {
      try {
        view.close?.();
      } catch {
        // Uninitialized foliate-view has no renderer yet.
      }
    },
  };
}

export default function Reader() {
  const { bookId } = useParams();
  const navigate = useNavigate();
  const location = useLocation();
  const { t } = useTranslation();
  const isMac = isMacOS();
  const isWin = isWindows();
  const [book, setBook] = useState<Book | null>(null);
  const [loading, setLoading] = useState(true);
  const [sidePanel, setSidePanel] = useState<SidePanel>(null);
  const [panelWidth, setPanelWidth] = useState(PANEL_DEFAULT_WIDTH);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [zoom, setZoom] = useState<number | "fit">(() => readInitialBookZoom(bookId));
  const [tocOpen, setTocOpen] = useState(false);
  const [chapters, setChapters] = useState<TocChapter[]>([]);
  const [currentChapterIndex, setCurrentChapterIndex] = useState(-1);
  const [progress, setProgress] = useState(0);
  const [pageInfo, setPageInfo] = useState<{ current: number; total: number } | null>(null);
  const [pdfSpreadRange, setPdfSpreadRange] = useState<{ start: number; end: number } | null>(null);
  const [resolveSavedItemPages, setResolveSavedItemPages] = useState<ResolveSavedItemPages | undefined>(undefined);
  const [timeLeftMinutes, setTimeLeftMinutes] = useState<number | null>(null);
  const currentCfiRef = useRef<string | null>(null);
  const [currentCfi, setCurrentCfi] = useState<string | null>(null);
  const [bookReady, setBookReady] = useState(false);
  const [canGoBack, setCanGoBack] = useState(false);
  const [jumpBackPage, setJumpBackPage] = useState<number | null>(null);
  const backButtonTimerRef = useRef<number | null>(null);
  const flashTimerRef = useRef<number | null>(null);
  const activeFlashRef = useRef<{
    handle: ReaderViewerHandle;
    cfi: string;
    token: number;
  } | null>(null);
  const flashTokenRef = useRef(0);
  const jumpNavTokenRef = useRef(0);
  const currentPageNumRef = useRef<number | null>(null);
  const backPageStackRef = useRef<number[]>([]);
  const forwardPageStackRef = useRef<number[]>([]);
  const pendingHistoryActionRef = useRef<"back" | "forward" | null>(null);
  const pendingJumpFromPageRef = useRef<number | null>(null);
  const [initError, setInitError] = useState(false);
  const [highlightVersion, setHighlightVersion] = useState(0);
  const [vocabVersion, setVocabVersion] = useState(0);
  const [contextMenu, setContextMenu] = useState<{
    x: number;
    y: number;
    text: string;
    sentence: string;
    sentenceOffset?: number;
    cfiRange?: string;
    sectionIndex?: number;
  } | null>(null);
  const [aiContext, setAiContext] = useState<AiQuoteContext | undefined>();
  const [initialChatNav, setInitialChatNav] = useState<{ chatId?: string; seq: number }>({ seq: 0 });
  const chatNavSeqRef = useRef(0);
  const [selectionPopover, setSelectionPopover] = useState<{
    x: number;
    y: number;
    text: string;
    sentence: string;
    bookTitle?: string;
    chapter?: string;
    cfi?: string;
    sectionIndex?: number;
    classification: SelectionClassification;
  } | null>(null);
  const [translation, setTranslation] = useState<{
    x: number;
    y: number;
    text: string;
    context?: string;
    contextOffset?: number;
    cfi?: string;
  } | null>(null);
  const [highlightToolbar, setHighlightToolbar] = useState<{
    x: number;
    y: number;
    highlightId: string;
    cfiRange: string;
    color: string;
    text: string | null;
    sectionIndex?: number;
  } | null>(null);
  const [readerSettings, setReaderSettings] = useState<ReaderSettingsState>(() => ({
    theme: readInitialBookTheme(bookId),
    font: "literata",
    fontSize: 26,
    brightness: 100,
    readingMode: "scrolling",
    pageColumns: 2,
    lineSpacing: 1.8,
    charSpacing: 0,
    wordSpacing: 0,
    margins: 0,
    pdfAdaptPageColors: readInitialPdfAdaptPageColors(bookId),
  }));
  const [hasFontSizeOverride, setHasFontSizeOverride] = useState(false);
  const [hasPdfAdaptOverride, setHasPdfAdaptOverride] = useState(false);
  const hasPdfAdaptOverrideRef = useRef(hasPdfAdaptOverride);
  hasPdfAdaptOverrideRef.current = hasPdfAdaptOverride;
  const userTouchedPdfAdaptRef = useRef(false);
  const bookFormatRef = useRef<Book["format"] | null>(null);
  bookFormatRef.current = book?.format ?? null;
  const dbSettingsLoaded = useRef(false);

  const settingsAnchorRef = useRef<HTMLButtonElement>(null);
  const workspaceRef = useRef<HTMLDivElement>(null);
  const viewerRef = useRef<HTMLDivElement>(null);
  const foliateViewRef = useRef<FoliateView | null>(null);
  const pdfViewerRef = useRef<ReaderViewerHandle | null>(null);
  const viewerHandleRef = useRef<ReaderViewerHandle | null>(null);
  const isDragging = useRef(false);
  const readerSettingsRef = useRef(readerSettings);
  readerSettingsRef.current = readerSettings;
  const globalFontSizeRef = useRef(readerSettings.fontSize);
  const chaptersRef = useRef<TocChapter[]>([]);
  const selectedTextRef = useRef<{ text: string; cfi: string } | null>(null);
  const [workspaceInnerWidth, setWorkspaceInnerWidth] = useState(() =>
    typeof window !== "undefined" ? Math.max(0, window.innerWidth - WORKSPACE_PADDING_X) : 1400,
  );
  const tocChapters = useMemo(() => chapters.map((chapter, i) => ({
    title: chapter.title,
    page: i + 1,
    depth: chapter.depth,
    disabled: !chapter.targetHref,
  })), [chapters]);

  // Reader shell follows the page theme, not the app theme:
  // Original/Sepia/Gray use Dawn light tokens; Dark activates Nocturne (.dawn.dark).
  useLayoutEffect(() => {
    const root = document.documentElement;
    root.classList.add("dawn");
    root.dataset.readerTheme = readerSettings.theme;
    root.classList.toggle("dark", readerSettings.theme === "dark");
    if (isStandaloneWindow) {
      void setWindowBackgroundColor(READER_SHELL_BG_BY_THEME[readerSettings.theme]).catch(() => {});
    }
  }, [readerSettings.theme]);

  useEffect(() => {
    return () => {
      const root = document.documentElement;
      delete root.dataset.readerTheme;
      if (!isMainWindow) {
        root.classList.remove("dark");
      }
    };
  }, []);

  useEffect(() => {
    const measure = () => {
      const el = workspaceRef.current;
      const inner = el
        ? el.clientWidth - WORKSPACE_PADDING_X
        : window.innerWidth - WORKSPACE_PADDING_X;
      setWorkspaceInnerWidth(Math.max(0, inner));
    };
    measure();
    const ro = workspaceRef.current ? new ResizeObserver(measure) : null;
    if (workspaceRef.current && ro) {
      ro.observe(workspaceRef.current);
    }
    window.addEventListener("resize", measure);
    return () => {
      ro?.disconnect();
      window.removeEventListener("resize", measure);
    };
  }, [loading, book?.id]);

  const handleHistoryChange = useCallback((canBack: boolean) => {
    const action = pendingHistoryActionRef.current;
    pendingHistoryActionRef.current = null;
    if (action === "back") {
      backPageStackRef.current.pop();
      if (currentPageNumRef.current !== null) {
        forwardPageStackRef.current.push(currentPageNumRef.current);
      }
    } else if (action === "forward") {
      forwardPageStackRef.current.pop();
      if (currentPageNumRef.current !== null) {
        backPageStackRef.current.push(currentPageNumRef.current);
      }
    } else if (canBack && pendingJumpFromPageRef.current !== null) {
      backPageStackRef.current.push(pendingJumpFromPageRef.current);
      forwardPageStackRef.current = [];
    }
    pendingJumpFromPageRef.current = null;
    if (!canBack) {
      backPageStackRef.current = [];
    }
    setCanGoBack(canBack);
    setJumpBackPage(backPageStackRef.current[backPageStackRef.current.length - 1] ?? null);
    if (backButtonTimerRef.current !== null) {
      window.clearTimeout(backButtonTimerRef.current);
      backButtonTimerRef.current = null;
    }
    if (canBack) {
      backButtonTimerRef.current = window.setTimeout(() => {
        setCanGoBack(false);
        backButtonTimerRef.current = null;
      }, 10000);
    }
  }, []);

  const clearActiveFlash = useCallback((deleteOverlay: boolean) => {
    if (flashTimerRef.current !== null) {
      window.clearTimeout(flashTimerRef.current);
      flashTimerRef.current = null;
    }
    const active = activeFlashRef.current;
    activeFlashRef.current = null;
    if (deleteOverlay && active && viewerHandleRef.current === active.handle) {
      void active.handle.deleteAnnotation({ value: active.cfi, flash: true });
    }
  }, []);

  const flashJumpLocation = useCallback((handle: ReaderViewerHandle, cfi: string) => {
    if (viewerHandleRef.current !== handle) return;
    const prev = activeFlashRef.current;
    if (flashTimerRef.current !== null) {
      window.clearTimeout(flashTimerRef.current);
      flashTimerRef.current = null;
    }
    if (prev && prev.handle === handle && prev.cfi !== cfi) {
      void handle.deleteAnnotation({ value: prev.cfi, flash: true });
    }
    const token = ++flashTokenRef.current;
    activeFlashRef.current = { handle, cfi, token };
    void handle.addAnnotation({ value: cfi, color: "#c27aff", flash: true });
    flashTimerRef.current = window.setTimeout(() => {
      if (activeFlashRef.current?.token !== token) return;
      activeFlashRef.current = null;
      flashTimerRef.current = null;
      if (viewerHandleRef.current === handle) {
        void handle.deleteAnnotation({ value: cfi, flash: true });
      }
    }, 3000);
  }, []);

  const resetHistoryState = useCallback(() => {
    if (backButtonTimerRef.current !== null) {
      window.clearTimeout(backButtonTimerRef.current);
      backButtonTimerRef.current = null;
    }
    clearActiveFlash(false);
    jumpNavTokenRef.current += 1;
    backPageStackRef.current = [];
    forwardPageStackRef.current = [];
    pendingHistoryActionRef.current = null;
    pendingJumpFromPageRef.current = null;
    setCanGoBack(false);
    setJumpBackPage(null);
  }, [clearActiveFlash]);

  useEffect(() => {
    return () => {
      clearActiveFlash(false);
    };
  }, [clearActiveFlash]);

  // Load book metadata and default settings from DB
  useEffect(() => {
    if (!bookId) return;
    let cancelled = false;
    dbSettingsLoaded.current = false;
    hasPdfAdaptOverrideRef.current = false;
    userTouchedPdfAdaptRef.current = false;
    bookFormatRef.current = null;
    setHasPdfAdaptOverride(false);
    setBook(null);
    setLoading(true);
    setBookReady(false);
    setInitError(false);
    setResolveSavedItemPages(undefined);
    setChapters([]);
    chaptersRef.current = [];
    setCurrentChapterIndex(-1);
    setPageInfo(null);
    setPdfSpreadRange(null);
    currentCfiRef.current = null;
    setCurrentCfi(null);
    setZoom(readInitialBookZoom(bookId));
    resetHistoryState();

    getBook(bookId)
      .then((b) => {
        if (cancelled) return;
        if (b && b.format === "pdf" && b.available === false) {
          viewerHandleRef.current = null;
          setInitError(true);
        }
        if (b && b.status === "unread") {
          setBook({ ...b, status: "reading" });
          void updateBookStatus(b.id, "reading")
            .then(() => {
              if (isStandaloneWindow) {
                void emitTo("main", "book-status-changed", b.id).catch(() => {});
              }
            })
            .catch(() => {
              if (!cancelled) {
                setBook((prev) => (prev?.id === b.id ? { ...prev, status: "unread" } : prev));
              }
            });
        } else {
          setBook(b);
        }
        if (isStandaloneWindow && b) {
          void setWindowTitle(b.title);
        }
      })
      .catch(() => {
        if (!cancelled) setBook(null);
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });

    let settingsSeq = 0;

    const applyGlobalSettingsSnapshot = (
      g: Record<string, string>,
      seq: number,
      isInitial: boolean,
    ) => {
      if (cancelled || seq !== settingsSeq) return;
      if (!isInitial) {
        if (hasPdfAdaptOverrideRef.current) return;
        if (bookFormatRef.current !== null && bookFormatRef.current !== "pdf") return;
        const nextAdapt = g.pdf_adapt_page_colors !== "false";
        setReaderSettings((prev) =>
          prev.pdfAdaptPageColors === nextAdapt
            ? prev
            : { ...prev, pdfAdaptPageColors: nextAdapt },
        );
        return;
      }

      const saved = localStorage.getItem(`reader-settings-${bookId}`);
      let bookSettings: Partial<ReaderSettingsState> = {};
      if (saved) {
        try {
          bookSettings = JSON.parse(saved) as Partial<ReaderSettingsState>;
        } catch {
          bookSettings = {};
        }
      }
      const globalFontSize = g.font_size ? parseInt(g.font_size) : readerSettingsRef.current.fontSize;
      globalFontSizeRef.current = globalFontSize;
      const globalPdfAdapt = g.pdf_adapt_page_colors !== "false";
      const hasSessionPdfAdapt = userTouchedPdfAdaptRef.current;
      const hasStoredPdfAdapt = typeof bookSettings.pdfAdaptPageColors === "boolean";
      const hasBookPdfAdapt = hasSessionPdfAdapt || hasStoredPdfAdapt;
      hasPdfAdaptOverrideRef.current = hasBookPdfAdapt;
      setHasFontSizeOverride(bookSettings.fontSize !== undefined);
      setHasPdfAdaptOverride(hasBookPdfAdapt);
      setReaderSettings((prev) => ({
        ...prev,
        theme: bookSettings.theme || (g.reader_theme as ReaderSettingsState["theme"]) || prev.theme,
        brightness: bookSettings.brightness ?? (g.brightness ? parseInt(g.brightness) : prev.brightness),
        pageColumns: bookSettings.pageColumns ?? (g.page_columns ? parseInt(g.page_columns) as ReaderSettingsState["pageColumns"] : prev.pageColumns),
        font: bookSettings.font || (g.font_family as ReaderSettingsState["font"]) || prev.font,
        fontSize: bookSettings.fontSize ?? globalFontSize,
        readingMode: bookSettings.readingMode || (g.reading_mode as ReaderSettingsState["readingMode"]) || prev.readingMode,
        lineSpacing: bookSettings.lineSpacing ?? (g.line_spacing ? parseFloat(g.line_spacing) : prev.lineSpacing),
        charSpacing: bookSettings.charSpacing ?? (g.char_spacing ? parseInt(g.char_spacing) : prev.charSpacing),
        wordSpacing: bookSettings.wordSpacing ?? (g.word_spacing ? parseInt(g.word_spacing) : prev.wordSpacing),
        margins: bookSettings.margins ?? (g.margins ? parseInt(g.margins) : prev.margins),
        pdfAdaptPageColors: hasSessionPdfAdapt
          ? prev.pdfAdaptPageColors
          : hasStoredPdfAdapt
            ? bookSettings.pdfAdaptPageColors!
            : globalPdfAdapt,
      }));
      const savedZoom = localStorage.getItem(`reader-zoom-${bookId}`);
      if (savedZoom === "fit") {
        setZoom("fit");
      } else {
        const parsedZoom = savedZoom ? parseInt(savedZoom, 10) : NaN;
        if (Number.isFinite(parsedZoom) && parsedZoom >= 50 && parsedZoom <= 300) {
          setZoom(parsedZoom);
        }
      }
      dbSettingsLoaded.current = true;
    };

    const fetchGlobalSettings = (isInitial: boolean) => {
      const seq = ++settingsSeq;
      getAllSettings()
        .then((g) => applyGlobalSettingsSnapshot(g, seq, isInitial))
        .catch(() => {});
    };

    // Subscribe before fetching initial settings so changes arriving while getBook() or the
    // initial snapshot are in flight are never missed, and monotonic seq drops stale responses.
    let unlistenSettings: (() => void) | undefined;
    void listen("settings-changed", () => {
      if (cancelled) return;
      fetchGlobalSettings(!dbSettingsLoaded.current);
    })
      .then((fn) => {
        if (cancelled) {
          fn();
        } else {
          unlistenSettings = fn;
        }
      })
      .catch(() => {});

    fetchGlobalSettings(true);

    return () => {
      cancelled = true;
      unlistenSettings?.();
    };
  }, [bookId, resetHistoryState]);

  // Persist reader settings to localStorage when they change — only after load completes
  // to avoid overwriting saved values with defaults during initialization
  useEffect(() => {
    if (!dbSettingsLoaded.current) return;
    const storedSettings = getStoredReaderSettings(
      readerSettings,
      hasFontSizeOverride,
      hasPdfAdaptOverride,
    );
    localStorage.setItem(`reader-settings-${bookId}`, JSON.stringify(storedSettings));
  }, [readerSettings, bookId, hasFontSizeOverride, hasPdfAdaptOverride]);

  // Persist per-book PDF zoom after load. Debounce to avoid thrashing during
  // rapid zoom-button clicks; only write once the user settles.
  useEffect(() => {
    if (!dbSettingsLoaded.current) return;
    if (book?.format !== "pdf") return;
    const handle = window.setTimeout(() => {
      localStorage.setItem(`reader-zoom-${bookId}`, zoom === "fit" ? "fit" : String(zoom));
    }, 500);
    return () => window.clearTimeout(handle);
  }, [zoom, bookId, book?.format]);

  // Persist per-book reader window size. Standalone reader windows are
  // labelled `reader-${bookId}`; openReaderWindow reads this key back on
  // next open so the window restores to the size the user left it at.
  useEffect(() => {
    if (!isStandaloneWindow || !bookId) return;
    let timer: number | null = null;
    const unlistenPromise = onWindowResized((logical) => {
      if (timer !== null) window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        try {
          localStorage.setItem(
            `reader-window-${bookId}`,
            JSON.stringify({ width: Math.round(logical.width), height: Math.round(logical.height) }),
          );
        } catch { /* window may have closed */ }
      }, 500);
    });
    return () => {
      if (timer !== null) window.clearTimeout(timer);
      unlistenPromise.then((fn) => fn()).catch(() => {});
    };
  }, [bookId]);

  const goBackInHistory = useCallback(() => {
    if (!viewerHandleRef.current?.history.canGoBack) return;
    jumpNavTokenRef.current += 1;
    pendingHistoryActionRef.current = "back";
    viewerHandleRef.current.history.back();
  }, []);

  const goForwardInHistory = useCallback(() => {
    if (!viewerHandleRef.current?.history.canGoForward) return;
    jumpNavTokenRef.current += 1;
    pendingHistoryActionRef.current = "forward";
    viewerHandleRef.current.history.forward();
  }, []);

  const handleToolbarLibraryClick = useCallback(() => {
    if (isStandaloneWindow) {
      void focusWindow("main");
    } else {
      navigate("/");
    }
  }, [navigate]);

  const handleBackToLibrary = useCallback(() => {
    if (isStandaloneWindow) {
      void focusWindow("main").finally(() => window.close());
    } else {
      navigate("/");
    }
  }, [navigate]);

  const handleOpenInWords = useCallback(
    (wordId?: string) => {
      if (isStandaloneWindow) {
        void emitTo("main", "navigate-main-route", {
          route: "words",
          wordId: wordId ?? null,
        });
        void focusWindow("main");
      } else {
        const params = new URLSearchParams({ route: "words" });
        if (wordId) params.set("wordId", wordId);
        navigate(`/?${params.toString()}`);
      }
    },
    [navigate],
  );

  // Initialize foliate-js for non-PDF books (EPUB and other formats).
  useEffect(() => {
    if (!book || book.format === "pdf" || !viewerRef.current) return;

    const container = viewerRef.current;
    container.innerHTML = "";
    setBookReady(false);
    setResolveSavedItemPages(undefined);

    if (book.available === false) {
      setInitError(true);
      return;
    }

    setInitError(false);

    let cancelled = false;
    let effectView: FoliateView | null = null;
    let effectHandle: ReaderViewerHandle | null = null;
    let cleanupRendererRelocateCapture: (() => void) | null = null;

    const disposeEffectView = () => {
      cleanupRendererRelocateCapture?.();
      cleanupRendererRelocateCapture = null;
      const target = effectView;
      if (!target) return;
      if (foliateViewRef.current === target) {
        foliateViewRef.current = null;
      }
      if (effectHandle && viewerHandleRef.current === effectHandle) {
        viewerHandleRef.current = null;
      }
      try {
        target.close?.();
      } catch {
        // Uninitialized foliate-view has no renderer yet.
      }
      target.remove();
    };

    const initFoliate = async () => {
      // Load foliate-js web components (from public/ dir, loaded as native ES module)
      if (!customElements.get("foliate-view")) {
        await new Promise<void>((resolve, reject) => {
          const script = document.createElement("script");
          script.type = "module";
          script.src = "/foliate-js/view.js";
          script.onload = () => resolve();
          script.onerror = () => reject(new Error("Failed to load foliate-js"));
          document.head.appendChild(script);
        });
        // Wait for custom element to be defined
        await customElements.whenDefined("foliate-view");
      }

      if (cancelled) return;

      // Fetch EPUB as blob before attaching foliate-view so a missing or
      // unreadable file never leaves a partial element mounted.
      const fileUrl = convertFileSrc(book.file_path);
      const response = await fetch(fileUrl);
      if (response.ok === false) {
        throw new Error(`Failed to fetch book file (${response.status})`);
      }
      const blob = new File([await response.blob()], "book.epub");

      if (cancelled) return;

      const view = document.createElement("foliate-view") as FoliateView;
      view.style.display = "block";
      view.style.width = "100%";
      view.style.height = "100%";
      effectView = view;
      effectHandle = createFoliateViewerHandle(view);
      container.appendChild(view);
      foliateViewRef.current = view;
      viewerHandleRef.current = effectHandle;

      await view.open(blob);

      if (cancelled) {
        disposeEffectView();
        return;
      }

      // Set reading mode and layout
      const isScrolling = readerSettings.readingMode === "scrolling";
      view.renderer.setAttribute("flow", isScrolling ? "scrolled" : "paginated");
      view.renderer.setAttribute("gap", "5%");
      view.renderer.setAttribute("max-inline-size", "1000px");
      view.renderer.setAttribute("max-column-count", String(readerSettings.pageColumns));

      // Apply styles
      view.renderer.setStyles?.(getReaderCSS(readerSettings));

      // Load TOC
      const toc = view.book.toc;
      if (toc) {
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        const tocHref = (item: any): string | undefined => {
          if (typeof item.href !== "string" || item.href === "" || item.href === "null") return undefined;
          return item.href;
        };
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        const firstHref = (item: any): string | undefined => {
          const href = tocHref(item);
          if (href) return href;
          // eslint-disable-next-line @typescript-eslint/no-explicit-any
          return item.subitems?.map((child: any) => firstHref(child)).find(Boolean);
        };
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        const flattenToc = (items: any[], depth = 0, parentTitle?: string): TocChapter[] =>
          // eslint-disable-next-line @typescript-eslint/no-explicit-any
          items.flatMap((item: any) => {
            const title = item.label?.trim() || "";
            const breadcrumb = parentTitle && title ? `${parentTitle} · ${title}` : title || parentTitle;
            return [
              { title, breadcrumb, href: tocHref(item), targetHref: firstHref(item), depth },
              ...(item.subitems ? flattenToc(item.subitems, depth + 1, breadcrumb) : []),
            ];
          });
        const chs = flattenToc(toc);
        chaptersRef.current = chs;
        setChapters(chs);
      }

      // Track whether a relocate stems from initial layout or non-navigational
      // reflow ("anchor") so reopening a book never overwrites Finished status
      // or emits a spurious sync edit, while deliberate navigation still saves.
      let initializingView = true;
      let hasDeliberatelyNavigated = false;
      let initialLayoutCfi: string | null = null;
      let lastRendererReason: string | undefined;
      const renderer = view.renderer as (EventTarget & Node) | undefined;
      const rendererRoot = (view as unknown as HTMLElement).shadowRoot;
      if (renderer && rendererRoot && rendererRoot.contains(renderer)) {
        // Capture on the ancestor shadowRoot so CAPTURING_PHASE observes
        // `ev.detail.reason` strictly BEFORE `view.js`'s AT_TARGET listener on
        // `view.renderer` emits `view`'s stripped `relocate` event.
        const onCaptureRendererRelocate: EventListener = (ev: Event) => {
          if (ev.target === renderer) {
            lastRendererReason = (ev as CustomEvent).detail?.reason;
          }
        };
        const onClearRendererRelocate: EventListener = () => {
          lastRendererReason = undefined;
        };
        rendererRoot.addEventListener("relocate", onCaptureRendererRelocate, { capture: true });
        renderer.addEventListener("relocate", onClearRendererRelocate);
        cleanupRendererRelocateCapture = () => {
          rendererRoot.removeEventListener("relocate", onCaptureRendererRelocate, { capture: true });
          renderer.removeEventListener("relocate", onClearRendererRelocate);
        };
      }

      // Listen for location changes
      view.addEventListener("relocate", ((e: CustomEvent) => {
        const { fraction, location, section, tocItem, cfi, time, reason } = e.detail;
        const effectiveReason = lastRendererReason ?? reason;
        lastRendererReason = undefined;

        const isInitialOrLayout =
          initializingView ||
          effectiveReason === "anchor" ||
          (!hasDeliberatelyNavigated &&
            initialLayoutCfi !== null &&
            cfi === initialLayoutCfi);
        if (isInitialOrLayout) {
          if (!hasDeliberatelyNavigated && typeof cfi === "string") {
            initialLayoutCfi = cfi;
          }
        } else {
          hasDeliberatelyNavigated = true;
        }

        const pct = Math.round((fraction ?? 0) * 100);
        setProgress(pct);
        currentCfiRef.current = cfi;
        setCurrentCfi(cfi ?? null);

        const remaining =
          typeof time?.total === "number" && Number.isFinite(time.total) && time.total > 0
            ? time.total
            : null;
        setTimeLeftMinutes(remaining);

        const nextPageInfo = getPageInfoFromRelocate({ location, section }, book.format);
        if (nextPageInfo) {
          currentPageNumRef.current = nextPageInfo.current;
          setPageInfo(nextPageInfo);
        }

        if (tocItem) {
          const exactIdx = chaptersRef.current.findIndex((c) => c.href === tocItem.href);
          const idx = exactIdx !== -1
            ? exactIdx
            : chaptersRef.current.findIndex((c) => c.targetHref === tocItem.href);
          if (idx !== -1) setCurrentChapterIndex(idx);
        }

        if (bookId) {
          updateReadingProgress(bookId, pct, cfi, isInitialOrLayout).catch(() => {});
        }
      }) as EventListener);

      view.addEventListener("link", () => {
        pendingJumpFromPageRef.current = currentPageNumRef.current;
      });

      // Track navigation history for back button. Auto-hide 10s after the
      // last jump so it doesn't linger once the reader has settled.
      view.history.addEventListener("index-change", () => {
        handleHistoryChange(view.history.canGoBack);
      });

      // Handle section loads — styles, zoom, text selection, keyboard, highlights
      view.addEventListener("load", ((e: CustomEvent) => {
        const { doc, index } = e.detail;
        view.renderer.setStyles?.(getReaderCSS(readerSettingsRef.current));
        if (book.format === "epub") void refreshAppZoom();

        // Text selection tracking
        doc.addEventListener("mouseup", () => {
          const sel = doc.getSelection?.();
          const text = sel?.toString().trim();
          if (text && sel.rangeCount > 0) {
            const range = sel.getRangeAt(0);
            const cfi = view.getCFI(index, range);
            selectedTextRef.current = { text, cfi };
          }
        });

        // Context menu inside content
        // foliate-js renders in iframes; clientX/Y are relative to the
        // iframe viewport. Use frameElement to get the iframe's offset.
        doc.addEventListener("contextmenu", (ev: MouseEvent) => {
          ev.preventDefault();
          const sel = doc.getSelection?.();
          const text = sel?.toString().trim();
          if (text) {
            const iframe = doc.defaultView?.frameElement as HTMLElement | null;
            let offsetX = 0, offsetY = 0;
            if (iframe) {
              const rect = iframe.getBoundingClientRect();
              offsetX = rect.left;
              offsetY = rect.top;
            }
            // Extract surrounding context and CFI from the current DOM Range selection
            let sentence = text;
            let sentenceOffset = 0;
            let currentCfi: string | undefined;
            if (sel.rangeCount > 0) {
              const range = sel.getRangeAt(0);
              try {
                const resolved = view.getCFI(index, range);
                if (resolved) {
                  currentCfi = resolved;
                  selectedTextRef.current = { text, cfi: resolved };
                }
              } catch {
                // Fall back to sentence-based identity when current range CFI is unavailable.
              }
              let node: Node | null = range.startContainer;
              // Walk up to the nearest block-level element
              const blockTags = new Set(["P", "DIV", "LI", "BLOCKQUOTE", "TD", "TH", "H1", "H2", "H3", "H4", "H5", "H6", "SECTION", "ARTICLE", "ASIDE", "FIGCAPTION", "DT", "DD"]);
              while (node && node !== doc.body && !(node.nodeType === 1 && blockTags.has((node as Element).tagName))) {
                node = node.parentNode;
              }
              // Fall back to body if no block element found
              const contextNode = node && node !== doc.body ? node : range.startContainer.parentElement;
              if (contextNode && contextNode.nodeType === 1) {
                const extracted = extractRangeSelectionContext(contextNode as Element, range, text);
                sentence = extracted.sentence;
                sentenceOffset = extracted.matchStart;
              }
            }
            setContextMenu({
              x: ev.clientX + offsetX,
              y: ev.clientY + offsetY,
              text,
              sentence,
              sentenceOffset,
              cfiRange: currentCfi,
              sectionIndex: typeof index === "number" ? index : undefined,
            });
          }
        });

        // Keyboard navigation inside content docs
        doc.addEventListener("keydown", (ev: KeyboardEvent) => {
          if ((ev.metaKey || ev.ctrlKey) && ev.key === "[") {
            ev.preventDefault();
            goBackInHistory();
          } else if ((ev.metaKey || ev.ctrlKey) && ev.key === "]") {
            ev.preventDefault();
            goForwardInHistory();
          } else if (
            isMainWindow
              ? handleAppZoomShortcut(ev)
              : handleReaderZoomShortcut(ev, book.format)
          ) return;
          else if (ev.key === "ArrowLeft") view.prev();
          else if (ev.key === "ArrowRight") view.next();
        });

        // Click to dismiss context menu and highlight toolbar
        doc.addEventListener("click", () => {
          setContextMenu(null);
          setHighlightToolbar(null);
        });

        doc.addEventListener("mousedown", () => {
          // getContents() lives on the renderer, not the View element.
          const contents = view.renderer?.getContents?.() ?? [];
          for (const { doc: otherDoc } of contents) {
            if (otherDoc && otherDoc !== doc) {
              otherDoc.defaultView?.getSelection()?.removeAllRanges();
            }
          }
          setHighlightToolbar(null);
        });
      }) as EventListener);

      // Highlight overlay system
      view.addEventListener("create-overlay", ((e: CustomEvent) => {
        const { index: _sectionIndex } = e.detail; // eslint-disable-line @typescript-eslint/no-unused-vars
        // Load highlights for this section
        if (bookId) {
          invoke<Highlight[]>("list_highlights", { bookId }).then((hls) => {
            for (const hl of hls) {
              try {
                view.addAnnotation({ value: hl.cfi_range, color: hl.color });
              } catch {
                // Invalid CFI
              }
            }
          }).catch(() => {});
        }
      }) as EventListener);

      view.addEventListener("draw-annotation", ((e: CustomEvent) => {
        const { draw, annotation } = e.detail;
        draw(
          createAnnotationDrawCallback(
            annotation.color,
            () => readerSettingsRef.current.theme,
            false,
          ),
        );
      }) as EventListener);

      view.addEventListener("show-annotation", ((e: CustomEvent) => {
        const { value, index, range } = e.detail;
        // Find the highlight in the DB to get its id and color
        if (bookId) {
          invoke<Highlight[]>("list_highlights", { bookId }).then((hls) => {
            const hl = hls.find((h) => h.cfi_range === value);
            if (hl && range) {
              const rect = range.getBoundingClientRect();
              // The range is inside an iframe, offset to main viewport
              const iframe = range.startContainer?.ownerDocument?.defaultView?.frameElement as HTMLElement | null;
              let offsetX = 0, offsetY = 0;
              if (iframe) {
                const iframeRect = iframe.getBoundingClientRect();
                offsetX = iframeRect.left;
                offsetY = iframeRect.top;
              }
              setHighlightToolbar({
                x: rect.left + offsetX + rect.width / 2,
                y: rect.top + offsetY,
                highlightId: hl.id,
                cfiRange: hl.cfi_range,
                color: hl.color,
                text: hl.text_content ?? null,
                sectionIndex: typeof index === "number" ? index : undefined,
              });
            }
          }).catch(() => {});
        }
      }) as EventListener);

      const startCfi = currentCfiRef.current || book.current_cfi;
      const startLocation: string | undefined = startCfi || undefined;
      try {
        await view.init({ lastLocation: startLocation, showTextStart: !startLocation });
      } finally {
        initializingView = false;
      }

      if (cancelled) {
        disposeEffectView();
        return;
      }

      setResolveSavedItemPages(() => createSavedItemPageResolver(view, book.format));
      setBookReady(true);
    };

    initFoliate().catch((err) => {
      console.error("Failed to initialize foliate-js:", err);
      disposeEffectView();
      if (cancelled) return;
      setInitError(true);
    });

    return () => {
      cancelled = true;
      resetHistoryState();
      setResolveSavedItemPages(undefined);
      disposeEffectView();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [book]);

  // Apply reader settings reactively for foliate-js books
  useEffect(() => {
    if (book?.format === "pdf") return;
    const view = foliateViewRef.current;
    if (!view?.renderer) return;

    // Update styles (theme, font, spacing)
    view.renderer.setStyles?.(getReaderCSS(readerSettings));

    // Re-draw highlight overlays so light/dark highlight palettes match paper theme
    viewerHandleRef.current?.redrawAnnotations();

    // Update reading mode — foliate-js supports instant switching
    view.renderer.setAttribute("flow",
      readerSettings.readingMode === "scrolling" ? "scrolled" : "paginated"
    );

    // Update page columns (single page vs two pages)
    view.renderer.setAttribute("max-column-count", String(readerSettings.pageColumns));

    // Update max-inline-size for margins (narrower content = more margin)
    const baseWidth = 1000;
    const marginOffset = readerSettings.margins * 2;
    view.renderer.setAttribute("max-inline-size", `${Math.max(400, baseWidth - marginOffset)}px`);
  }, [readerSettings, book?.format, bookReady]);

  // Redraw PDF highlight overlays when theme or page color adaptation changes.
  useEffect(() => {
    if (book?.format !== "pdf" || !bookReady) return;
    viewerHandleRef.current?.redrawAnnotations();
  }, [book?.format, bookReady, readerSettings.theme, readerSettings.pdfAdaptPageColors]);

  const zoomRef = useRef<number | "fit">(zoom);
  zoomRef.current = zoom;

  // Effective fit-width percentage, updated as the viewer resizes. Used to
  // seed the numeric zoom when the user clicks +/- from fit mode so the
  // transition is smooth (e.g. fit≈1.47 → tap + → 150%, not 110%).
  const fitPctRef = useRef(100);
  const [fitPercent, setFitPercent] = useState(100);

  const handlePdfFitPercentChange = useCallback((computed: number) => {
    fitPctRef.current = computed;
    setFitPercent(computed);
  }, []);

  const handlePdfReady = useCallback(
    (payload: ViewerReadyPayload) => {
      viewerHandleRef.current = pdfViewerRef.current;
      chaptersRef.current = payload.chapters;
      setChapters(payload.chapters);
      setResolveSavedItemPages(() => payload.resolveSavedItemPages);
      setBookReady(true);

      if (bookId) {
        const activeHandle = pdfViewerRef.current;
        invoke<Highlight[]>("list_highlights", { bookId })
          .then((hls) => {
            if (!activeHandle || viewerHandleRef.current !== activeHandle) return;
            for (const hl of hls) {
              void activeHandle.addAnnotation({
                value: hl.cfi_range,
                color: hl.color,
                textContent: hl.text_content,
              });
            }
          })
          .catch(() => {});
      }
    },
    [bookId],
  );

  const handlePdfRelocate = useCallback(
    (payload: ViewerRelocatePayload) => {
      const pct = Math.round((payload.fraction ?? 0) * 100);
      setProgress(pct);
      currentCfiRef.current = payload.cfi;
      setCurrentCfi(payload.cfi ?? null);
      setTimeLeftMinutes(payload.timeLeftMinutes ?? null);

      if (payload.pageInfo) {
        currentPageNumRef.current = payload.pageInfo.current;
        setPageInfo(payload.pageInfo);
      }
      if (payload.spreadRange !== undefined) {
        setPdfSpreadRange(payload.spreadRange);
      }
      if (typeof payload.chapterIndex === "number") {
        setCurrentChapterIndex(payload.chapterIndex);
      }
      if (bookId && payload.cfi) {
        updateReadingProgress(
          bookId,
          pct,
          payload.cfi,
          Boolean(payload.isInitialLayout),
        ).catch(() => {});
      }
    },
    [bookId],
  );

  const handlePdfSelectionContextMenu = useCallback(
    (payload: ViewerSelectionContextMenuPayload) => {
      if (payload.cfiRange) {
        selectedTextRef.current = { text: payload.text, cfi: payload.cfiRange };
      }
      setContextMenu(payload);
    },
    [],
  );

  const handlePdfShowAnnotation = useCallback(
    (payload: ViewerShowAnnotationPayload) => {
      if (!bookId) return;
      invoke<Highlight[]>("list_highlights", { bookId })
        .then((hls) => {
          const hl = hls.find((h) => h.cfi_range === payload.value);
          if (!hl) return;
          setHighlightToolbar({
            x: payload.x,
            y: payload.y,
            highlightId: hl.id,
            cfiRange: hl.cfi_range,
            color: hl.color,
            text: hl.text_content ?? null,
            sectionIndex: payload.sectionIndex,
          });
        })
        .catch(() => {});
    },
    [bookId],
  );

  const handlePdfHistoryChange = useCallback(
    (payload: ViewerHistoryChangePayload) => {
      handleHistoryChange(payload.canGoBack);
    },
    [handleHistoryChange],
  );

  const handlePdfLinkJump = useCallback(() => {
    jumpNavTokenRef.current += 1;
    pendingJumpFromPageRef.current = currentPageNumRef.current;
  }, []);

  const handlePdfSurfaceClick = useCallback(() => {
    setContextMenu(null);
    setHighlightToolbar(null);
    setSettingsOpen(false);
  }, []);

  const handlePdfError = useCallback(() => {
    viewerHandleRef.current = null;
    setInitError(true);
  }, []);

  const applyZoom = useCallback((value: number | "fit") => {
    viewerHandleRef.current?.setZoom?.(value);
  }, []);

  const handleZoom = useCallback((delta: number) => {
    const base = zoomRef.current === "fit" ? fitPctRef.current : zoomRef.current;
    const next = Math.min(300, Math.max(50, Math.round((base + delta) / 10) * 10));
    applyZoom(next);
    setZoom(next);
  }, [applyZoom]);

  const resetPdfZoom = useCallback(() => {
    applyZoom("fit");
    setZoom("fit");
  }, [applyZoom]);

  const nudgeEpubFontSize = useCallback((direction: 1 | -1) => {
    setHasFontSizeOverride(true);
    setReaderSettings((current) => ({
      ...current,
      fontSize: nudgeFontSize(current.fontSize, direction),
    }));
  }, []);

  const resetEpubFontSize = useCallback(() => {
    setHasFontSizeOverride(false);
    setReaderSettings((current) => ({
      ...current,
      fontSize: globalFontSizeRef.current,
    }));
  }, []);

  const handleReaderZoomShortcut = useCallback((
    event: KeyboardEvent,
    format: Book["format"],
  ): boolean => {
    const action = zoomShortcutActionForEvent(event);
    if (action === null) return false;
    event.preventDefault();
    event.stopPropagation();
    if (format === "pdf") {
      if (action === "reset") resetPdfZoom();
      else handleZoom(action * 10);
    } else if (action === "reset") {
      resetEpubFontSize();
    } else {
      nudgeEpubFontSize(action);
    }
    return true;
  }, [handleZoom, nudgeEpubFontSize, resetEpubFontSize, resetPdfZoom]);

  const handleReaderSettingsChange = useCallback((settings: ReaderSettingsState) => {
    if (settings.fontSize !== readerSettingsRef.current.fontSize) {
      setHasFontSizeOverride(true);
    }
    if (settings.pdfAdaptPageColors !== readerSettingsRef.current.pdfAdaptPageColors) {
      userTouchedPdfAdaptRef.current = true;
      hasPdfAdaptOverrideRef.current = true;
      setHasPdfAdaptOverride(true);
    }
    setReaderSettings(settings);
  }, []);

  const dualIslandsAllowed = canShowDualIslands(workspaceInnerWidth, panelWidth);
  const dualIslandsAllowedRef = useRef(dualIslandsAllowed);
  dualIslandsAllowedRef.current = dualIslandsAllowed;

  const openSidePanel = useCallback((panel: Exclude<SidePanel, null>) => {
    if (!dualIslandsAllowedRef.current) setTocOpen(false);
    setSidePanel(panel);
  }, []);

  const togglePanel = (panel: Exclude<SidePanel, null>) => {
    setSidePanel((prev) => {
      if (prev === panel) return null;
      if (!dualIslandsAllowed) setTocOpen(false);
      return panel;
    });
  };

  useEffect(() => {
    if (!dualIslandsAllowed && tocOpen && sidePanel) {
      setTocOpen(false);
    }
  }, [dualIslandsAllowed, tocOpen, sidePanel]);

  // Keyboard navigation — parent document listener
  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key === "[") {
        e.preventDefault();
        goBackInHistory();
        return;
      }
      if ((e.metaKey || e.ctrlKey) && e.key === "]") {
        e.preventDefault();
        goForwardInHistory();
        return;
      }
      if (!isMainWindow && book?.format && handleReaderZoomShortcut(e, book.format)) return;
      const tag = (e.target as HTMLElement)?.tagName;
      if (tag === "INPUT" || tag === "TEXTAREA") return;
      const handle = viewerHandleRef.current;
      if (!handle) return;
      if (e.key === "ArrowLeft") {
        jumpNavTokenRef.current += 1;
        void handle.prev();
      } else if (e.key === "ArrowRight") {
        jumpNavTokenRef.current += 1;
        void handle.next();
      }
    };
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("keydown", handleKeyDown);
    };
  }, [book?.format, goBackInHistory, goForwardInHistory, handleReaderZoomShortcut]);

  const handleContextMenu = useCallback((e: React.MouseEvent) => {
    const selection = window.getSelection();
    const text = selection?.toString().trim();
    if (text) {
      e.preventDefault();
      let sentence = text;
      let sentenceOffset = 0;
      if (selection && selection.rangeCount > 0) {
        const range = selection.getRangeAt(0);
        let node: Node | null = range.startContainer;
        const blockTags = new Set(["P", "DIV", "LI", "BLOCKQUOTE", "TD", "TH", "H1", "H2", "H3", "H4", "H5", "H6"]);
        while (node && !(node.nodeType === 1 && blockTags.has((node as Element).tagName))) {
          node = node.parentNode;
        }
        if (node && node.nodeType === 1) {
          const extracted = extractRangeSelectionContext(node as Element, range, text);
          sentence = extracted.sentence;
          sentenceOffset = extracted.matchStart;
        }
      }
      setContextMenu({
        x: e.clientX,
        y: e.clientY,
        text,
        sentence,
        sentenceOffset,
        cfiRange: undefined,
      });
    }
  }, []);

  const panelRef = useRef<HTMLDivElement>(null);
  const panelWidthRef = useRef(panelWidth);
  panelWidthRef.current = panelWidth;

  const handlePanelResizePointerDown = useCallback((e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    e.preventDefault();
    isDragging.current = true;
    const handle = e.currentTarget;
    const pointerId = e.pointerId;
    const startX = e.clientX;
    const startWidth = panelWidthRef.current;
    let rafId = 0;
    let latestWidth = startWidth;
    let finished = false;

    // Signal to the active viewer to skip expensive re-renders during drag
    const activeHandle = viewerHandleRef.current;
    activeHandle?.setResizeDragging(true);

    const widthFromClientX = (clientX: number) => {
      const delta = startX - clientX;
      return Math.min(
        PANEL_MAX_WIDTH,
        Math.max(PANEL_MIN_WIDTH, startWidth + delta)
      );
    };

    const schedulePanelWidth = (width: number) => {
      latestWidth = width;
      if (rafId) return;
      rafId = requestAnimationFrame(() => {
        if (panelRef.current) {
          panelRef.current.style.width = `${latestWidth}px`;
        }
        rafId = 0;
      });
    };

    const cleanup = () => {
      window.removeEventListener("pointermove", handlePointerMove);
      window.removeEventListener("pointerup", handlePointerUp);
      window.removeEventListener("pointercancel", handlePointerCancel);
      window.removeEventListener("blur", handleWindowBlur);
      handle.removeEventListener("lostpointercapture", handleLostPointerCapture);
      try {
        if (handle.hasPointerCapture(pointerId)) {
          handle.releasePointerCapture(pointerId);
        }
      } catch { /* pointer capture can already be gone */ }
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
      // Remove drag signal — triggers one final relayout
      activeHandle?.setResizeDragging(false);
    };

    const finishDrag = (clientX?: number) => {
      if (finished) return;
      finished = true;
      isDragging.current = false;
      if (typeof clientX === "number") {
        latestWidth = widthFromClientX(clientX);
      }
      if (rafId) cancelAnimationFrame(rafId);
      if (panelRef.current) {
        panelRef.current.style.width = `${latestWidth}px`;
      }
      cleanup();
      setPanelWidth(latestWidth);
    };

    function handlePointerMove(e: PointerEvent) {
      if (!isDragging.current) return;
      schedulePanelWidth(widthFromClientX(e.clientX));
    }

    function handlePointerUp(e: PointerEvent) {
      finishDrag(e.clientX);
    }

    function handlePointerCancel() {
      finishDrag();
    }

    function handleWindowBlur() {
      finishDrag();
    }

    function handleLostPointerCapture() {
      finishDrag();
    }

    document.body.style.cursor = "col-resize";
    document.body.style.userSelect = "none";
    try {
      handle.setPointerCapture(pointerId);
    } catch { /* pointer capture is best-effort */ }
    window.addEventListener("pointermove", handlePointerMove);
    window.addEventListener("pointerup", handlePointerUp);
    window.addEventListener("pointercancel", handlePointerCancel);
    window.addEventListener("blur", handleWindowBlur);
    handle.addEventListener("lostpointercapture", handleLostPointerCapture);
  }, []);

  const navigateToChapter = useCallback((href: string) => {
    jumpNavTokenRef.current += 1;
    pendingJumpFromPageRef.current = currentPageNumRef.current;
    void viewerHandleRef.current?.goTo(href);
  }, []);

  const navigateToCfi = useCallback((cfi: string) => {
    jumpNavTokenRef.current += 1;
    pendingJumpFromPageRef.current = currentPageNumRef.current;
    void viewerHandleRef.current?.goTo(cfi);
  }, []);

  const navigateAndFlash = useCallback(
    (cfi: string) => {
      const handle = viewerHandleRef.current;
      if (!handle) return;
      pendingJumpFromPageRef.current = currentPageNumRef.current;
      const navToken = ++jumpNavTokenRef.current;
      void handle.goTo(cfi).then((committed) => {
        if (committed === false) return;
        if (jumpNavTokenRef.current !== navToken) return;
        flashJumpLocation(handle, cfi);
      });
    },
    [flashJumpLocation],
  );

  const consumedNavStartupRef = useRef<string | null>(null);

  const applyNavigationOptions = useCallback(
    (opts: ReaderWindowOptions) => {
      const cfi = opts.cfi || undefined;
      if (opts.openVocab) {
        openSidePanel("vocab");
        if (cfi) {
          navigateAndFlash(cfi);
        }
        return;
      }

      if (opts.quote) {
        setAiContext({ text: opts.quote, cfi });
        openSidePanel("ai");
      } else if (opts.openChat) {
        openSidePanel("ai");
      }

      if (opts.chatId) {
        setInitialChatNav({ chatId: opts.chatId, seq: ++chatNavSeqRef.current });
      }

      if (cfi) {
        jumpNavTokenRef.current += 1;
        pendingJumpFromPageRef.current = currentPageNumRef.current;
        void viewerHandleRef.current?.goTo(cfi);
      }
    },
    [openSidePanel, navigateAndFlash],
  );

  // Handle deep-link navigation on reader open (Chats, Words, Highlights, Home, Cmd+K)
  // Supports both location.state (main window) and URL search params (standalone window)
  useEffect(() => {
    if (!bookReady) return;
    const nav = parseReaderNavigation(
      location.state as ReaderWindowOptions | null,
      window.location.search,
    );
    if (!nav) return;
    const o = nav.options;
    const requestKey = `${nav.source}:${bookId ?? ""}:${Boolean(o.openVocab)}:${Boolean(o.openChat)}:${o.chatId ?? ""}:${o.cfi ?? ""}:${o.quote ?? ""}`;
    if (consumedNavStartupRef.current === requestKey) return;
    consumedNavStartupRef.current = requestKey;
    applyNavigationOptions(o);
    if (!isStandaloneWindow && nav.source === "state") {
      navigate(location.pathname, { replace: true });
    }
  }, [bookId, bookReady, location.state, location.pathname, navigate, applyNavigationOptions]);

  // Handle deep-link navigation delivered to an already-open reader window after focusWindow
  useEffect(() => {
    if (!bookReady) return;
    let active = true;
    const unlistenPromise = listenCurrentWindow<ReaderWindowOptions>(
      READER_NAVIGATE_EVENT,
      (event) => {
        if (!active || !event.payload) return;
        applyNavigationOptions(event.payload);
      },
    );
    return () => {
      active = false;
      void unlistenPromise.then((fn) => fn()).catch(() => {});
    };
  }, [bookReady, applyNavigationOptions]);

  const toggleTocPanel = () => {
    setTocOpen((open) => {
      const next = !open;
      if (next && !dualIslandsAllowed) setSidePanel(null);
      return next;
    });
    setSettingsOpen(false);
  };

  const handleTocNavigate = (page: number) => {
    const chapter = chapters[page - 1];
    if (chapter?.targetHref) navigateToChapter(chapter.targetHref);
  };

  const paperStyles = getThemeStyles(readerSettings.theme);
  const isDarkPaper = readerSettings.theme === "dark";
  const currentChapter =
    currentChapterIndex >= 0 && currentChapterIndex < chapters.length
      ? chapters[currentChapterIndex]
      : undefined;

  const pdfPageRangeLabel = useMemo(() => {
    if (!pageInfo) return null;
    if (readerSettings.pageColumns === 2) {
      if (pdfSpreadRange && pdfSpreadRange.end > pdfSpreadRange.start) {
        return t("reader.pageRangeOf", {
          start: pdfSpreadRange.start,
          end: pdfSpreadRange.end,
          total: pageInfo.total,
        });
      }
      if (readerSettings.readingMode === "scrolling") {
        const start = pageInfo.current % 2 === 1 ? pageInfo.current : Math.max(1, pageInfo.current - 1);
        const end = Math.min(pageInfo.total, start + 1);
        if (end > start) {
          return t("reader.pageRangeOf", { start, end, total: pageInfo.total });
        }
      }
    }
    return t("reader.pageOf", { current: pageInfo.current, total: pageInfo.total });
  }, [pageInfo, pdfSpreadRange, readerSettings.pageColumns, readerSettings.readingMode, t]);

  const timeLeftLabel = useMemo(() => {
    if (timeLeftMinutes === null || timeLeftMinutes <= 0) return null;
    if (timeLeftMinutes < 60) {
      return t("reader.timeLeftMinutes", { count: Math.max(1, Math.round(timeLeftMinutes)) });
    }
    return t("reader.timeLeftHours", { count: Math.max(1, Math.round(timeLeftMinutes / 60)) });
  }, [timeLeftMinutes, t]);

  const shellClass = readerShellClassForTheme(readerSettings.theme);

  if (loading || !book) {
    return (
      <div
        className={`flex flex-col h-screen ${shellClass} ${
          isWin ? "overflow-hidden" : `items-center justify-center ${loading ? "gap-3" : "gap-4"}`
        }`}
      >
        {isWin && (
          <header
            data-drag-region
            className="h-16 px-3 sm:px-6 py-3.5 shrink-0 flex items-center justify-end relative select-none"
          >
            <WindowControls showDivider={false} />
          </header>
        )}
        <div
          className={
            isWin
              ? `flex-1 flex flex-col items-center justify-center ${loading ? "gap-3" : "gap-4"}`
              : "contents"
          }
        >
          {loading ? (
            <>
              <Loader2 size={24} className="animate-spin text-text-tertiary" />
              <p className="text-text-secondary text-[14px]">{t("reader.loading")}</p>
            </>
          ) : (
            <>
              <p className="text-[15px] font-medium text-text-primary">{t("reader.bookNotFound")}</p>
              <Button appearance="dawn" variant="secondary" size="md" onClick={handleBackToLibrary}>
                <ArrowLeft size={16} />
                <span>{t("reader.backToLibrary")}</span>
              </Button>
            </>
          )}
        </div>
      </div>
    );
  }

  const toolbarSubtitle =
    book.format === "pdf"
      ? ["PDF", currentChapter?.title, pdfPageRangeLabel].filter(Boolean).join(" · ")
      : currentChapter?.breadcrumb || book.author;

  const progressPillLabel =
    book.format === "pdf"
      ? (pdfPageRangeLabel ?? `${progress}%`)
      : chapters.length > 0 && currentChapterIndex >= 0
        ? t("reader.chapterOf", { current: currentChapterIndex + 1, total: chapters.length })
        : pageInfo
          ? t("reader.pageOf", { current: pageInfo.current, total: pageInfo.total })
          : `${progress}%`;

  const pdfAppearance = resolvePdfThemeAppearance(
    readerSettings.theme,
    readerSettings.pdfAdaptPageColors,
  );

  const paperSurfaceStyle: React.CSSProperties = {
    backgroundColor:
      book.format === "pdf"
        ? pdfAppearance.gutterBg
        : paperStyles.body,
    borderColor: paperStyles.border,
    color: paperStyles.text,
    ...getReaderScrollbarVars(book.format, readerSettings.theme),
  } as React.CSSProperties;

  return (
    <div className={`flex flex-col h-screen ${shellClass} overflow-hidden`}>
      {/* Invisible overlay to close popovers when clicking anywhere */}
      {settingsOpen && (
        <div
          className="fixed inset-0 z-40"
          onMouseDown={(e) => { e.preventDefault(); setSettingsOpen(false); }}
        />
      )}

      {/* 64px Dawn Reader Toolbar */}
      <header
        data-drag-region={isMac || isWin ? "" : undefined}
        className={
          isWin
            ? "h-16 px-3 sm:px-6 py-3.5 shrink-0 flex items-center justify-between gap-2 sm:gap-4 relative select-none"
            : "h-16 px-6 py-3.5 shrink-0 flex items-center justify-between gap-4 relative select-none"
        }
      >
        {/* Left cluster */}
        <div
          className={
            isWin ? "flex items-center gap-2 sm:gap-4 min-w-0" : "flex items-center gap-4 min-w-0"
          }
        >
          {isMac && <div className={`${MAC_TRAFFIC_LIGHT_SPACER_CLASS} h-3 shrink-0`} aria-hidden="true" />}

          <IconButton
            onClick={handleToolbarLibraryClick}
            aria-label={t("reader.backToLibrary")}
            title={t("reader.backToLibrary")}
            className={isWin ? "max-sm:size-8" : undefined}
          >
            <ChevronLeft size={16} />
          </IconButton>

          <IconButton
            active={tocOpen}
            aria-label={t(tocOpen ? "reader.tocClose" : "reader.tocOpen")}
            aria-expanded={tocOpen}
            title={t(tocOpen ? "reader.tocClose" : "reader.tocOpen")}
            onClick={toggleTocPanel}
            className={isWin ? "max-sm:size-8" : undefined}
          >
            <List size={16} />
          </IconButton>

          <div className="flex flex-col gap-px min-w-0">
            <h1 className="text-[14px] font-semibold text-text-primary leading-[18px] truncate">
              {book.title}
            </h1>
            {toolbarSubtitle && (
              <span className="text-[12px] text-text-tertiary leading-4 truncate">
                {toolbarSubtitle}
              </span>
            )}
          </div>
        </div>

        {/* Right cluster */}
        <div
          className={
            isWin
              ? "flex items-center gap-1.5 sm:gap-2 shrink-0"
              : "flex items-center gap-2 shrink-0"
          }
        >
          <IconButton
            ref={settingsAnchorRef}
            active={settingsOpen}
            aria-label={t("readerSettings.typography")}
            title={t("readerSettings.typography")}
            className={isWin ? "max-sm:size-8" : undefined}
            onClick={() => {
              setSettingsOpen((open) => !open);
              setTocOpen(false);
            }}
          >
            <Type size={16} />
          </IconButton>
          <ReaderSettings
            open={settingsOpen}
            onClose={() => setSettingsOpen(false)}
            anchorRef={settingsAnchorRef}
            settings={readerSettings}
            onSettingsChange={handleReaderSettingsChange}
            bookFormat={book.format}
          />

          <IconButton
            active={sidePanel === "bookmarks"}
            aria-label={t("reader.bookmarksAndHighlights")}
            title={t("reader.bookmarksAndHighlights")}
            className={isWin ? "max-sm:size-8" : undefined}
            onClick={() => togglePanel("bookmarks")}
          >
            <Bookmark size={16} />
          </IconButton>

          <IconButton
            active={sidePanel === "vocab"}
            aria-label={t("vocab.title")}
            title={t("vocab.title")}
            className={isWin ? "max-sm:size-8" : undefined}
            onClick={() => togglePanel("vocab")}
          >
            <Languages size={16} />
          </IconButton>

          <IconButton
            active={sidePanel === "ai"}
            aria-label={t("reader.aiAssistant")}
            title={t("reader.aiAssistant")}
            className={isWin ? "max-sm:size-8" : undefined}
            onClick={() => togglePanel("ai")}
          >
            <Sparkles size={16} />
          </IconButton>
          <WindowControls />
        </div>
      </header>

      {/* Body workspace */}
      <div ref={workspaceRef} className="flex-1 min-h-0 flex gap-4 px-5 pb-5 pt-0">
        <TableOfContents
          open={tocOpen}
          chapters={tocChapters}
          currentPage={currentChapterIndex + 1}
          onNavigate={handleTocNavigate}
          onClose={() => setTocOpen(false)}
        />

        {/* Floating Paper Island */}
        <main
          className="flex-1 min-w-0 h-full relative rounded-surface border shadow-glass overflow-hidden @container/paper"
          style={paperSurfaceStyle}
          onContextMenu={handleContextMenu}
          onClick={(e) => {
            setSettingsOpen(false);
            if (book.format !== "pdf") {
              // Clicks inside the EPUB iframe don't bubble out, so this fires
              // only on margins around the page; drop any lingering selection.
              viewerHandleRef.current?.deselect();
            } else if (!(e.target as HTMLElement | null)?.closest('[data-testid="pdf-viewer"]')) {
              viewerHandleRef.current?.deselect();
            }
            setHighlightToolbar(null);
          }}
        >
          {/* Reserve 72px (or 108px below 700px Paper width where jump-back stacks
              above the pill) so content never sits behind floating controls and
              viewport height stays constant when jump-back appears or disappears. */}
          <div
            className="w-full h-full flex flex-col pb-[108px] @[700px]/paper:pb-[72px]"
            style={{
              backgroundColor:
                book.format === "pdf"
                  ? pdfAppearance.gutterBg
                  : paperStyles.body,
              filter: `brightness(${readerSettings.brightness / 100})`,
            }}
          >
            {book.format === "pdf" ? (
              <div
                className="w-full flex-1 min-h-0"
                style={{
                  backgroundColor: pdfAppearance.gutterBg,
                }}
              >
                {book.available !== false && !initError && (
                  <PdfViewer
                    key={book.id}
                    ref={pdfViewerRef}
                    fileUrl={convertFileSrc(book.file_path)}
                    initialCfi={book.current_cfi}
                    initialProgress={book.progress}
                    readingMode={readerSettings.readingMode}
                    pageColumns={readerSettings.pageColumns}
                    zoom={zoom}
                    theme={readerSettings.theme}
                    adaptPdfColors={readerSettings.pdfAdaptPageColors}
                    onReady={handlePdfReady}
                    onRelocate={handlePdfRelocate}
                    onFitPercentChange={handlePdfFitPercentChange}
                    onSelectionContextMenu={handlePdfSelectionContextMenu}
                    onShowAnnotation={handlePdfShowAnnotation}
                    onHistoryChange={handlePdfHistoryChange}
                    onLinkJump={handlePdfLinkJump}
                    onSurfaceClick={handlePdfSurfaceClick}
                    onError={handlePdfError}
                  />
                )}
              </div>
            ) : (
              <div
                ref={viewerRef}
                className="w-full flex-1 min-h-0"
              />
            )}
          </div>

          {initError && (
            <div className="absolute inset-0 z-20 flex items-center justify-center bg-paper/95">
              <div className="flex flex-col items-center gap-3 max-w-[420px] px-8 text-center">
                <AlertCircle size={24} className="text-danger" />
                <span className="text-[15px] font-medium text-text-primary">
                  {t("reader.openFailed")}
                </span>
                <Button appearance="dawn" variant="secondary" size="sm" onClick={handleBackToLibrary}>
                  <ArrowLeft size={14} />
                  <span>{t("reader.backToLibrary")}</span>
                </Button>
              </div>
            </div>
          )}

              {!bookReady && !initError && (
                <div
                  className="absolute inset-0 z-20 flex items-center justify-center"
                  style={{ backgroundColor: paperSurfaceStyle.backgroundColor }}
                >
                  <div className="flex flex-col items-center gap-3">
                    <Loader2 size={24} className="animate-spin text-text-tertiary" />
                    <span className="text-[14px] text-text-secondary">
                      {t("reader.preparingBook")}
                    </span>
                  </div>
                </div>
              )}

              {/* Bottom floating pills */}
              {bookReady && !initError && (
                <ReaderBottomPills
                  bookFormat={book.format}
                  isDarkPaper={isDarkPaper}
                  canGoBack={canGoBack}
                  jumpBackPage={jumpBackPage}
                  onGoBack={goBackInHistory}
                  progress={progress}
                  progressPillLabel={progressPillLabel}
                  timeLeftLabel={timeLeftLabel}
                  zoom={zoom}
                  fitPercent={fitPercent}
                  onZoom={handleZoom}
                  onResetPdfZoom={resetPdfZoom}
                  onPrev={() => {
                    jumpNavTokenRef.current += 1;
                    void viewerHandleRef.current?.prev();
                  }}
                  onNext={() => {
                    jumpNavTokenRef.current += 1;
                    void viewerHandleRef.current?.next();
                  }}
                />
              )}
            </main>

            {sidePanel && (
              <div
                onPointerDown={handlePanelResizePointerDown}
                className="w-4 -mx-4 h-full shrink-0 cursor-col-resize touch-none flex items-center justify-center group z-10"
              >
                <div className="w-1 h-12 rounded-full bg-transparent group-hover:bg-accent/40 transition-colors" />
              </div>
            )}

            <div
              ref={panelRef}
              className={sidePanel ? "shrink-0 min-w-0 h-full" : "hidden"}
              style={{
                width: panelWidth,
                maxWidth: tocOpen && dualIslandsAllowed ? "calc(100% - 572px)" : "calc(100% - 256px)",
              }}
            >
              <div
                className={
                  sidePanel === "ai"
                    ? "h-full rounded-surface overflow-hidden reader-island"
                    : "hidden"
                }
              >
                <AiPanel
                  bookId={bookId}
                  bookTitle={book.title}
                  bookAuthor={book.author}
                  currentChapter={currentChapter?.title}
                  context={aiContext}
                  initialChatId={initialChatNav.chatId}
                  initialChatSeq={initialChatNav.seq}
                  visible={sidePanel === "ai"}
                  onContextConsumed={() => setAiContext(undefined)}
                  onNavigateToCfi={navigateAndFlash}
                  onClose={() => setSidePanel(null)}
                />
              </div>
              {sidePanel === "bookmarks" && bookId && (
                <BookmarksPanel
                  bookId={bookId}
                  bookTitle={book.title}
                  currentCfi={currentCfi}
                  highlightVersion={highlightVersion}
                  onNavigate={navigateToCfi}
                  onAsk={(text, cfi, page) => {
                    const resolvedPage =
                      page ??
                      (book.format === "pdf" && cfi
                        ? resolvePdfPageFromCfi(cfi, viewerHandleRef.current?.getPageCount() ?? book.pages ?? 0)
                        : null);
                    setAiContext({ text, cfi, page: resolvedPage });
                    openSidePanel("ai");
                  }}
                  onRemoveHighlight={(cfiRange) => {
                    void viewerHandleRef.current?.deleteAnnotation({ value: cfiRange });
                  }}
                  getCurrentCfi={() => currentCfiRef.current}
                  getCurrentLabel={() => currentChapter?.title || t("common.bookmark")}
                  resolvePages={resolveSavedItemPages}
                />
              )}
              {sidePanel === "vocab" && bookId && (
                <div className="h-full rounded-surface overflow-hidden reader-island">
                  <DictionaryPanel
                    bookId={bookId}
                    bookTitle={book.title}
                    vocabVersion={vocabVersion}
                    onNavigate={navigateAndFlash}
                    resolvePages={resolveSavedItemPages}
                    onClose={() => setSidePanel(null)}
                    onOpenInWords={handleOpenInWords}
                  />
                </div>
              )}
            </div>
      </div>

      {/* Context Menu */}
      {contextMenu && (
        <ReaderContextMenu
          x={contextMenu.x}
          y={contextMenu.y}
          text={contextMenu.text}
          onClose={() => setContextMenu(null)}
          onCopy={() => {
            navigator.clipboard.writeText(contextMenu.text);
            setContextMenu(null);
          }}
          onInspect={(classification) => {
            const chapterTitle = currentChapterIndex >= 0 && currentChapterIndex < chapters.length
              ? chapters[currentChapterIndex].title
              : undefined;
            setSelectionPopover({
              x: contextMenu.x,
              y: contextMenu.y,
              text: contextMenu.text,
              sentence: contextMenu.sentence,
              bookTitle: book?.title,
              chapter: chapterTitle,
              cfi: contextMenu.cfiRange,
              sectionIndex: contextMenu.sectionIndex,
              classification,
            });
            setContextMenu(null);
          }}
          onQuote={() => {
            setAiContext({
              text: contextMenu.text,
              cfi: contextMenu.cfiRange,
              page: resolveQuotedPage({
                format: book.format,
                cfi: contextMenu.cfiRange,
                sectionIndex: contextMenu.sectionIndex,
                sectionCount: viewerHandleRef.current?.getPageCount() ?? book.pages ?? 0,
                fallbackPage: pageInfo?.current ?? null,
              }),
            });
            openSidePanel("ai");
            setContextMenu(null);
          }}
          onTranslate={() => {
            setTranslation({
              x: contextMenu.x,
              y: contextMenu.y,
              text: contextMenu.text,
              context: contextMenu.sentence,
              contextOffset: contextMenu.sentenceOffset,
              cfi: contextMenu.cfiRange,
            });
            setContextMenu(null);
          }}
          onHighlight={(color) => {
            const cfiRange = contextMenu.cfiRange;
            if (cfiRange && bookId) {
              invoke<Highlight>("add_highlight", {
                bookId,
                cfiRange,
                color,
                textContent: contextMenu.text,
              }).then((hl) => {
                void viewerHandleRef.current?.addAnnotation({
                  value: hl.cfi_range,
                  color: hl.color,
                  textContent: hl.text_content,
                });
                setHighlightVersion((v) => v + 1);
              }).catch((err) => console.error("Failed to add highlight:", err));
            }
            setContextMenu(null);
          }}
        />
      )}

      {selectionPopover && (
        <ExplainSelectionPopover
          x={selectionPopover.x}
          y={selectionPopover.y}
          text={selectionPopover.text}
          sentence={selectionPopover.sentence}
          bookTitle={selectionPopover.bookTitle}
          chapter={selectionPopover.chapter}
          bookId={bookId!}
          cfi={selectionPopover.cfi}
          initialMode={selectionPopover.classification.mode}
          grayZone={selectionPopover.classification.grayZone}
          normalizedTerm={selectionPopover.classification.normalizedTerm}
          onSaved={() => setVocabVersion((v) => v + 1)}
          onQuote={() => {
            setAiContext({
              text: selectionPopover.text,
              cfi: selectionPopover.cfi,
              page: resolveQuotedPage({
                format: book.format,
                cfi: selectionPopover.cfi,
                sectionIndex: selectionPopover.sectionIndex,
                sectionCount: viewerHandleRef.current?.getPageCount() ?? book.pages ?? 0,
                fallbackPage: pageInfo?.current ?? null,
              }),
            });
            openSidePanel("ai");
            setSelectionPopover(null);
          }}
          onClose={() => setSelectionPopover(null)}
        />
      )}

      {translation && (
        <TranslationPopover
          x={translation.x}
          y={translation.y}
          text={translation.text}
          context={translation.context}
          contextOffset={translation.contextOffset}
          bookId={bookId!}
          cfi={translation.cfi}
          onClose={() => setTranslation(null)}
        />
      )}

      {highlightToolbar && (
        <HighlightToolbar
          x={highlightToolbar.x}
          y={highlightToolbar.y}
          currentColor={highlightToolbar.color}
          onChangeColor={(color) => {
            invoke("update_highlight_color", { id: highlightToolbar.highlightId, color })
              .then(() => {
                // Remove old annotation and add with new color
                void viewerHandleRef.current?.deleteAnnotation({ value: highlightToolbar.cfiRange });
                void viewerHandleRef.current?.addAnnotation({
                  value: highlightToolbar.cfiRange,
                  color,
                  textContent: highlightToolbar.text,
                });
                setHighlightToolbar((prev) => prev ? { ...prev, color } : null);
                setHighlightVersion((v) => v + 1);
              })
              .catch((err) => console.error("Failed to update highlight color:", err));
          }}
          onAsk={
            highlightToolbar.text
              ? () => {
                  setAiContext({
                    text: highlightToolbar.text!,
                    cfi: highlightToolbar.cfiRange,
                    page: resolveQuotedPage({
                      format: book.format,
                      cfi: highlightToolbar.cfiRange,
                      sectionIndex: highlightToolbar.sectionIndex,
                      sectionCount: viewerHandleRef.current?.getPageCount() ?? book.pages ?? 0,
                      fallbackPage: pageInfo?.current ?? null,
                    }),
                  });
                  openSidePanel("ai");
                  setHighlightToolbar(null);
                }
              : undefined
          }
          onDelete={() => {
            invoke("remove_highlight", { id: highlightToolbar.highlightId })
              .then(() => {
                void viewerHandleRef.current?.deleteAnnotation({ value: highlightToolbar.cfiRange });
                setHighlightToolbar(null);
                setHighlightVersion((v) => v + 1);
              })
              .catch((err) => console.error("Failed to remove highlight:", err));
          }}
          onClose={() => setHighlightToolbar(null)}
        />
      )}
    </div>
  );
}
