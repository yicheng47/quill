import { useState, useEffect, useRef, useCallback, useMemo } from "react";
import { useTranslation } from "react-i18next";
import {
  Plus,
  FolderClosed,
  FolderOpen,
  ChevronDown,
  LayoutGrid,
  List,
  BookOpen,
  BookUp,
} from "lucide-react";
import TopBar, { type MainNavigateOptions, type MainRoute } from "../components/TopBar";
import CommandSearchModal, { type CommandSearchScope } from "../components/CommandSearchModal";
import HomeView from "../components/HomeView";
import HighlightsView from "../components/HighlightsView";
import WordsView from "../components/WordsView";
import ChatsView from "../components/ChatsView";
import ImportOverlays from "../components/ImportOverlays";
import CollectionsPopover from "../components/CollectionsPopover";
import DeleteCollectionModal from "../components/DeleteCollectionModal";
import AddBooksModal from "../components/AddBooksModal";
import AiSetupDialog from "../components/AiSetupDialog";
import LibrarySyncRecoveryDialog from "../components/LibrarySyncRecoveryDialog";
import { BookSurvivalReviewModal } from "../components/SurvivalReview";
import BookGrid from "../components/BookGrid";
import BookList from "../components/BookList";
import SettingsView from "../components/settings/SettingsView";
import type { LibrarySyncInitialAction } from "../components/settings/LibrarySyncSettings";
import { normalizeSettingsSection, type SettingsSection } from "../components/settings/types";
import { shouldShowAiSetup, type ConnectionKind } from "../lib/aiConnections";
import { SegmentedControl } from "../components/ui/Segment";
import { useBooks, importBookDialog, type Book } from "../hooks/useBooks";
import { useCollections, type Collection } from "../hooks/useCollections";
import { invoke, listen, listenCurrentWindow, onDragDrop } from "../platform";
import {
  extractSyncErrorCode,
  getBookSyncStates,
  getEntitySurvivals,
  getLibrarySyncStatus,
  onLibrarySyncLibraryUpdated,
  onLibrarySyncStatusChanged,
  retryLibrarySyncBook,
  type BookSyncStateView,
  type EntitySurvivalView,
  type LibrarySyncStatusSnapshot,
  type SyncLibraryUpdatedPayload,
} from "../platform/sync";

interface BookCounts {
  all: number;
  reading: number;
  finished: number;
  unread: number;
}

type StatusFilter = "all" | "reading" | "finished" | "unread";
type ViewMode = "grid" | "list";

const SUPPORTED_BOOK_EXT = /\.(epub|pdf)$/i;

function basenameFromPath(filePath: string): string {
  const parts = filePath.split(/[\\/]/);
  return parts[parts.length - 1] || filePath;
}

function subscribeAsync(register: (isActive: () => boolean) => Promise<() => void>): () => void {
  let active = true;
  let unlisten: (() => void) | undefined;
  void register(() => active)
    .then((fn) => {
      if (active) unlisten = fn;
      else fn();
    })
    .catch(() => {});
  return () => {
    active = false;
    unlisten?.();
    unlisten = undefined;
  };
}

function isBookKeptSolelyByCollection(
  survival: EntitySurvivalView,
  collectionId: string,
): boolean {
  if (survival.entityKind !== "book" || survival.causes.length !== 1) {
    return false;
  }
  const onlyCause = survival.causes[0];
  return (
    onlyCause.kind === "surviving_descendant" &&
    onlyCause.descendantKind === "collection_membership" &&
    onlyCause.descendantId === `${collectionId}:${survival.entityId}`
  );
}

export default function Home() {
  const { t } = useTranslation();

  const [activeRoute, setActiveRoute] = useState<MainRoute>("home");
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchScope, setSearchScope] = useState<CommandSearchScope>("all");

  const [highlightsTarget, setHighlightsTarget] = useState<{
    bookId?: string | null;
    highlightId?: string | null;
    seq?: number;
  }>({});
  const [wordsTarget, setWordsTarget] = useState<{
    wordId?: string | null;
    seq?: number;
  }>({});
  const [chatsTarget, setChatsTarget] = useState<{
    bookId?: string | null;
    chatId?: string | null;
    seq?: number;
  }>({});

  const [statusFilter, setStatusFilter] = useState<StatusFilter>("all");
  const [collectionFilter, setCollectionFilter] = useState<string>("all");
  const [viewMode, setViewMode] = useState<ViewMode>(() =>
    localStorage.getItem("quill-library-view") === "list" ? "list" : "grid",
  );

  const [settingsOpen, setSettingsOpen] = useState(false);
  const [settingsSection, setSettingsSection] = useState<SettingsSection>("general");
  const [initialAiConnection, setInitialAiConnection] = useState<ConnectionKind | undefined>(
    undefined,
  );
  const [settingsVisitSeq, setSettingsVisitSeq] = useState(0);
  const [aiSetupState, setAiSetupState] = useState<{ open: boolean; isMigration: boolean }>({
    open: false,
    isMigration: false,
  });
  const [librarySyncStatus, setLibrarySyncStatus] = useState<LibrarySyncStatusSnapshot | null>(
    null,
  );
  const [recoveryPromptDismissed, setRecoveryPromptDismissed] = useState(false);
  const [initialLibrarySyncAction, setInitialLibrarySyncAction] =
    useState<LibrarySyncInitialAction>(null);
  const librarySyncEnabledRef = useRef(false);
  librarySyncEnabledRef.current = Boolean(librarySyncStatus?.controlsEnabled);

  const [collectionsOpen, setCollectionsOpen] = useState(false);
  const [deleteCollectionTarget, setDeleteCollectionTarget] = useState<Collection | null>(null);
  const [addBooksOpen, setAddBooksOpen] = useState(false);
  const [bookSyncStates, setBookSyncStates] = useState<Map<string, BookSyncStateView>>(
    () => new Map(),
  );
  const [coverVersions, setCoverVersions] = useState<Map<string, number>>(() => new Map());
  const [retryingBookIds, setRetryingBookIds] = useState<Set<string>>(() => new Set());
  const [survivalModalState, setSurvivalModalState] = useState<{
    book: Book;
    survival: EntitySurvivalView;
    startInDeleteConfirm: boolean;
  } | null>(null);
  const [homeRefreshVersion, setHomeRefreshVersion] = useState(0);
  const [highlightsRefreshVersion, setHighlightsRefreshVersion] = useState(0);
  const [wordsRefreshVersion, setWordsRefreshVersion] = useState(0);
  const [chatsRefreshVersion, setChatsRefreshVersion] = useState(0);

  const [bookCounts, setBookCounts] = useState<BookCounts>({
    all: 0,
    reading: 0,
    finished: 0,
    unread: 0,
  });
  const [totalBooksCount, setTotalBooksCount] = useState(0);
  const [allBooks, setAllBooks] = useState<Book[]>([]);
  const [allBooksLoading, setAllBooksLoading] = useState(true);
  const [bookCollectionsMap, setBookCollectionsMap] = useState<Map<string, Collection[]>>(
    () => new Map(),
  );

  const [isDragging, setIsDragging] = useState(false);
  const [importing, setImporting] = useState(false);
  const [importingCount, setImportingCount] = useState(1);
  const [importingFileName, setImportingFileName] = useState<string | null>(null);
  const [importSlow, setImportSlow] = useState(false);
  const [importError, setImportError] = useState<string | null>(null);

  const collectionsAnchorRef = useRef<HTMLButtonElement>(null);
  const highlightsFilterInputRef = useRef<HTMLInputElement>(null);
  const wordsFilterInputRef = useRef<HTMLInputElement>(null);
  const handleImportRef = useRef<((targetCollectionId?: string) => Promise<void>) | null>(null);
  const navSeqRef = useRef(0);
  const countsRequestIdRef = useRef(0);
  const bookRowSeqCounterRef = useRef(0);
  const allBooksRequestIdRef = useRef(0);
  const bookRowReadSeqByIdRef = useRef<Map<string, number>>(new Map());
  const bookSyncSeqCounterRef = useRef(0);
  const fullBookSyncReadSeqRef = useRef(0);
  const bookSyncReadSeqByIdRef = useRef<Map<string, number>>(new Map());
  const hasReturnedToHomeRef = useRef(false);

  const collections = useCollections();
  const {
    collections: collectionList,
    refresh: refreshCollections,
    getBooksInCollection,
  } = collections;

  const activeCollection = useMemo(() => {
    if (collectionFilter === "all") return null;
    return collectionList.find((c) => c.id === collectionFilter) ?? null;
  }, [collectionFilter, collectionList]);

  const statusArg = statusFilter === "all" ? undefined : statusFilter;
  const activeCollectionId = collectionFilter === "all" ? undefined : collectionFilter;

  const { books, loading, loadingMore, hasMore, loadMore, refreshSilently, patchBook } =
    useBooks(statusArg, undefined, activeCollectionId);

  const fetchCounts = useCallback(async (colId?: string) => {
    const requestId = ++countsRequestIdRef.current;
    try {
      const [scoped, overall] = await Promise.all([
        invoke<BookCounts>("get_book_counts", { collectionId: colId ?? null }),
        colId ? invoke<BookCounts>("get_book_counts", { collectionId: null }) : Promise.resolve(null),
      ]);
      if (requestId !== countsRequestIdRef.current) return;
      setBookCounts(scoped);
      setTotalBooksCount(overall ? overall.all : scoped.all);
    } catch {
      // ignore initial count race
    }
  }, []);

  const fetchAllBooks = useCallback(async () => {
    const requestId = ++bookRowSeqCounterRef.current;
    allBooksRequestIdRef.current = requestId;
    try {
      const res = await invoke<{ books: Book[] }>("list_books", {
        filter: null,
        search: null,
        collectionId: null,
        cursor: null,
        limit: 500,
      });
      if (requestId !== allBooksRequestIdRef.current) return;
      if (Array.isArray(res?.books)) {
        setAllBooks((prev) => {
          const prevById = new Map(prev.map((b) => [b.id, b]));
          return res.books.map((b) => {
            const latestSeq = bookRowReadSeqByIdRef.current.get(b.id) ?? 0;
            if (latestSeq > requestId && prevById.has(b.id)) {
              return prevById.get(b.id)!;
            }
            return b;
          });
        });
      }
    } catch {
      // ignore initial load race
    } finally {
      if (requestId === allBooksRequestIdRef.current) {
        setAllBooksLoading(false);
      }
    }
  }, []);

  const refreshBookCollectionsMap = useCallback(async (cols: Collection[]) => {
    if (cols.length === 0) {
      setBookCollectionsMap(new Map());
      return;
    }
    try {
      const entries = await Promise.all(
        cols.map(async (c) => {
          const ids = await getBooksInCollection(c.id);
          return [c, ids] as const;
        }),
      );
      const map = new Map<string, Collection[]>();
      for (const [col, ids] of entries) {
        for (const id of ids) {
          const existing = map.get(id);
          if (existing) {
            existing.push(col);
          } else {
            map.set(id, [col]);
          }
        }
      }
      setBookCollectionsMap(map);
    } catch {
      // keep previous map on transient error
    }
  }, [getBooksInCollection]);

  useEffect(() => {
    void fetchCounts(activeCollectionId);
  }, [fetchCounts, activeCollectionId]);

  useEffect(() => {
    void fetchAllBooks();
  }, [fetchAllBooks]);

  // Refresh books and counts when returning to the main window (e.g. after reading)
  useEffect(() => {
    const refreshAfterExternalActivity = () => {
      void Promise.all([
        fetchAllBooks(),
        fetchCountsRef.current(activeCollectionIdRef.current),
        silentRefreshRef.current(),
      ]);
    };
    const onVisibilityChange = () => {
      if (document.visibilityState === "visible") {
        refreshAfterExternalActivity();
      }
    };
    window.addEventListener("focus", refreshAfterExternalActivity);
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      window.removeEventListener("focus", refreshAfterExternalActivity);
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [fetchAllBooks]);

  // Refresh Home's book snapshot when navigating back to Home from another route
  useEffect(() => {
    if (!hasReturnedToHomeRef.current) {
      hasReturnedToHomeRef.current = true;
      return;
    }
    if (activeRoute === "home") {
      void Promise.all([
        fetchAllBooks(),
        fetchCountsRef.current(activeCollectionIdRef.current),
      ]);
    }
  }, [activeRoute, fetchAllBooks]);

  useEffect(() => {
    void refreshBookCollectionsMap(collectionList);
  }, [refreshBookCollectionsMap, collectionList]);

  const refreshAllSilently = useCallback(async () => {
    await Promise.all([
      refreshSilently(),
      refreshCollections(),
      fetchCounts(activeCollectionId),
      fetchAllBooks(),
    ]);
  }, [refreshSilently, refreshCollections, fetchCounts, activeCollectionId, fetchAllBooks]);

  const refreshAllSilentlyRef = useRef(refreshAllSilently);
  refreshAllSilentlyRef.current = refreshAllSilently;

  const silentRefreshRef = useRef(refreshSilently);
  silentRefreshRef.current = refreshSilently;

  const patchBookRef = useRef(patchBook);
  patchBookRef.current = patchBook;

  const booksByIdRef = useRef<Map<string, Book>>(new Map());

  const activeCollectionIdRef = useRef(activeCollectionId);
  activeCollectionIdRef.current = activeCollectionId;

  const fetchCountsRef = useRef(fetchCounts);
  fetchCountsRef.current = fetchCounts;

  const collectionsRefreshRef = useRef(refreshCollections);
  collectionsRefreshRef.current = refreshCollections;

  const closeSettings = useCallback(() => {
    setSettingsOpen(false);
    setInitialAiConnection(undefined);
    setInitialLibrarySyncAction(null);
  }, []);

  const openSettings = useCallback(
    (section?: SettingsSection) => {
      setCollectionsOpen(false);
      setInitialAiConnection(undefined);
      if (section === undefined) {
        setSettingsOpen((prev) => {
          if (prev) return false;
          setSettingsSection("general");
          setSettingsVisitSeq((n) => n + 1);
          return true;
        });
        return;
      }
      setSettingsSection(
        normalizeSettingsSection(section, {
          librarySyncEnabled: librarySyncEnabledRef.current,
        }),
      );
      setSettingsOpen(true);
      setSettingsVisitSeq((n) => n + 1);
    },
    [],
  );

  const handleRecoveryPrimaryAction = useCallback(
    (action: "check_recovery" | "resume_recovery") => {
      setRecoveryPromptDismissed(true);
      setCollectionsOpen(false);
      setInitialAiConnection(undefined);
      setInitialLibrarySyncAction(action);
      setSettingsSection("librarySync");
      setSettingsOpen(true);
      setSettingsVisitSeq((n) => n + 1);
    },
    [],
  );

  const handleSetupUseApi = useCallback(() => {
    setAiSetupState({ open: false, isMigration: false });
    setInitialAiConnection("api");
    setSettingsSection("ai");
    setSettingsOpen(true);
    setSettingsVisitSeq((n) => n + 1);
  }, []);

  // Evaluate local-only Library Sync status once on Home mount (ZERO iCloud calls)
  // and keep it updated when the backend emits sync status notifications.
  const refreshBookSyncStatesRef = useRef<(targetIds?: string[]) => Promise<void>>(
    async () => {},
  );

  useEffect(() => {
    let active = true;
    const loadSyncStatus = () => {
      void getLibrarySyncStatus()
        .then((next) => {
          if (active && next && typeof next.controlsEnabled === "boolean") {
            setLibrarySyncStatus(next);
          }
        })
        .catch(() => {});
    };
    loadSyncStatus();
    const disposeStatus = subscribeAsync((isActive) =>
      onLibrarySyncStatusChanged(() => {
        if (!isActive()) return;
        loadSyncStatus();
        void refreshBookSyncStatesRef.current();
      }),
    );
    return () => {
      active = false;
      disposeStatus();
    };
  }, []);

  // Evaluate first-launch AI setup dialog once on Home mount.
  useEffect(() => {
    let cancelled = false;
    invoke<Record<string, string>>("get_all_settings")
      .then((loaded) => {
        if (cancelled || !loaded || typeof loaded !== "object" || Array.isArray(loaded)) return;
        const decision = shouldShowAiSetup(loaded);
        if (decision.show) {
          setAiSetupState({ open: true, isMigration: decision.isMigration });
        } else if (loaded.ai_auth_mode === "codex") {
          // Start the Codex app server now so the first AI call does not wait for it.
          void invoke("codex_status").catch(() => {});
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, []);

  const handleNavigate = useCallback(
    (route: MainRoute, options?: MainNavigateOptions) => {
      setCollectionsOpen(false);
      setSettingsOpen(false);
      setActiveRoute(route);
      if (route === "library") {
        if (options?.collectionId !== undefined) {
          setCollectionFilter(options.collectionId);
        }
        if (options?.statusFilter !== undefined) {
          setStatusFilter(options.statusFilter);
        }
      } else if (route === "highlights") {
        if (options !== undefined) {
          setHighlightsTarget({
            bookId: options.bookId ?? null,
            highlightId: options.highlightId ?? null,
            seq: ++navSeqRef.current,
          });
        }
      } else if (route === "words") {
        if (options !== undefined) {
          setWordsTarget({
            wordId: options.wordId ?? null,
            seq: ++navSeqRef.current,
          });
        }
      } else if (route === "chats") {
        if (options !== undefined) {
          setChatsTarget({
            bookId: options.bookId ?? null,
            chatId: options.chatId ?? null,
            seq: ++navSeqRef.current,
          });
        }
      }
    },
    [],
  );

  // Settings view listeners
  useEffect(() => {
    const domHandler = (e: Event) => {
      const section = (e as CustomEvent<{ section?: string }>).detail?.section;
      openSettings(
        normalizeSettingsSection(section, {
          librarySyncEnabled: librarySyncEnabledRef.current,
        }),
      );
    };
    window.addEventListener("open-settings", domHandler);

    const disposeIpc = subscribeAsync((isActive) =>
      listenCurrentWindow<string>("open-settings", (e) => {
        if (!isActive()) return;
        openSettings(
          normalizeSettingsSection(e.payload, {
            librarySyncEnabled: librarySyncEnabledRef.current,
          }),
        );
      }),
    );

    return () => {
      window.removeEventListener("open-settings", domHandler);
      disposeIpc();
    };
  }, [openSettings]);

  const appliedUrlRouteRef = useRef(false);
  useEffect(() => {
    if (!appliedUrlRouteRef.current) {
      appliedUrlRouteRef.current = true;
      const params = new URLSearchParams(window.location.search);
      const routeParam = params.get("route");
      const wordIdParam = params.get("wordId");
      if (routeParam === "words") {
        handleNavigate("words", wordIdParam ? { wordId: wordIdParam } : {});
        window.history.replaceState(null, "", `${window.location.pathname}${window.location.hash}`);
      }
    }

    const disposeIpc = subscribeAsync((isActive) =>
      listenCurrentWindow<{ route?: MainRoute; wordId?: string | null }>(
        "navigate-main-route",
        (e) => {
          if (!isActive()) return;
          const route = e.payload?.route ?? "words";
          const wordId = e.payload?.wordId ?? null;
          handleNavigate(route, wordId ? { wordId } : {});
        },
      ),
    );

    return () => {
      disposeIpc();
    };
  }, [handleNavigate]);

  const aiSetupVisible = aiSetupState.open && !settingsOpen;
  const recoveryDialogVisible = Boolean(
    librarySyncStatus?.controlsEnabled &&
      librarySyncStatus.recovery.needsAttention &&
      !recoveryPromptDismissed &&
      !aiSetupVisible &&
      !settingsOpen,
  );
  const modalBlockingShortcutsRef = useRef(aiSetupVisible || recoveryDialogVisible);
  modalBlockingShortcutsRef.current = aiSetupVisible || recoveryDialogVisible;

  // Global keyboard shortcuts: Cmd+, Settings, Cmd+K Command Search, Cmd+O Import, Cmd+F View Filter / Books Search
  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      if (modalBlockingShortcutsRef.current) return;
      if (!(e.metaKey || e.ctrlKey) || e.altKey) return;
      if (e.key === ",") {
        e.preventDefault();
        openSettings();
        return;
      }
      const lower = e.key.toLowerCase();
      if (lower === "k" && !e.shiftKey) {
        if (
          settingsOpen ||
          addBooksOpen ||
          Boolean(deleteCollectionTarget) ||
          Boolean(survivalModalState)
        )
          return;
        e.preventDefault();
        setCollectionsOpen(false);
        setSearchScope("all");
        setSearchOpen((prev) => !prev);
        return;
      }
      if (lower === "o" && !e.shiftKey) {
        if (
          searchOpen ||
          settingsOpen ||
          addBooksOpen ||
          Boolean(deleteCollectionTarget) ||
          Boolean(survivalModalState)
        )
          return;
        e.preventDefault();
        void handleImportRef.current?.(activeRoute === "library" ? activeCollectionId : undefined);
        return;
      }
      if (lower === "f" && !e.shiftKey) {
        if (
          searchOpen ||
          addBooksOpen ||
          settingsOpen ||
          Boolean(deleteCollectionTarget) ||
          Boolean(survivalModalState)
        )
          return;
        if (activeRoute === "library") {
          e.preventDefault();
          setCollectionsOpen(false);
          setSearchScope("books");
          setSearchOpen(true);
          return;
        }
        const targetRef =
          activeRoute === "highlights"
            ? highlightsFilterInputRef
            : activeRoute === "words"
              ? wordsFilterInputRef
              : null;
        if (targetRef?.current) {
          e.preventDefault();
          targetRef.current.focus();
          targetRef.current.select();
        }
      }
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [
    activeRoute,
    activeCollectionId,
    searchOpen,
    addBooksOpen,
    settingsOpen,
    deleteCollectionTarget,
    survivalModalState,
    openSettings,
  ]);

  // Refresh after MCP changes or reader status changes
  useEffect(() => {
    let mcpDebounce: ReturnType<typeof setTimeout> | undefined;

    const disposeBookStatus = subscribeAsync((isActive) =>
      listenCurrentWindow<string>("book-status-changed", () => {
        if (!isActive()) return;
        void refreshAllSilentlyRef.current();
      }),
    );

    const disposeMcpBooks = subscribeAsync((isActive) =>
      listen("mcp:books-changed", () => {
        if (!isActive()) return;
        if (mcpDebounce) clearTimeout(mcpDebounce);
        mcpDebounce = setTimeout(() => {
          if (isActive()) void refreshAllSilentlyRef.current();
        }, 500);
      }),
    );

    const disposeMcpCols = subscribeAsync((isActive) =>
      listen("mcp:collections-changed", () => {
        if (!isActive()) return;
        void collectionsRefreshRef.current();
        void fetchCountsRef.current(activeCollectionIdRef.current);
      }),
    );

    const disposeSyncLibrary = subscribeAsync((isActive) =>
      onLibrarySyncLibraryUpdated((payload: SyncLibraryUpdatedPayload) => {
        if (!isActive()) return;
        const hasPayload = payload && typeof payload === "object";
        const coverIds = hasPayload ? (payload.coverBookIds ?? []) : [];
        if (coverIds.length > 0) {
          setCoverVersions((prev) => {
            const next = new Map(prev);
            for (const id of coverIds) {
              next.set(id, (next.get(id) ?? 0) + 1);
            }
            return next;
          });
        }

        const hasHighlightIds = Boolean(hasPayload && payload.highlightIds?.length);
        const hasVocabIds = Boolean(hasPayload && payload.vocabIds?.length);
        const hasChatIds = Boolean(hasPayload && payload.chatIds?.length);
        const hasCollectionIds = Boolean(hasPayload && payload.collectionIds?.length);
        const affectedBookIds = hasPayload
          ? Array.from(
              new Set([
                ...(payload.bookIds ?? []),
                ...(payload.bookFileIds ?? []),
                ...coverIds,
              ]),
            )
          : [];

        if (!hasPayload || hasHighlightIds) setHighlightsRefreshVersion((n) => n + 1);
        if (!hasPayload || hasVocabIds) setWordsRefreshVersion((n) => n + 1);
        if (!hasPayload || hasChatIds) setChatsRefreshVersion((n) => n + 1);
        if (!hasPayload || hasHighlightIds || hasVocabIds || hasChatIds) {
          setHomeRefreshVersion((n) => n + 1);
        }

        if (!hasPayload || hasCollectionIds) {
          void refreshAllSilentlyRef.current();
          void refreshBookSyncStatesRef.current();
          return;
        }

        if (affectedBookIds.length === 0) {
          return;
        }

        const knownMap = booksByIdRef.current;
        const allKnown = affectedBookIds.every((id) => knownMap.has(id));
        if (!allKnown) {
          void refreshAllSilentlyRef.current();
          void refreshBookSyncStatesRef.current();
          return;
        }

        // Targeted single/subset book refresh: fetch ONLY affected books and
        // their sync states so a local page turn never reloads the whole library.
        // Monotonic per-ID sequence numbers discard out-of-order replies.
        const rowReqSeq = ++bookRowSeqCounterRef.current;
        for (const id of affectedBookIds) {
          bookRowReadSeqByIdRef.current.set(id, rowReqSeq);
        }
        void Promise.all(
          affectedBookIds.map(async (id) => {
            const fresh = await invoke<Book>("get_book", { id }).catch(() => null);
            return [id, fresh] as const;
          }),
        ).then((entries) => {
          if (!isActive()) return;
          let needsFullRefresh = false;
          const updates = new Map<string, Book>();
          const nonStaleIds: string[] = [];
          for (const [id, fresh] of entries) {
            const latestRowSeq = Math.max(
              allBooksRequestIdRef.current,
              bookRowReadSeqByIdRef.current.get(id) ?? 0,
            );
            if (latestRowSeq > rowReqSeq) {
              continue;
            }
            nonStaleIds.push(id);
            const prev = booksByIdRef.current.get(id);
            if (!fresh || (prev && prev.status !== fresh.status)) {
              needsFullRefresh = true;
              break;
            }
            updates.set(id, fresh);
          }
          if (nonStaleIds.length === 0) return;
          if (needsFullRefresh) {
            void refreshAllSilentlyRef.current();
            void refreshBookSyncStatesRef.current();
            return;
          }
          for (const [id, fresh] of updates) {
            patchBookRef.current(id, fresh);
          }
          setAllBooks((prev) =>
            prev.map((b) => updates.get(b.id) ?? b),
          );
          void refreshBookSyncStatesRef.current(nonStaleIds);
        });
      }),
    );

    return () => {
      disposeBookStatus();
      disposeMcpBooks();
      disposeMcpCols();
      disposeSyncLibrary();
      if (mcpDebounce) clearTimeout(mcpDebounce);
    };
  }, []);

  // Import slow & error timers
  useEffect(() => {
    if (!importing) {
      setImportSlow(false);
      return;
    }
    const timer = window.setTimeout(() => setImportSlow(true), 5000);
    return () => window.clearTimeout(timer);
  }, [importing]);

  useEffect(() => {
    if (!importError) return;
    const timer = window.setTimeout(() => setImportError(null), 10000);
    return () => window.clearTimeout(timer);
  }, [importError]);

  const importFiles = useCallback(async (paths: string[], targetCollectionId?: string) => {
    const valid = paths.filter((p) => SUPPORTED_BOOK_EXT.test(p));
    if (valid.length === 0) return;

    setImportError(null);
    setImportingCount(valid.length);
    setImportingFileName(basenameFromPath(valid[0]));
    setImporting(true);
    let anyImported = false;
    const errors: string[] = [];
    try {
      for (const filePath of valid) {
        const name = basenameFromPath(filePath);
        setImportingFileName(name);
        try {
          const book = await importBookDialog.importFile(filePath);
          anyImported = true;
          if (targetCollectionId) {
            await invoke("add_book_to_collection", {
              collectionId: targetCollectionId,
              bookId: book.id,
            });
          }
        } catch (err) {
          const msg = err instanceof Error ? err.message : String(err);
          errors.push(valid.length > 1 ? `${name}: ${msg}` : msg);
          console.error(`Failed to import ${name}:`, err);
        }
      }
      if (errors.length > 0) {
        setImportError(errors.join(" · "));
      }
    } finally {
      setImporting(false);
      setImportingFileName(null);
      if (anyImported) {
        await refreshAllSilentlyRef.current();
      }
    }
  }, []);

  const handleImport = useCallback(async (targetCollectionId?: string) => {
    setImportError(null);
    try {
      const filePath = await importBookDialog.pickFile();
      if (!filePath) return;
      await importFiles([filePath], targetCollectionId);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setImportError(msg);
      console.error("Failed to pick book to import:", err);
    }
  }, [importFiles]);

  handleImportRef.current = handleImport;

  const effectiveAllBooks = useMemo(
    () => (allBooks.length > 0 ? allBooks : books),
    [allBooks, books],
  );

  const booksById = useMemo(() => {
    const map = new Map<string, Book>();
    for (const b of allBooks) map.set(b.id, b);
    for (const b of books) map.set(b.id, b);
    return map;
  }, [allBooks, books]);
  booksByIdRef.current = booksById;

  const visibleBookIdsKey = useMemo(
    () => Array.from(booksById.keys()).sort().join(","),
    [booksById],
  );
  const visibleBookIds = useMemo(
    () => (visibleBookIdsKey ? visibleBookIdsKey.split(",") : []),
    [visibleBookIdsKey],
  );
  const visibleBookIdsRef = useRef<string[]>(visibleBookIds);
  visibleBookIdsRef.current = visibleBookIds;

  const refreshBookSyncStates = useCallback(async (targetIds?: string[]) => {
    const ids = targetIds ?? visibleBookIdsRef.current;
    const seq = ++bookSyncSeqCounterRef.current;
    if (!targetIds) {
      fullBookSyncReadSeqRef.current = seq;
    }
    if (ids.length === 0) {
      if (!targetIds) {
        setBookSyncStates((prev) => {
          const next = new Map<string, BookSyncStateView>();
          for (const [id, st] of prev) {
            if ((bookSyncReadSeqByIdRef.current.get(id) ?? 0) > seq) {
              next.set(id, st);
            }
          }
          return next;
        });
      }
      return;
    }
    for (const id of ids) {
      bookSyncReadSeqByIdRef.current.set(id, seq);
    }
    try {
      const rows = await getBookSyncStates(ids);
      if (!Array.isArray(rows)) return;
      const rowById = new Map<string, BookSyncStateView>();
      for (const row of rows) {
        if (row && typeof row.bookId === "string") {
          rowById.set(row.bookId, row);
        }
      }
      const idSet = new Set(ids);
      setBookSyncStates((prev) => {
        const next = new Map(prev);
        if (!targetIds && seq === fullBookSyncReadSeqRef.current) {
          for (const existingId of Array.from(next.keys())) {
            if (
              !idSet.has(existingId) &&
              (bookSyncReadSeqByIdRef.current.get(existingId) ?? 0) <= seq
            ) {
              next.delete(existingId);
            }
          }
        }
        for (const id of ids) {
          const latestSyncSeq = Math.max(
            fullBookSyncReadSeqRef.current,
            bookSyncReadSeqByIdRef.current.get(id) ?? 0,
          );
          if (latestSyncSeq > seq) {
            continue;
          }
          const fresh = rowById.get(id);
          if (fresh) {
            next.set(id, fresh);
          } else {
            next.delete(id);
          }
        }
        return next;
      });
    } catch {
      // Keep previous sync states on transient errors or unstubbed test harnesses
    }
  }, []);

  refreshBookSyncStatesRef.current = refreshBookSyncStates;

  useEffect(() => {
    void refreshBookSyncStates();
  }, [visibleBookIdsKey, librarySyncStatus?.state, refreshBookSyncStates]);

  const handleRetryBook = useCallback(
    async (bookId: string) => {
      setRetryingBookIds((prev) => {
        if (prev.has(bookId)) return prev;
        const next = new Set(prev);
        next.add(bookId);
        return next;
      });
      try {
        const snapshot = await retryLibrarySyncBook(bookId);
        if (snapshot && typeof snapshot.controlsEnabled === "boolean") {
          setLibrarySyncStatus(snapshot);
        }
        await refreshBookSyncStates([bookId]);
      } catch (err) {
        console.error("Failed to retry book download:", err);
      } finally {
        setRetryingBookIds((prev) => {
          if (!prev.has(bookId)) return prev;
          const next = new Set(prev);
          next.delete(bookId);
          return next;
        });
      }
    },
    [refreshBookSyncStates],
  );

  const handleReviewBookSurvival = useCallback(
    (book: Book, survival: EntitySurvivalView, startInDeleteConfirm = false) => {
      setSurvivalModalState({ book, survival, startInDeleteConfirm });
    },
    [],
  );

  // Drag-and-drop file import
  useEffect(() => {
    return subscribeAsync((isActive) =>
      onDragDrop((event) => {
        if (!isActive()) return;
        if (event.type === "enter" || event.type === "over") {
          setIsDragging(true);
        } else if (event.type === "drop") {
          setIsDragging(false);
          void importFiles(event.paths, activeCollectionIdRef.current);
        } else {
          setIsDragging(false);
        }
      }),
    );
  }, [importFiles]);

  // OS file-open associations (.epub / .pdf double-click)
  useEffect(() => {
    return subscribeAsync((isActive) =>
      listen<string[]>("file-open", (event) => {
        if (!isActive()) return;
        void importFiles(event.payload, undefined);
      }),
    );
  }, [importFiles]);

  const handleViewModeChange = (mode: ViewMode) => {
    setViewMode(mode);
    localStorage.setItem("quill-library-view", mode);
  };

  const openSurvivingBookForCollection = useCallback(
    async (collectionId: string): Promise<boolean> => {
      try {
        const memberBookIds = await getBooksInCollection(collectionId);
        if (!Array.isArray(memberBookIds) || memberBookIds.length === 0) return false;
        const survivals = await getEntitySurvivals("book", memberBookIds);
        const blockingSurv = Array.isArray(survivals)
          ? survivals.find((s) => isBookKeptSolelyByCollection(s, collectionId))
          : undefined;
        if (!blockingSurv) return false;
        const targetBook =
          booksByIdRef.current.get(blockingSurv.entityId) ??
          (await invoke<Book>("get_book", { id: blockingSurv.entityId }).catch(() => null));
        if (!targetBook) return false;
        handleReviewBookSurvival(targetBook, blockingSurv, false);
        return true;
      } catch {
        return false;
      }
    },
    [getBooksInCollection, handleReviewBookSurvival],
  );

  const handleDeleteCollection = async (id: string) => {
    try {
      await collections.remove(id);
    } catch (err) {
      const code = extractSyncErrorCode(err);
      if (code === "survival_review_required") {
        await refreshCollections();
        setCollectionsOpen(true);
        return;
      }
      if (code === "book_survival_review_required") {
        const opened = await openSurvivingBookForCollection(id);
        void refreshBookSyncStates();
        if (opened) return;
      }
      throw err;
    }
    if (collectionFilter === id) {
      setCollectionFilter("all");
      await Promise.all([refreshCollections(), fetchCounts(undefined)]);
    } else {
      await refreshAllSilently();
    }
  };

  const handleAddBooksConfirm = async (collectionId: string, bookIds: string[]) => {
    await collections.addBooks(collectionId, bookIds);
    await refreshAllSilently();
  };

  const statusOptions: Array<{ value: StatusFilter; label: string; count: number }> = [
    { value: "all", label: t("library.filter.all"), count: bookCounts.all },
    { value: "reading", label: t("library.filter.reading"), count: bookCounts.reading },
    { value: "finished", label: t("library.filter.finished"), count: bookCounts.finished },
    { value: "unread", label: t("library.filter.unread"), count: bookCounts.unread },
  ];

  const isCollectionEmpty =
    !loading &&
    books.length === 0 &&
    Boolean(activeCollection) &&
    statusFilter === "all";

  const isLibraryEmpty =
    !loading &&
    books.length === 0 &&
    !activeCollection &&
    statusFilter === "all" &&
    totalBooksCount === 0;

  const isFilteredEmpty = !loading && books.length === 0 && !isCollectionEmpty && !isLibraryEmpty;

  return (
    <div
      className="h-screen dawn-atmosphere flex flex-col overflow-hidden text-text-primary"
      inert={aiSetupVisible || recoveryDialogVisible || undefined}
    >
      <TopBar
        activeRoute={activeRoute}
        onRouteChange={(route) => handleNavigate(route)}
        searchOpen={searchOpen}
        onOpenSearch={() => {
          setCollectionsOpen(false);
          setSearchScope("all");
          setSearchOpen(true);
        }}
        importing={importing}
        onImport={() => {
          void handleImport(activeRoute === "library" ? activeCollectionId : undefined);
        }}
        settingsOpen={settingsOpen}
        onOpenSettings={openSettings}
      />

      {settingsOpen ? (
        <SettingsView
          section={settingsSection}
          visitSeq={settingsVisitSeq}
          initialAiConnection={initialAiConnection}
          librarySyncStatus={librarySyncStatus}
          initialLibrarySyncAction={initialLibrarySyncAction}
          onInitialLibrarySyncActionConsumed={() => setInitialLibrarySyncAction(null)}
          onLibrarySyncStatusChange={setLibrarySyncStatus}
          onLibraryUpdated={() => void refreshAllSilently()}
          onSelectSection={(next) => {
            setInitialAiConnection(undefined);
            setSettingsSection(
              normalizeSettingsSection(next, {
                librarySyncEnabled: librarySyncEnabledRef.current,
              }),
            );
          }}
          onClose={closeSettings}
          suppressEscape={
            searchOpen ||
            addBooksOpen ||
            Boolean(deleteCollectionTarget) ||
            Boolean(survivalModalState) ||
            aiSetupVisible ||
            recoveryDialogVisible
          }
        />
      ) : (
        <>
          {activeRoute === "home" && (
            <HomeView
              books={effectiveAllBooks}
              totalBooksCount={totalBooksCount}
              booksLoading={allBooksLoading && loading}
              collections={collectionList}
              bookSyncStates={bookSyncStates}
              coverVersions={coverVersions}
              syncControlsEnabled={Boolean(librarySyncStatus?.controlsEnabled)}
              retryingBookIds={retryingBookIds}
              syncRefreshVersion={homeRefreshVersion}
              onRetryBook={(id) => void handleRetryBook(id)}
              onReviewSurvival={handleReviewBookSurvival}
              onNavigate={handleNavigate}
              onImport={() => {
                void handleImport();
              }}
            />
          )}

          {activeRoute === "library" && (
            <main className="flex-1 min-h-0 overflow-y-auto overflow-x-hidden px-6 sm:px-10 pt-1 pb-10">
          {/* Library Header */}
          <div className="flex flex-wrap items-center justify-between gap-4 pb-6">
            <div className="flex items-baseline gap-3 min-w-0">
              <h1 className="text-[28px] font-semibold tracking-[-0.5px] leading-[1.15] text-text-primary truncate max-w-[360px]">
                {activeCollection ? activeCollection.name : t("library.title")}
              </h1>
              <span className="font-mono text-[12.5px] text-text-tertiary shrink-0">
                {activeCollection
                  ? t("library.collectionCount", { count: bookCounts.all })
                  : t("library.bookCount", { count: totalBooksCount })}
              </span>
            </div>

            <div className="flex flex-wrap items-center justify-end gap-2.5 min-w-0 max-w-full">
              {activeCollection && (
                <button
                  type="button"
                  onClick={() => setAddBooksOpen(true)}
                  className="h-10 px-4 rounded-control bg-accent-tint hover:bg-accent-tint-hover text-accent-on-tint text-[13px] font-semibold inline-flex items-center gap-1.5 cursor-pointer transition-colors"
                >
                  <Plus size={14} strokeWidth={2.2} />
                  <span>{t("collections.addBooksButton")}</span>
                </button>
              )}

              <SegmentedControl
                value={statusFilter}
                onChange={setStatusFilter}
                options={statusOptions}
              />

              <div className="relative">
                <button
                  ref={collectionsAnchorRef}
                  type="button"
                  onClick={() => setCollectionsOpen((prev) => !prev)}
                  aria-expanded={collectionsOpen}
                  aria-haspopup="dialog"
                  className={`h-10 px-3.5 rounded-full inline-flex items-center gap-2 text-[13px] cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-focus-ring ${
                    activeCollection
                      ? "bg-accent-tint border border-accent/35 text-accent-on-tint font-semibold"
                      : "dawn-glass text-text-primary font-medium hover:bg-surface-solid"
                  }`}
                >
                  {activeCollection ? (
                    <FolderOpen size={14} className="shrink-0" />
                  ) : (
                    <FolderClosed size={14} className="text-text-secondary shrink-0" />
                  )}
                  <span className="max-w-[160px] truncate">
                    {activeCollection ? activeCollection.name : t("collections.allCollections")}
                  </span>
                  <ChevronDown
                    size={13}
                    className={`shrink-0 transition-transform ${collectionsOpen ? "rotate-180" : ""} ${
                      activeCollection ? "text-accent-on-tint" : "text-text-tertiary"
                    }`}
                  />
                </button>

                <CollectionsPopover
                  open={collectionsOpen}
                  onClose={() => setCollectionsOpen(false)}
                  anchorRef={collectionsAnchorRef}
                  activeFilter={collectionFilter}
                  onSelectFilter={setCollectionFilter}
                  totalBooksCount={totalBooksCount}
                  collections={collections.collections}
                  onCreate={collections.create}
                  onRename={collections.rename}
                  onRequestDelete={(col) => setDeleteCollectionTarget(col)}
                  onReorder={collections.reorder}
                  onCollectionsChanged={() => void refreshAllSilently()}
                  onBookSurvivalRequired={(colId) => openSurvivingBookForCollection(colId)}
                />
              </div>

              <div
                role="group"
                aria-label={t("library.viewMode")}
                className="dawn-glass h-10 p-1 rounded-full inline-flex items-center gap-0.5"
              >
                <button
                  type="button"
                  onClick={() => handleViewModeChange("grid")}
                  aria-label={t("library.gridView")}
                  aria-pressed={viewMode === "grid"}
                  className={`size-8 rounded-control flex items-center justify-center cursor-pointer transition-colors ${
                    viewMode === "grid"
                      ? "bg-accent-tint text-accent-on-tint"
                      : "text-text-tertiary hover:text-text-primary"
                  }`}
                >
                  <LayoutGrid size={15} />
                </button>
                <button
                  type="button"
                  onClick={() => handleViewModeChange("list")}
                  aria-label={t("library.listView")}
                  aria-pressed={viewMode === "list"}
                  className={`size-8 rounded-control flex items-center justify-center cursor-pointer transition-colors ${
                    viewMode === "list"
                      ? "bg-accent-tint text-accent-on-tint"
                      : "text-text-tertiary hover:text-text-primary"
                  }`}
                >
                  <List size={15} />
                </button>
              </div>
            </div>
          </div>

          {/* Content / Empty States */}
          {loading ? (
            <div className="flex items-center justify-center py-24 text-text-tertiary text-[14px]">
              {t("library.loading")}
            </div>
          ) : isCollectionEmpty && activeCollection ? (
            <div className="flex items-center justify-center py-20">
              <div className="dawn-glass rounded-surface p-8 max-w-[440px] w-full flex flex-col items-center text-center gap-3.5">
                <div className="size-14 rounded-[18px] bg-accent-tint flex items-center justify-center text-accent-on-tint">
                  <FolderOpen size={24} />
                </div>
                <h2 className="text-[18px] font-semibold text-text-primary tracking-[-0.2px]">
                  {t("collections.emptyStateTitle", { name: activeCollection.name })}
                </h2>
                <p className="text-[13px] text-text-secondary leading-[1.5]">
                  {t("collections.emptyStateSub")}
                </p>
                <div className="pt-2 flex flex-wrap items-center justify-center gap-2.5">
                  <button
                    type="button"
                    onClick={() => setAddBooksOpen(true)}
                    className="px-4 py-2 rounded-control bg-accent hover:bg-accent-hover text-text-on-accent text-[13px] font-semibold cursor-pointer transition-colors"
                  >
                    {t("collections.addFromLibrary")}
                  </button>
                  <button
                    type="button"
                    onClick={() => void handleImport(activeCollection.id)}
                    className="px-4 py-2 rounded-control bg-surface-chip border border-border-default hover:bg-surface-solid text-[13px] font-medium text-text-primary cursor-pointer transition-colors inline-flex items-center gap-1.5"
                  >
                    <BookUp size={14} className="text-text-secondary" />
                    <span>{t("collections.importFile")}</span>
                  </button>
                </div>
              </div>
            </div>
          ) : isLibraryEmpty ? (
            <div className="flex items-center justify-center py-20">
              <div className="dawn-glass rounded-surface p-8 max-w-[440px] w-full flex flex-col items-center text-center gap-3.5">
                <div className="size-14 rounded-[18px] bg-accent-tint flex items-center justify-center text-accent-on-tint">
                  <BookOpen size={24} />
                </div>
                <h2 className="text-[18px] font-semibold text-text-primary tracking-[-0.2px]">
                  {t("library.emptyTitle")}
                </h2>
                <p className="text-[13px] text-text-secondary leading-[1.5]">
                  {t("library.emptySub")}
                </p>
                <div className="pt-2">
                  <button
                    type="button"
                    onClick={() => void handleImport()}
                    className="px-4 py-2 rounded-control bg-accent hover:bg-accent-hover text-text-on-accent text-[13px] font-semibold cursor-pointer transition-colors inline-flex items-center gap-1.5"
                  >
                    <Plus size={15} />
                    <span>{t("library.importBook")}</span>
                  </button>
                </div>
              </div>
            </div>
          ) : isFilteredEmpty ? (
            <div className="flex items-center justify-center py-20">
              <div className="dawn-glass rounded-surface p-8 max-w-[420px] w-full flex flex-col items-center text-center gap-3">
                <h2 className="text-[16px] font-semibold text-text-primary">
                  {t("library.noFilteredBooks", {
                    filter: t(`library.filter.${statusFilter}`),
                  })}
                </h2>
                <button
                  type="button"
                  onClick={() => setStatusFilter("all")}
                  className="px-4 py-1.5 rounded-control bg-surface-chip border border-border-default hover:bg-surface-solid text-[12.5px] font-medium text-text-primary cursor-pointer transition-colors"
                >
                  {t("library.showAllBooks")}
                </button>
              </div>
            </div>
          ) : viewMode === "grid" ? (
            <BookGrid
              books={books}
              bookSyncStates={bookSyncStates}
              coverVersions={coverVersions}
              syncControlsEnabled={Boolean(librarySyncStatus?.controlsEnabled)}
              retryingBookIds={retryingBookIds}
              hasMore={hasMore}
              loadMore={loadMore}
              loadingMore={loadingMore}
              activeCollectionId={activeCollectionId}
              onRetryBook={(id) => void handleRetryBook(id)}
              onReviewSurvival={handleReviewBookSurvival}
              onBooksChanged={() => {
                void refreshAllSilently();
                void refreshBookSyncStates();
              }}
            />
          ) : (
            <BookList
              books={books}
              bookCollectionsMap={bookCollectionsMap}
              bookSyncStates={bookSyncStates}
              coverVersions={coverVersions}
              syncControlsEnabled={Boolean(librarySyncStatus?.controlsEnabled)}
              retryingBookIds={retryingBookIds}
              hasMore={hasMore}
              loadMore={loadMore}
              loadingMore={loadingMore}
              activeCollectionId={activeCollectionId}
              onRetryBook={(id) => void handleRetryBook(id)}
              onReviewSurvival={handleReviewBookSurvival}
              onBooksChanged={() => {
                void refreshAllSilently();
                void refreshBookSyncStates();
              }}
            />
          )}
        </main>
      )}

      {activeRoute === "highlights" && (
        <HighlightsView
          booksById={booksById}
          initialBookId={highlightsTarget.bookId}
          initialHighlightId={highlightsTarget.highlightId}
          navigationSeq={highlightsTarget.seq}
          syncRefreshVersion={highlightsRefreshVersion}
          searchInputRef={highlightsFilterInputRef}
          onNavigateToLibrary={() => handleNavigate("library")}
        />
      )}

      {activeRoute === "words" && (
        <WordsView
          booksById={booksById}
          initialWordId={wordsTarget.wordId}
          navigationSeq={wordsTarget.seq}
          syncRefreshVersion={wordsRefreshVersion}
          searchInputRef={wordsFilterInputRef}
          onNavigateToLibrary={() => handleNavigate("library")}
        />
      )}

      {activeRoute === "chats" && (
        <ChatsView
          booksById={booksById}
          initialBookId={chatsTarget.bookId}
          initialChatId={chatsTarget.chatId}
          navigationSeq={chatsTarget.seq}
          syncRefreshVersion={chatsRefreshVersion}
          onOpenSettings={openSettings}
          onNavigateToLibrary={() => handleNavigate("library")}
        />
      )}
        </>
      )}

      <CommandSearchModal
        open={searchOpen}
        onClose={() => setSearchOpen(false)}
        onNavigate={handleNavigate}
        initialScope={searchScope}
      />

      <ImportOverlays
        isDragging={isDragging}
        importing={importing}
        importingCount={importingCount}
        importingFileName={importingFileName}
        importSlow={importSlow}
        importError={importError}
        onDismissError={() => setImportError(null)}
      />

      <DeleteCollectionModal
        collection={deleteCollectionTarget}
        onClose={() => setDeleteCollectionTarget(null)}
        onConfirm={handleDeleteCollection}
      />

      <AddBooksModal
        open={addBooksOpen}
        collection={activeCollection}
        onClose={() => setAddBooksOpen(false)}
        onConfirm={handleAddBooksConfirm}
      />

      <AiSetupDialog
        open={aiSetupVisible}
        isMigration={aiSetupState.isMigration}
        onClose={() => setAiSetupState({ open: false, isMigration: false })}
        onUseApi={handleSetupUseApi}
      />

      {librarySyncStatus && (
        <LibrarySyncRecoveryDialog
          open={recoveryDialogVisible}
          recovery={librarySyncStatus.recovery}
          onLater={() => setRecoveryPromptDismissed(true)}
          onPrimaryAction={handleRecoveryPrimaryAction}
        />
      )}

      <BookSurvivalReviewModal
        open={Boolean(survivalModalState)}
        book={survivalModalState?.book ?? null}
        survival={survivalModalState?.survival ?? null}
        startInDeleteConfirm={survivalModalState?.startInDeleteConfirm ?? false}
        onClose={() => setSurvivalModalState(null)}
        onResolved={() => {
          void refreshAllSilently();
          void refreshBookSyncStates();
        }}
      />
    </div>
  );
}
