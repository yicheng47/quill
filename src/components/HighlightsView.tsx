import { useCallback, useEffect, useMemo, useRef, useState, type RefObject } from "react";
import { useTranslation } from "react-i18next";
import {
  AlertCircle,
  ArrowUpDown,
  BookOpen,
  Check,
  ChevronDown,
  Copy,
  Highlighter,
  PenLine,
  SearchX,
  Sparkles,
  StickyNote,
  Trash2,
} from "lucide-react";
import type { Book } from "../hooks/useBooks";
import { useAllHighlights, type Highlight } from "../hooks/useBookmarks";
import {
  extractSyncErrorCode,
  getHighlightSyncStates,
  resolveHighlightNote,
  type HighlightSyncStateView,
} from "../platform/sync";
import { shortcutModSymbol } from "../lib/platformEnv";
import {
  getHighlightColorMeta,
  HIGHLIGHT_FILTER_COLORS,
  type HighlightSwatchColor,
} from "../utils/highlightColors";
import { sortHighlights, type HighlightSortMode } from "../utils/highlightSort";
import { openReaderWindow } from "../utils/openReaderWindow";
import { shouldSuppressSelectionClick } from "../utils/selection";
import { formatShortDate } from "../utils/vocabParse";
import BookCover from "./ui/BookCover";
import HighlightNoteConflictEditor from "./HighlightNoteConflictEditor";
import { EntitySurvivalBanner } from "./SurvivalReview";
import { Menu, MenuItem } from "./ui/Menu";
import SearchField from "./ui/SearchField";

interface HighlightsViewProps {
  booksById: ReadonlyMap<string, Book>;
  initialBookId?: string | null;
  initialHighlightId?: string | null;
  navigationSeq?: number;
  syncRefreshVersion?: number;
  searchInputRef?: RefObject<HTMLInputElement | null>;
  onNavigateToLibrary: () => void;
}

function normalizeNoteValue(value: string | null | undefined): string | null {
  const trimmed = value?.trim() ?? "";
  return trimmed.length > 0 ? trimmed : null;
}

function matchesDisplayedSingleNote(
  state: HighlightSyncStateView,
  displayedNote: string | null,
): boolean {
  if (
    state.hasNoteConflict ||
    state.noteVariants.length > 1 ||
    typeof state.noteStateToken !== "string" ||
    state.noteStateToken.length === 0
  ) {
    return false;
  }
  return normalizeNoteValue(state.noteVariants[0]?.value) === displayedNote;
}

export default function HighlightsView({
  booksById,
  initialBookId,
  initialHighlightId,
  navigationSeq,
  syncRefreshVersion = 0,
  searchInputRef,
  onNavigateToLibrary,
}: HighlightsViewProps) {
  const { t, i18n } = useTranslation();
  const mod = shortcutModSymbol();

  const [selectedBookId, setSelectedBookId] = useState<string | null>(initialBookId ?? null);
  const [colorFilter, setColorFilter] = useState<HighlightSwatchColor | null>(null);
  const [searchQuery, setSearchQuery] = useState("");
  const [sortMode, setSortMode] = useState<HighlightSortMode>("newest");
  const [sortMenuOpen, setSortMenuOpen] = useState(false);

  const [editingId, setEditingId] = useState<string | null>(null);
  const [editNoteValue, setEditNoteValue] = useState("");
  const [editPinnedSyncState, setEditPinnedSyncState] = useState<HighlightSyncStateView | null>(
    null,
  );
  const [editStaleLatest, setEditStaleLatest] = useState<HighlightSyncStateView | null>(null);
  const [editLoadingState, setEditLoadingState] = useState(false);
  const [editError, setEditError] = useState<string | null>(null);
  const [savingNote, setSavingNote] = useState(false);
  const [syncStates, setSyncStates] = useState<Map<string, HighlightSyncStateView>>(
    () => new Map(),
  );
  const [expandedConflictId, setExpandedConflictId] = useState<string | null>(null);
  const [pinnedConflictSyncState, setPinnedConflictSyncState] =
    useState<HighlightSyncStateView | null>(null);
  const syncStatesRequestIdRef = useRef(0);
  const editRequestSeqRef = useRef(0);
  const editDisplayedNoteRef = useRef<string | null>(null);
  const lastEditPropTokenRef = useRef<string | null>(null);

  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const [deletePinnedToken, setDeletePinnedToken] = useState<string | null>(null);
  const [deleteLoadingState, setDeleteLoadingState] = useState(false);
  const [deleteLoadError, setDeleteLoadError] = useState(false);
  const [deleteStaleNotice, setDeleteStaleNotice] = useState(false);
  const deleteRequestSeqRef = useRef(0);
  const [deletingId, setDeletingId] = useState<string | null>(null);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [activeHighlightId, setActiveHighlightId] = useState<string | null>(
    initialHighlightId ?? null,
  );
  const [revealSeq, setRevealSeq] = useState(0);

  const sortPopoverRef = useRef<HTMLDivElement>(null);
  const deletePopoverRef = useRef<HTMLDivElement>(null);
  const copiedTimerRef = useRef<number | null>(null);
  const lastScrolledKeyRef = useRef<string | null>(null);

  useEffect(() => {
    if (
      initialBookId === undefined &&
      initialHighlightId === undefined &&
      navigationSeq === undefined
    ) {
      return;
    }
    setColorFilter(null);
    setSearchQuery("");
    if (initialBookId !== undefined) {
      setSelectedBookId(initialBookId);
    }
    setActiveHighlightId(initialHighlightId ?? null);
    setRevealSeq((n) => n + 1);
  }, [initialBookId, initialHighlightId, navigationSeq]);

  useEffect(() => {
    return () => {
      if (copiedTimerRef.current !== null) {
        window.clearTimeout(copiedTimerRef.current);
      }
    };
  }, []);

  useEffect(() => {
    if (!sortMenuOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      if (sortPopoverRef.current && !sortPopoverRef.current.contains(e.target as Node)) {
        setSortMenuOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setSortMenuOpen(false);
    };
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [sortMenuOpen]);

  const closeDeletePopover = useCallback(() => {
    deleteRequestSeqRef.current += 1;
    setConfirmDeleteId(null);
    setDeletePinnedToken(null);
    setDeleteLoadingState(false);
    setDeleteLoadError(false);
    setDeleteStaleNotice(false);
  }, []);

  useEffect(() => {
    if (!confirmDeleteId) return;
    const onPointerDown = (e: MouseEvent) => {
      if (deletePopoverRef.current && !deletePopoverRef.current.contains(e.target as Node)) {
        closeDeletePopover();
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") closeDeletePopover();
    };
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [confirmDeleteId, closeDeletePopover]);

  const { highlights, counts, loading, refresh, remove, updateColor } =
    useAllHighlights(selectedBookId, searchQuery.trim() || undefined);

  const highlightIdsKey = useMemo(
    () => highlights.map((h) => h.id).join(","),
    [highlights],
  );

  const refreshHighlightSyncStates = useCallback(async () => {
    const ids = highlights.map((h) => h.id);
    if (ids.length === 0) {
      setSyncStates(new Map());
      return;
    }
    const reqId = ++syncStatesRequestIdRef.current;
    try {
      const rows = await getHighlightSyncStates(ids);
      if (reqId !== syncStatesRequestIdRef.current || !Array.isArray(rows)) return;
      const map = new Map<string, HighlightSyncStateView>();
      for (const row of rows) {
        if (row && typeof row.highlightId === "string") {
          map.set(row.highlightId, row);
        }
      }
      setSyncStates(map);
    } catch {
      // Keep previous state on transient errors or unstubbed test mocks
    }
  }, [highlights]);

  useEffect(() => {
    void refreshHighlightSyncStates();
  }, [highlightIdsKey, syncRefreshVersion, refreshHighlightSyncStates]);

  // Keep open inline note draft protected if a remote note edit or 1->2 conflict arrives mid-edit.
  useEffect(() => {
    if (!editingId) return;
    const latest = syncStates.get(editingId);
    if (!latest) return;
    const propChanged = latest.noteStateToken !== lastEditPropTokenRef.current;
    if (!propChanged) return;
    lastEditPropTokenRef.current = latest.noteStateToken;
    if (editPinnedSyncState) {
      if (latest.noteStateToken !== editPinnedSyncState.noteStateToken) {
        setEditStaleLatest(latest);
      }
    } else if (!editLoadingState) {
      if (matchesDisplayedSingleNote(latest, editDisplayedNoteRef.current)) {
        setEditPinnedSyncState(latest);
        setEditStaleLatest(null);
      } else {
        setEditStaleLatest(latest);
      }
    }
  }, [editingId, editPinnedSyncState, editLoadingState, syncStates]);

  // Keep pinnedConflictSyncState aligned with latest sync state while expanded
  // (never unmounting the conflict editor on a 2-to-1 refresh!).
  useEffect(() => {
    if (!expandedConflictId) return;
    const latest = syncStates.get(expandedConflictId);
    if (latest) {
      setPinnedConflictSyncState(latest);
    }
  }, [expandedConflictId, syncStates]);

  const prevSyncRefreshRef = useRef(syncRefreshVersion);
  useEffect(() => {
    if (syncRefreshVersion === prevSyncRefreshRef.current) return;
    prevSyncRefreshRef.current = syncRefreshVersion;
    void refresh();
  }, [syncRefreshVersion, refresh]);

  const countBookMap = useMemo(() => {
    const map = new Map<string, NonNullable<typeof counts>["books"][number]>();
    for (const b of counts?.books ?? []) {
      map.set(b.book_id, b);
    }
    return map;
  }, [counts]);

  const bookFormats = useMemo(() => {
    const map = new Map<string, string>();
    for (const [id, book] of booksById) {
      map.set(id, book.format);
    }
    return map;
  }, [booksById]);

  const bookOrder = useMemo(() => {
    const map = new Map<string, number>();
    (counts?.books ?? []).forEach((b, idx) => {
      map.set(b.book_id, idx);
    });
    return map;
  }, [counts?.books]);

  const selectedBookSummary = selectedBookId ? countBookMap.get(selectedBookId) ?? null : null;
  const selectedBookMeta = selectedBookId ? booksById.get(selectedBookId) ?? null : null;

  const filteredHighlights = useMemo(() => {
    const colorFiltered = colorFilter
      ? highlights.filter((h) => h.color.toLowerCase() === colorFilter)
      : highlights;
    return sortHighlights(colorFiltered, sortMode, { bookFormats, bookOrder });
  }, [highlights, colorFilter, sortMode, bookFormats, bookOrder]);

  useEffect(() => {
    const targetKey = activeHighlightId ? `${activeHighlightId}:${revealSeq}` : null;
    if (!targetKey || lastScrolledKeyRef.current === targetKey) return;
    const node = Array.from(document.querySelectorAll<HTMLElement>("[data-highlight-id]")).find(
      (el) => el.dataset.highlightId === activeHighlightId,
    );
    if (!node) return;
    lastScrolledKeyRef.current = targetKey;
    if (typeof node.scrollIntoView === "function") {
      node.scrollIntoView({ block: "nearest", behavior: "smooth" });
    }
  }, [activeHighlightId, filteredHighlights, revealSeq]);

  const loadEditSnapshot = useCallback(
    (highlightId: string, displayedNote: string | null) => {
      const reqSeq = ++editRequestSeqRef.current;
      setEditPinnedSyncState(null);
      setEditLoadingState(true);
      setEditError(null);
      void getHighlightSyncStates([highlightId])
        .then((rows) => {
          if (reqSeq !== editRequestSeqRef.current) return;
          const match = Array.isArray(rows)
            ? (rows.find((r) => r.highlightId === highlightId) ?? null)
            : null;
          if (
            !match ||
            typeof match.noteStateToken !== "string" ||
            match.noteStateToken.length === 0
          ) {
            setEditPinnedSyncState(null);
            setEditLoadingState(false);
            setEditError(
              match === null
                ? t("syncConflict.notes.notFound")
                : t("syncConflict.notes.saveFailed"),
            );
            return;
          }
          lastEditPropTokenRef.current = match.noteStateToken;
          setSyncStates((prev) => {
            const next = new Map(prev);
            next.set(highlightId, match);
            return next;
          });
          if (matchesDisplayedSingleNote(match, displayedNote)) {
            setEditPinnedSyncState(match);
            setEditStaleLatest(null);
          } else {
            setEditPinnedSyncState(null);
            setEditStaleLatest(match);
          }
          setEditLoadingState(false);
        })
        .catch(() => {
          if (reqSeq !== editRequestSeqRef.current) return;
          setEditPinnedSyncState(null);
          setEditLoadingState(false);
          setEditError(t("syncConflict.notes.saveFailed"));
        });
    },
    [t],
  );

  const startEdit = useCallback(
    (h: Highlight) => {
      closeDeletePopover();
      setExpandedConflictId(null);
      setPinnedConflictSyncState(null);
      const displayedNote = normalizeNoteValue(h.note);
      editDisplayedNoteRef.current = displayedNote;
      setEditingId(h.id);
      setEditNoteValue(h.note ?? "");
      setEditStaleLatest(null);
      setEditError(null);
      const cached = syncStates.get(h.id) ?? null;
      if (cached && typeof cached.noteStateToken === "string" && cached.noteStateToken.length > 0) {
        lastEditPropTokenRef.current = cached.noteStateToken;
        setEditLoadingState(false);
        if (matchesDisplayedSingleNote(cached, displayedNote)) {
          setEditPinnedSyncState(cached);
        } else {
          setEditPinnedSyncState(null);
          setEditStaleLatest(cached);
        }
      } else {
        lastEditPropTokenRef.current = null;
        loadEditSnapshot(h.id, displayedNote);
      }
    },
    [closeDeletePopover, loadEditSnapshot, syncStates],
  );

  const cancelEdit = useCallback(() => {
    editRequestSeqRef.current += 1;
    editDisplayedNoteRef.current = null;
    lastEditPropTokenRef.current = null;
    setEditingId(null);
    setEditNoteValue("");
    setEditPinnedSyncState(null);
    setEditStaleLatest(null);
    setEditLoadingState(false);
    setEditError(null);
  }, []);

  const saveEdit = useCallback(
    async (id: string) => {
      if (savingNote || editLoadingState || editStaleLatest || !editPinnedSyncState) return;
      setSavingNote(true);
      setEditError(null);
      try {
        const trimmed = editNoteValue.trim();
        const res = await resolveHighlightNote({
          highlightId: id,
          note: trimmed.length > 0 ? trimmed : null,
          shownVersionTokens: editPinnedSyncState.allNoteVersionTokens,
          expectedStateToken: editPinnedSyncState.noteStateToken,
        });
        if (res.status === "stale") {
          if (res.highlightState) {
            lastEditPropTokenRef.current = res.highlightState.noteStateToken;
            setEditStaleLatest(res.highlightState);
            setSyncStates((prev) => {
              const next = new Map(prev);
              next.set(id, res.highlightState!);
              return next;
            });
          } else {
            setEditError(t("syncConflict.notes.saveFailed"));
          }
          return;
        }
        if (res.status === "not_found") {
          setEditError(t("syncConflict.notes.notFound"));
          return;
        }
        editDisplayedNoteRef.current = null;
        lastEditPropTokenRef.current = null;
        setEditingId(null);
        setEditPinnedSyncState(null);
        setEditStaleLatest(null);
        setEditError(null);
        void refresh();
        void refreshHighlightSyncStates();
      } catch (err) {
        console.error("Failed to save highlight note:", err);
        setEditError(t("syncConflict.notes.saveFailed"));
      } finally {
        setSavingNote(false);
      }
    },
    [
      editLoadingState,
      editNoteValue,
      editPinnedSyncState,
      editStaleLatest,
      refresh,
      refreshHighlightSyncStates,
      savingNote,
      t,
    ],
  );

  const loadDeleteSnapshot = useCallback(
    (h: Highlight) => {
      const reqSeq = ++deleteRequestSeqRef.current;
      setDeletePinnedToken(null);
      setDeleteLoadingState(true);
      setDeleteLoadError(false);
      setDeleteStaleNotice(false);
      const displayedNote = normalizeNoteValue(h.note);
      const displayedColor = h.color.toLowerCase();
      void getHighlightSyncStates([h.id])
        .then((rows) => {
          if (reqSeq !== deleteRequestSeqRef.current) return;
          const match = Array.isArray(rows)
            ? (rows.find((r) => r.highlightId === h.id) ?? null)
            : null;
          if (!match) {
            closeDeletePopover();
            void refresh();
            return;
          }
          setSyncStates((prev) => {
            const next = new Map(prev);
            next.set(h.id, match);
            return next;
          });
          if (match.survival || match.hasNoteConflict || match.noteVariants.length > 1) {
            closeDeletePopover();
            if (match.hasNoteConflict || match.noteVariants.length > 1) {
              void refresh();
            }
            return;
          }
          if (typeof match.deleteStateToken === "string" && match.deleteStateToken.length > 0) {
            const matchesDisplayed =
              normalizeNoteValue(match.noteVariants[0]?.value) === displayedNote &&
              (match.color?.toLowerCase() ?? displayedColor) === displayedColor;
            if (!matchesDisplayed) {
              setDeletePinnedToken(null);
              setDeleteStaleNotice(true);
              setDeleteLoadingState(false);
              void refresh();
              return;
            }
            setDeletePinnedToken(match.deleteStateToken);
            setDeleteLoadingState(false);
            return;
          }
          setDeletePinnedToken(null);
          setDeleteLoadError(true);
          setDeleteLoadingState(false);
        })
        .catch(() => {
          if (reqSeq !== deleteRequestSeqRef.current) return;
          setDeletePinnedToken(null);
          setDeleteLoadError(true);
          setDeleteLoadingState(false);
        });
    },
    [closeDeletePopover, refresh],
  );

  const openDeletePopover = useCallback(
    (h: Highlight) => {
      if (confirmDeleteId === h.id) {
        closeDeletePopover();
        return;
      }
      setConfirmDeleteId(h.id);
      loadDeleteSnapshot(h);
    },
    [closeDeletePopover, confirmDeleteId, loadDeleteSnapshot],
  );

  const handleCopy = useCallback(async (h: Highlight) => {
    const parts: string[] = [];
    if (h.text_content) parts.push(h.text_content);
    if (h.note) parts.push(`— ${h.note}`);
    const payload = parts.join("\n\n");
    if (!payload) return;
    try {
      await navigator.clipboard?.writeText(payload);
      setCopiedId(h.id);
      if (copiedTimerRef.current !== null) {
        window.clearTimeout(copiedTimerRef.current);
      }
      copiedTimerRef.current = window.setTimeout(() => {
        setCopiedId(null);
        copiedTimerRef.current = null;
      }, 1500);
    } catch (err) {
      console.error("Failed to copy highlight:", err);
    }
  }, []);

  const handleConfirmDelete = useCallback(
    async (id: string) => {
      if (deletingId || deleteLoadingState || deleteLoadError || !deletePinnedToken) return;
      setDeletingId(id);
      setDeleteStaleNotice(false);
      try {
        await remove(id, deletePinnedToken);
        closeDeletePopover();
        if (editingId === id) cancelEdit();
        if (selectedBookId && highlights.length <= 1) {
          setSelectedBookId(null);
        }
      } catch (err) {
        const code = extractSyncErrorCode(err);
        if (code === "survival_review_required") {
          closeDeletePopover();
          void refreshHighlightSyncStates();
          return;
        }
        if (code === "delete_stale") {
          try {
            const rows = await getHighlightSyncStates([id]);
            const match = Array.isArray(rows)
              ? (rows.find((r) => r.highlightId === id) ?? null)
              : null;
            if (!match) {
              closeDeletePopover();
              void refresh();
              return;
            }
            setSyncStates((prev) => {
              const next = new Map(prev);
              next.set(id, match);
              return next;
            });
            if (match.survival || match.hasNoteConflict || match.noteVariants.length > 1) {
              closeDeletePopover();
              void refresh();
              return;
            }
            // Never silently arm a new unseen token after a stale refusal; refresh
            // the card and require an explicit re-verify before re-enabling Remove.
            setDeletePinnedToken(null);
            setDeleteStaleNotice(true);
            void refresh();
            return;
          } catch {
            setDeletePinnedToken(null);
            setDeleteLoadError(true);
          }
          return;
        }
        console.error("Failed to remove highlight:", err);
      } finally {
        setDeletingId(null);
      }
    },
    [
      cancelEdit,
      closeDeletePopover,
      deleteLoadError,
      deleteLoadingState,
      deletePinnedToken,
      deletingId,
      editingId,
      highlights.length,
      refresh,
      refreshHighlightSyncStates,
      remove,
      selectedBookId,
    ],
  );

  const handleRecolor = useCallback(
    async (id: string, color: HighlightSwatchColor) => {
      try {
        await updateColor(id, color);
      } catch (err) {
        console.error("Failed to recolor highlight:", err);
      }
    },
    [updateColor],
  );

  const totalCount = counts?.total ?? 0;
  const bookCount = counts?.book_count ?? 0;
  const isGloballyEmpty =
    !loading &&
    counts !== null &&
    counts.total === 0 &&
    !searchQuery.trim() &&
    colorFilter === null &&
    selectedBookId === null;

  const hasActiveFilter = Boolean(searchQuery.trim() || colorFilter !== null);

  const sortLabel =
    sortMode === "newest"
      ? t("highlights.sortNewest")
      : sortMode === "oldest"
        ? t("highlights.sortOldest")
        : t("highlights.sortChapter");

  const resolveBookTitle = (h: Highlight) =>
    booksById.get(h.book_id)?.title ??
    countBookMap.get(h.book_id)?.book_title ??
    h.book_title ??
    t("common.unknownBook");

  return (
    <main className="flex-1 min-h-0 flex flex-col overflow-hidden px-10 pt-1 pb-6">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-4 pb-5 shrink-0">
        <div className="flex items-baseline gap-3 min-w-0">
          <h1 className="text-[28px] font-semibold tracking-[-0.5px] leading-[1.15] text-text-primary">
            {t("highlights.title")}
          </h1>
          <span className="font-mono text-[12.5px] text-text-tertiary shrink-0">
            {totalCount === 0
              ? t("highlights.countZero")
              : t("highlights.summaryAll", {
                  count: totalCount,
                  booksLabel: t("common.booksCount", { count: bookCount }),
                })}
          </span>
        </div>

        {!isGloballyEmpty && (
          <div className="flex flex-wrap items-center justify-end gap-2.5">
            {/* Color filter pill */}
            <div
              role="group"
              aria-label={t("highlights.colorFilterLabel")}
              className="h-10 px-2 rounded-full dawn-glass inline-flex items-center gap-1.5"
            >
              <button
                type="button"
                onClick={() => setColorFilter(null)}
                aria-pressed={colorFilter === null}
                className={`h-7 px-3 rounded-full text-[13px] cursor-pointer transition-colors ${
                  colorFilter === null
                    ? "bg-accent-tint text-accent-on-tint font-semibold"
                    : "text-text-secondary hover:text-text-primary hover:bg-surface-hover"
                }`}
              >
                {t("highlights.colorAll")}
              </button>
              {HIGHLIGHT_FILTER_COLORS.map((c) => {
                const active = colorFilter === c.name;
                return (
                  <button
                    key={c.name}
                    type="button"
                    onClick={() =>
                      setColorFilter((prev) =>
                        prev === c.name ? null : (c.name as HighlightSwatchColor),
                      )
                    }
                    aria-label={t(c.i18nKey)}
                    aria-pressed={active}
                    className={`size-[22px] rounded-full cursor-pointer transition-transform border border-border-default ${c.swatchClass} ${
                      active
                        ? "ring-2 ring-accent ring-offset-2 ring-offset-surface-solid scale-105"
                        : "hover:scale-110"
                    }`}
                  />
                );
              })}
            </div>

            <SearchField
              ref={searchInputRef}
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
              onClear={() => setSearchQuery("")}
              placeholder={t("highlights.searchPlaceholder")}
              aria-label={t("highlights.searchPlaceholder")}
              shortcutHint={`${mod}F`}
              className="w-[210px] sm:w-[235px]"
            />

            <div className="relative" ref={sortPopoverRef}>
              <button
                type="button"
                onClick={() => setSortMenuOpen((prev) => !prev)}
                aria-expanded={sortMenuOpen}
                aria-haspopup="menu"
                aria-label={t("highlights.sortLabel")}
                className="h-10 px-3.5 rounded-full dawn-glass text-[13px] font-medium text-text-primary hover:bg-surface-solid inline-flex items-center gap-2 cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-focus-ring"
              >
                <ArrowUpDown size={14} className="text-text-secondary" />
                <span>{sortLabel}</span>
                <ChevronDown size={14} className="text-text-tertiary" />
              </button>

              {sortMenuOpen && (
                <div className="absolute right-0 top-[calc(100%+6px)] z-30 w-52">
                  <Menu role="menu" aria-label={t("highlights.sortLabel")}>
                    {(
                      [
                        { mode: "newest", label: t("highlights.sortNewest") },
                        { mode: "oldest", label: t("highlights.sortOldest") },
                        { mode: "chapter", label: t("highlights.sortChapter") },
                      ] as const
                    ).map((opt) => (
                      <MenuItem
                        key={opt.mode}
                        role="menuitemradio"
                        aria-checked={sortMode === opt.mode}
                        active={sortMode === opt.mode}
                        onClick={() => {
                          setSortMode(opt.mode);
                          setSortMenuOpen(false);
                        }}
                        shortcut={sortMode === opt.mode ? "✓" : undefined}
                      >
                        {opt.label}
                      </MenuItem>
                    ))}
                  </Menu>
                </div>
              )}
            </div>
          </div>
        )}
      </div>

      {/* Body */}
      {isGloballyEmpty ? (
        <div className="flex-1 min-h-0 dawn-glass rounded-surface flex items-center justify-center p-8">
          <div className="max-w-[420px] flex flex-col items-center text-center">
            <div className="size-12 rounded-[14px] bg-accent-tint text-accent-fg flex items-center justify-center mb-4">
              <Highlighter size={22} />
            </div>
            <h2 className="text-[20px] font-semibold tracking-[-0.3px] text-text-primary mb-2">
              {t("highlights.emptyTitle")}
            </h2>
            <p className="text-[13.5px] leading-[1.55] text-text-secondary mb-5">
              {t("highlights.emptyBody")}
            </p>
            <div className="flex items-center gap-2 mb-6" aria-hidden="true">
              <span className="w-7 h-1.5 rounded-full bg-hl-yellow border border-border-subtle" />
              <span className="w-7 h-1.5 rounded-full bg-hl-green border border-border-subtle" />
              <span className="w-7 h-1.5 rounded-full bg-hl-blue border border-border-subtle" />
              <span className="w-7 h-1.5 rounded-full bg-hl-pink border border-border-subtle" />
            </div>
            <button
              type="button"
              onClick={onNavigateToLibrary}
              className="h-10 px-5 rounded-control bg-accent hover:bg-accent-hover text-text-on-accent text-[13.5px] font-semibold inline-flex items-center gap-2 cursor-pointer transition-colors"
            >
              <BookOpen size={15} />
              <span>{t("highlights.emptyCta")}</span>
            </button>
          </div>
        </div>
      ) : (
        <div className="flex-1 min-h-0 flex gap-4 overflow-hidden">
          {/* Left Book Rail */}
          <aside
            aria-label={t("highlights.booksRail")}
            className="w-[290px] lg:w-[320px] shrink-0 dawn-glass rounded-surface p-2.5 overflow-y-auto flex flex-col gap-0.5"
          >
            <button
              type="button"
              onClick={() => setSelectedBookId(null)}
              aria-current={selectedBookId === null ? "true" : undefined}
              className={`w-full px-3 py-2.5 rounded-[6px] flex items-center gap-2.5 text-left cursor-pointer transition-colors ${
                selectedBookId === null
                  ? "bg-accent-tint text-accent-on-tint font-semibold"
                  : "text-text-primary hover:bg-surface-hover font-medium"
              }`}
            >
              <Highlighter
                size={15}
                className={selectedBookId === null ? "text-accent-fg" : "text-text-tertiary"}
              />
              <span className="flex-1 min-w-0 truncate text-[13.5px]">
                {t("highlights.allHighlights")}
              </span>
              <span
                className={`font-mono text-[12px] shrink-0 ${
                  selectedBookId === null ? "text-accent-fg" : "text-text-tertiary"
                }`}
              >
                {totalCount}
              </span>
            </button>

            {(counts?.books.length ?? 0) > 0 && (
              <div className="my-1.5 mx-1 h-px bg-border-subtle shrink-0" />
            )}

            {(counts?.books ?? []).map((b) => {
              const active = selectedBookId === b.book_id;
              const bookMeta = booksById.get(b.book_id);
              return (
                <button
                  key={b.book_id}
                  type="button"
                  onClick={() => setSelectedBookId(b.book_id)}
                  aria-current={active ? "true" : undefined}
                  className={`w-full px-2.5 py-2 rounded-[6px] flex items-center gap-2.5 text-left cursor-pointer transition-colors ${
                    active
                      ? "bg-accent-tint text-accent-on-tint font-semibold"
                      : "text-text-primary hover:bg-surface-hover"
                  }`}
                >
                  <BookCover
                    title={b.book_title}
                    author={bookMeta?.author ?? b.book_author}
                    coverData={bookMeta?.cover_data ?? b.cover_data}
                    coverPath={bookMeta?.cover_path ?? b.cover_path}
                    radius="xs"
                    shadow={false}
                    className="w-7 h-10 shrink-0"
                  />
                  <span className="flex-1 min-w-0 truncate text-[13.5px]">{b.book_title}</span>
                  <span
                    className={`font-mono text-[12px] shrink-0 ${
                      active ? "text-accent-fg" : "text-text-tertiary"
                    }`}
                  >
                    {b.count}
                  </span>
                </button>
              );
            })}
          </aside>

          {/* Right Highlight Stream */}
          <section className="flex-1 min-w-0 dawn-glass rounded-surface overflow-y-auto p-6 flex flex-col">
            {selectedBookId && selectedBookSummary && (
              <div className="flex flex-wrap items-center justify-between gap-4 pb-5 mb-5 border-b border-border-subtle shrink-0">
                <div className="flex items-center gap-3.5 min-w-0">
                  <BookCover
                    title={selectedBookSummary.book_title}
                    author={selectedBookMeta?.author ?? selectedBookSummary.book_author}
                    coverData={selectedBookMeta?.cover_data ?? selectedBookSummary.cover_data}
                    coverPath={selectedBookMeta?.cover_path ?? selectedBookSummary.cover_path}
                    radius="xs"
                    className="w-11 h-[62px] shrink-0"
                  />
                  <div className="min-w-0">
                    <h2 className="text-[20px] font-semibold tracking-[-0.3px] text-text-primary truncate">
                      {selectedBookSummary.book_title}
                    </h2>
                    <p className="text-[13px] text-text-secondary truncate mt-0.5">
                      {[
                        selectedBookMeta?.author ?? selectedBookSummary.book_author,
                        t("highlights.bookHighlightsCount", { count: selectedBookSummary.count }),
                        t("library.percentRead", {
                          progress: Math.round(
                            selectedBookMeta?.progress ?? selectedBookSummary.book_progress ?? 0,
                          ),
                        }),
                      ]
                        .filter(Boolean)
                        .join(" · ")}
                    </p>
                  </div>
                </div>

                <button
                  type="button"
                  onClick={() => openReaderWindow(selectedBookSummary.book_id)}
                  className="h-9 px-4 rounded-control bg-surface-chip border border-border-default hover:bg-surface-solid text-[13px] font-medium text-text-primary inline-flex items-center gap-2 cursor-pointer transition-colors shrink-0"
                >
                  <BookOpen size={14} className="text-text-secondary" />
                  <span>{t("highlights.openBook")}</span>
                </button>
              </div>
            )}

            {loading && highlights.length === 0 ? (
              <div className="flex-1 flex items-center justify-center text-[13.5px] text-text-tertiary">
                {t("common.loading")}
              </div>
            ) : filteredHighlights.length === 0 ? (
              <div className="flex-1 flex items-center justify-center p-8">
                <div className="max-w-[360px] flex flex-col items-center text-center">
                  <div className="size-10 rounded-full bg-surface-inset border border-border-subtle flex items-center justify-center text-text-tertiary mb-3">
                    <SearchX size={18} />
                  </div>
                  <p className="text-[15px] font-semibold text-text-primary mb-1">
                    {t("highlights.noMatchTitle")}
                  </p>
                  <p className="text-[13px] text-text-secondary mb-4">
                    {t("highlights.noMatchBody")}
                  </p>
                  {hasActiveFilter && (
                    <button
                      type="button"
                      onClick={() => {
                        setColorFilter(null);
                        setSearchQuery("");
                      }}
                      className="h-8 px-4 rounded-control bg-surface-chip border border-border-default hover:bg-surface-solid text-[12.5px] font-medium text-text-primary cursor-pointer transition-colors"
                    >
                      {t("highlights.clearFilters")}
                    </button>
                  )}
                </div>
              </div>
            ) : (
              <div className="flex flex-col gap-3">
                {filteredHighlights.map((h) => {
                  const colorMeta = getHighlightColorMeta(h.color);
                  const hSync = syncStates.get(h.id);
                  const isConflictEditorOpen = expandedConflictId === h.id;
                  const conflictSyncState =
                    hSync ?? (isConflictEditorOpen ? pinnedConflictSyncState : null);
                  const hasNoteConflict = Boolean(hSync?.hasNoteConflict);
                  const isEditing = editingId === h.id;
                  const showConflictEditor = Boolean(
                    !isEditing && conflictSyncState && (hasNoteConflict || isConflictEditorOpen),
                  );
                  const hSurvival = hSync?.survival ?? null;
                  const canShowOrdinaryDelete =
                    !hSurvival && !isEditing && !isConflictEditorOpen && !hasNoteConflict;
                  const isConfirmingDelete = canShowOrdinaryDelete && confirmDeleteId === h.id;
                  const isActiveTarget = activeHighlightId === h.id;
                  const bookMeta = booksById.get(h.book_id);
                  const bookSummary = countBookMap.get(h.book_id);
                  const hBookTitle = resolveBookTitle(h);

                  return (
                    <article
                      key={h.id}
                      data-highlight-id={h.id}
                      className={`group relative rounded-[6px] border p-4 transition-all ${
                        isEditing || isActiveTarget
                          ? "border-accent/55 bg-surface-solid ring-2 ring-focus-ring"
                          : "border-border-subtle bg-surface-inset hover:border-accent/40 hover:bg-surface-solid"
                      }`}
                    >
                      {/* Top attribution / hover action row */}
                      <div className="flex items-center justify-between gap-3 mb-2.5 min-h-[26px]">
                        <div className="flex items-center gap-2 min-w-0">
                          {selectedBookId === null ? (
                            <>
                              <BookCover
                                title={hBookTitle}
                                author={bookMeta?.author ?? bookSummary?.book_author ?? h.book_author}
                                coverData={bookMeta?.cover_data ?? bookSummary?.cover_data}
                                coverPath={bookMeta?.cover_path ?? bookSummary?.cover_path}
                                radius="xs"
                                shadow={false}
                                className="w-[18px] h-[26px] shrink-0"
                              />
                              <button
                                type="button"
                                onClick={() => setSelectedBookId(h.book_id)}
                                className="text-[13px] font-semibold text-text-primary hover:text-accent-fg truncate cursor-pointer text-left"
                              >
                                {hBookTitle}
                              </button>
                              <span className="font-mono text-[11px] text-text-tertiary shrink-0">
                                {formatShortDate(h.created_at, i18n.language)}
                              </span>
                            </>
                          ) : (
                            <span className="font-mono text-[11px] text-text-tertiary">
                              {formatShortDate(h.created_at, i18n.language)}
                              {isEditing
                                ? ` · ${t("highlights.highlightedIn", { color: t(colorMeta.i18nKey) })}`
                                : ""}
                            </span>
                          )}
                        </div>

                        {/* Hover / focus action pill */}
                        <div
                          className={`inline-flex items-center gap-1 px-2 py-1 rounded-full bg-surface-solid border border-border-default shadow-sm transition-opacity shrink-0 ${
                            isConfirmingDelete || copiedId === h.id
                              ? "opacity-100"
                              : "opacity-0 group-hover:opacity-100 focus-within:opacity-100"
                          }`}
                        >
                          {HIGHLIGHT_FILTER_COLORS.map((swatch) => {
                            const current = h.color.toLowerCase() === swatch.name;
                            return (
                              <button
                                key={swatch.name}
                                type="button"
                                onClick={() => handleRecolor(h.id, swatch.name as HighlightSwatchColor)}
                                aria-label={t("highlights.recolorTo", {
                                  color: t(swatch.i18nKey),
                                })}
                                aria-pressed={current}
                                className={`size-3.5 rounded-full cursor-pointer border border-border-default transition-transform ${swatch.swatchClass} ${
                                  current ? "ring-1.5 ring-text-primary scale-110" : "hover:scale-110"
                                }`}
                              />
                            );
                          })}

                          <span className="w-px h-3.5 bg-border-subtle mx-1" aria-hidden="true" />

                          <button
                            type="button"
                            onClick={() => {
                              if (hasNoteConflict && hSync) {
                                closeDeletePopover();
                                setEditingId(null);
                                setPinnedConflictSyncState(hSync);
                                setExpandedConflictId(h.id);
                              } else {
                                startEdit(h);
                              }
                            }}
                            aria-label={t("highlights.editNote")}
                            className="px-2 py-0.5 rounded-full text-[11.5px] font-medium text-text-secondary hover:text-text-primary hover:bg-surface-hover inline-flex items-center gap-1 cursor-pointer"
                          >
                            <PenLine size={12} />
                            <span>{t("highlights.editNote")}</span>
                          </button>

                          <button
                            type="button"
                            onClick={() => handleCopy(h)}
                            aria-label={t("highlights.copy")}
                            className="px-2 py-0.5 rounded-full text-[11.5px] font-medium text-text-secondary hover:text-text-primary hover:bg-surface-hover inline-flex items-center gap-1 cursor-pointer"
                          >
                            {copiedId === h.id ? <Check size={12} /> : <Copy size={12} />}
                            <span>
                              {copiedId === h.id ? t("common.copied") : t("highlights.copy")}
                            </span>
                          </button>

                          <button
                            type="button"
                            onClick={() =>
                              openReaderWindow(h.book_id, {
                                cfi: h.cfi_range,
                                quote: h.text_content || undefined,
                                openChat: true,
                              })
                            }
                            aria-label={t("highlights.ask")}
                            className="px-2 py-0.5 rounded-full text-[11.5px] font-medium text-text-secondary hover:text-accent-on-tint hover:bg-accent-tint inline-flex items-center gap-1 cursor-pointer"
                          >
                            <Sparkles size={12} />
                            <span>{t("highlights.ask")}</span>
                          </button>

                          <button
                            type="button"
                            onClick={() =>
                              openReaderWindow(h.book_id, {
                                cfi: h.cfi_range,
                              })
                            }
                            aria-label={t("highlights.openInBook")}
                            className="px-2 py-0.5 rounded-full text-[11.5px] font-medium text-text-secondary hover:text-text-primary hover:bg-surface-hover inline-flex items-center gap-1 cursor-pointer"
                          >
                            <BookOpen size={12} />
                            <span>{t("highlights.open")}</span>
                          </button>

                          {canShowOrdinaryDelete && (
                            <button
                              type="button"
                              onClick={() => openDeletePopover(h)}
                              aria-label={t("highlights.delete")}
                              className="p-1 rounded-full text-danger hover:bg-danger-tint cursor-pointer"
                            >
                              <Trash2 size={12} />
                            </button>
                          )}
                        </div>
                      </div>

                      {/* Quote with colored accent bar */}
                      <div className={`border-l-[3px] pl-3.5 ${colorMeta.barClass}`}>
                        <p className="font-reading text-[16px] leading-[1.6] text-text-primary select-text">
                          {h.text_content || t("highlights.untitledPassage")}
                        </p>
                      </div>

                      {/* Inline Note Editor, Conflict Resolver, or Saved Note */}
                      {showConflictEditor && conflictSyncState ? (
                        <HighlightNoteConflictEditor
                          syncState={conflictSyncState}
                          expanded={isConflictEditorOpen}
                          onExpand={() => {
                            closeDeletePopover();
                            setEditingId(null);
                            setPinnedConflictSyncState(conflictSyncState);
                            setExpandedConflictId(h.id);
                          }}
                          onCancel={() => {
                            setExpandedConflictId(null);
                            setPinnedConflictSyncState(null);
                          }}
                          onResolved={() => {
                            setExpandedConflictId(null);
                            setPinnedConflictSyncState(null);
                            void refresh();
                            void refreshHighlightSyncStates();
                          }}
                        />
                      ) : isEditing ? (
                        <div className="mt-3 rounded-[6px] border border-accent/60 bg-surface-solid p-3 flex flex-col gap-2">
                          {editStaleLatest && (
                            <div
                              role="alert"
                              data-testid="regular-note-stale-banner"
                              className="rounded-[8px] p-2.5 bg-warning-tint border border-warning/35 flex flex-col gap-2"
                            >
                              <div className="flex items-start gap-2">
                                <AlertCircle size={14} className="text-warning shrink-0 mt-0.5" />
                                <div className="min-w-0 flex-1">
                                  <p className="text-[12px] font-semibold text-text-primary">
                                    {t("syncConflict.notes.newerArrivedTitle")}
                                  </p>
                                  <p className="text-[11.5px] text-text-secondary leading-snug">
                                    {t("syncConflict.notes.newerArrivedBody")}
                                  </p>
                                  {editStaleLatest.noteVariants.map((v, idx) => (
                                    <p
                                      key={idx}
                                      className="mt-1 text-[12px] text-text-primary bg-surface-solid/80 rounded-[6px] px-2 py-1 border border-border-subtle whitespace-pre-wrap break-words"
                                    >
                                      {v.value ?? t("syncConflict.notes.clearedValue")}
                                    </p>
                                  ))}
                                </div>
                              </div>
                              <div className="flex justify-end">
                                <button
                                  type="button"
                                  onClick={() => {
                                    setEditPinnedSyncState(editStaleLatest);
                                    setEditStaleLatest(null);
                                    setEditError(null);
                                  }}
                                  className="h-7 px-2.5 rounded-control bg-surface-solid border border-border-default hover:bg-surface-hover text-[11.5px] font-semibold text-text-primary cursor-pointer"
                                >
                                  {t("syncConflict.notes.reviewChanges")}
                                </button>
                              </div>
                            </div>
                          )}
                          {!editStaleLatest && editPinnedSyncState?.hasNoteConflict && (
                            <div className="rounded-[8px] border border-border-subtle divide-y divide-border-subtle overflow-hidden bg-surface-inset">
                              {editPinnedSyncState.noteVariants.map((variant, idx) => (
                                <div key={idx} className="p-2 flex flex-col gap-1">
                                  <div className="flex items-center justify-between gap-2">
                                    <span className="text-[11px] font-semibold text-text-tertiary">
                                      {t("syncConflict.notes.versionLabel", { index: idx + 1 })}
                                    </span>
                                    <button
                                      type="button"
                                      onClick={() => setEditNoteValue(variant.value ?? "")}
                                      className="text-[11.5px] font-semibold text-accent-fg hover:underline cursor-pointer shrink-0"
                                    >
                                      {variant.value == null
                                        ? t("syncConflict.notes.useCleared")
                                        : t("syncConflict.notes.useThisText")}
                                    </button>
                                  </div>
                                  <p className="text-[12px] text-text-primary whitespace-pre-wrap break-words">
                                    {variant.value ?? t("syncConflict.notes.clearedValue")}
                                  </p>
                                </div>
                              ))}
                            </div>
                          )}
                          {editError && (
                            <div
                              role="alert"
                              className="rounded-[8px] px-2.5 py-2 bg-danger-tint border border-danger/35 flex items-center justify-between gap-2 text-[12px] text-danger"
                            >
                              <span>{editError}</span>
                              {!editPinnedSyncState && (
                                <button
                                  type="button"
                                  onClick={() =>
                                    loadEditSnapshot(h.id, editDisplayedNoteRef.current)
                                  }
                                  className="shrink-0 px-2 py-0.5 rounded-control bg-surface-solid border border-border-default text-[11.5px] font-semibold text-text-primary hover:bg-surface-hover cursor-pointer"
                                >
                                  {t("settings.librarySync.actions.retry")}
                                </button>
                              )}
                            </div>
                          )}
                          <textarea
                            autoFocus
                            rows={3}
                            value={editNoteValue}
                            onChange={(e) => setEditNoteValue(e.target.value)}
                            onKeyDown={(e) => {
                              if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
                                e.preventDefault();
                                void saveEdit(h.id);
                              } else if (e.key === "Escape") {
                                e.preventDefault();
                                cancelEdit();
                              }
                            }}
                            placeholder={t("highlights.notePlaceholder")}
                            aria-label={t("highlights.notePlaceholder")}
                            className="w-full resize-none bg-transparent text-[13.5px] leading-[1.5] text-text-primary placeholder:text-text-tertiary outline-none"
                          />
                          <div className="pt-2 border-t border-border-subtle flex items-center justify-between gap-2">
                            <span className="font-mono text-[11px] text-text-tertiary">
                              {t("highlights.noteShortcuts", { mod })}
                            </span>
                            <div className="flex items-center gap-2">
                              <button
                                type="button"
                                onClick={cancelEdit}
                                className="h-8 px-3.5 rounded-control bg-surface-chip border border-border-default hover:bg-surface-solid text-[12.5px] font-medium text-text-primary cursor-pointer"
                              >
                                {t("common.cancel")}
                              </button>
                              <button
                                type="button"
                                disabled={
                                  savingNote ||
                                  editLoadingState ||
                                  Boolean(editStaleLatest) ||
                                  !editPinnedSyncState
                                }
                                onClick={() => saveEdit(h.id)}
                                className="h-8 px-4 rounded-control bg-accent hover:bg-accent-hover text-text-on-accent text-[12.5px] font-semibold inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-60"
                              >
                                <Check size={13} />
                                <span>{t("highlights.saveNote")}</span>
                              </button>
                            </div>
                          </div>
                        </div>
                      ) : (
                        h.note && (
                          <button
                            type="button"
                            onClick={(e) => {
                              if (shouldSuppressSelectionClick(e)) return;
                              startEdit(h);
                            }}
                            className="mt-2.5 w-full text-left px-3 py-2 rounded-[8px] bg-surface-hover hover:bg-border-subtle border border-border-subtle flex items-start gap-2 cursor-pointer transition-colors"
                          >
                            <StickyNote size={13} className="text-accent-fg mt-0.5 shrink-0" />
                            <span className="text-[13px] leading-[1.45] text-text-secondary whitespace-pre-wrap select-text">
                              {h.note}
                            </span>
                          </button>
                        )
                      )}

                      {hSurvival && (
                        <div className="mt-2.5">
                          <EntitySurvivalBanner
                            survival={hSurvival}
                            itemLabel={h.text_content?.trim() || hBookTitle}
                            onUpdated={() => {
                              void refresh();
                              void refreshHighlightSyncStates();
                            }}
                          />
                        </div>
                      )}

                      {/* Delete Confirmation Popover */}
                      {isConfirmingDelete && (
                        <div
                          ref={deletePopoverRef}
                          role="dialog"
                          aria-label={t("highlights.deleteTitle")}
                          className="absolute right-4 top-12 z-30 w-[300px] dawn-menu rounded-surface p-4 border border-border-default"
                        >
                          <div className="flex items-center gap-2 text-text-primary mb-1.5">
                            <Trash2 size={14} className="text-danger shrink-0" />
                            <h3 className="text-[13.5px] font-semibold">
                              {t("highlights.deleteTitle")}
                            </h3>
                          </div>
                          <p className="text-[12.5px] leading-[1.45] text-text-secondary mb-3">
                            {t("highlights.deleteBody", { title: hBookTitle })}
                          </p>
                          {deleteStaleNotice && (
                            <div
                              role="alert"
                              className="mb-3 rounded-[8px] px-2.5 py-2 bg-warning-tint border border-warning/35 flex items-start justify-between gap-2 text-[12px] text-warning"
                            >
                              <div className="flex items-start gap-2 min-w-0">
                                <AlertCircle size={14} className="shrink-0 mt-0.5" />
                                <span>{t("syncConflict.survival.staleNotice")}</span>
                              </div>
                              {!deletePinnedToken && (
                                <button
                                  type="button"
                                  onClick={() => loadDeleteSnapshot(h)}
                                  className="shrink-0 px-2 py-0.5 rounded-control bg-surface-solid border border-border-default text-[11.5px] font-semibold text-text-primary hover:bg-surface-hover cursor-pointer"
                                >
                                  {t("syncConflict.notes.reviewChanges")}
                                </button>
                              )}
                            </div>
                          )}
                          {deleteLoadError && (
                            <div
                              role="alert"
                              className="mb-3 rounded-[8px] px-2.5 py-2 bg-danger-tint border border-danger/35 flex items-start justify-between gap-2 text-[12px] text-danger"
                            >
                              <span>{t("highlights.deleteLoadFailed")}</span>
                              <button
                                type="button"
                                onClick={() => loadDeleteSnapshot(h)}
                                className="shrink-0 px-2 py-0.5 rounded-control bg-surface-solid border border-border-default text-[11.5px] font-semibold text-text-primary hover:bg-surface-hover cursor-pointer"
                              >
                                {t("settings.librarySync.actions.retry")}
                              </button>
                            </div>
                          )}
                          <div className="flex items-center justify-end gap-2">
                            <button
                              type="button"
                              onClick={closeDeletePopover}
                              className="h-8 px-3.5 rounded-control bg-surface-chip border border-border-default hover:bg-surface-solid text-[12.5px] font-medium text-text-primary cursor-pointer"
                            >
                              {t("common.cancel")}
                            </button>
                            <button
                              type="button"
                              disabled={
                                deletingId === h.id ||
                                deleteLoadingState ||
                                deleteLoadError ||
                                !deletePinnedToken
                              }
                              onClick={() => handleConfirmDelete(h.id)}
                              className="h-8 px-3.5 rounded-control bg-danger hover:bg-danger-hover text-text-on-accent text-[12.5px] font-semibold cursor-pointer disabled:opacity-60"
                            >
                              {t("highlights.remove")}
                            </button>
                          </div>
                        </div>
                      )}
                    </article>
                  );
                })}
              </div>
            )}
          </section>
        </div>
      )}
    </main>
  );
}
