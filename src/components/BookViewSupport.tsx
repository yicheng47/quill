import { useEffect, useRef } from "react";
import { useTranslation } from "react-i18next";
import {
  AlertTriangle,
  CloudOff,
  HardDrive,
  Loader2,
  RefreshCw,
  ShieldAlert,
  WifiOff,
} from "lucide-react";
import type { Book } from "../hooks/useBooks";
import { deleteBook, markFinished, updateBookStatus } from "../hooks/useBooks";
import {
  getEntitySurvivals,
  type BookSyncStateView,
  type EntitySurvivalView,
} from "../platform/sync";
import { openReaderWindow } from "../utils/openReaderWindow";
import BookContextMenu from "./BookContextMenu";
import EditMetadataModal from "./EditMetadataModal";
import DeleteBookModal from "./DeleteBookModal";

export interface BookMenuTarget {
  x: number;
  y: number;
  book: Book;
}

interface BookSyncBadgesProps {
  book: Book;
  syncState?: BookSyncStateView | null;
  syncControlsEnabled?: boolean;
  retrying?: boolean;
  compact?: boolean;
  onRetryBook?: (bookId: string) => void;
  onReviewSurvival?: (
    book: Book,
    survival: EntitySurvivalView,
    startInDeleteConfirm?: boolean,
  ) => void;
}

export function BookSyncBadges({
  book,
  syncState,
  syncControlsEnabled = false,
  retrying = false,
  compact = false,
  onRetryBook,
  onReviewSurvival,
}: BookSyncBadgesProps) {
  const { t } = useTranslation();
  if (!syncState) return null;

  const availability = syncState.bookAvailability;
  const showAvailability =
    availability === "downloading" ||
    availability === "failed" ||
    availability === "offline" ||
    availability === "low_space" ||
    availability === "disconnected";
  const survival = syncState.survival ?? null;

  if (!showAvailability && !survival) return null;

  const sizeClass = compact ? "px-2 py-0.5 text-[10.5px]" : "px-2.5 py-0.5 text-[11px]";
  const iconSize = compact ? 10.5 : 11.5;

  return (
    <div className="flex flex-wrap items-center gap-1.5 min-w-0">
      {availability === "downloading" && (
        <span
          data-testid={`book-availability-pill-${book.id}`}
          data-availability="downloading"
          className={`inline-flex items-center gap-1 rounded-full bg-accent-tint border border-accent/25 text-accent-on-tint font-semibold max-w-full ${sizeClass}`}
        >
          <Loader2 size={iconSize} className="animate-spin shrink-0" />
          <span className="truncate">{t("syncAvailability.pill.downloading")}</span>
        </span>
      )}

      {availability === "failed" &&
        (syncControlsEnabled && onRetryBook ? (
          <button
            type="button"
            disabled={retrying}
            data-testid={`book-retry-btn-${book.id}`}
            onClick={(e) => {
              e.stopPropagation();
              onRetryBook(book.id);
            }}
            className={`inline-flex items-center gap-1 rounded-full bg-warning-tint border border-warning/35 hover:bg-warning/20 text-warning font-semibold cursor-pointer transition-colors disabled:opacity-60 max-w-full ${sizeClass}`}
          >
            {retrying ? (
              <Loader2 size={iconSize} className="animate-spin shrink-0" />
            ) : (
              <RefreshCw size={iconSize} className="shrink-0" />
            )}
            <span className="truncate">{t("syncAvailability.action.retryDownload")}</span>
          </button>
        ) : (
          <span
            data-testid={`book-availability-pill-${book.id}`}
            data-availability="failed"
            className={`inline-flex items-center gap-1 rounded-full bg-warning-tint border border-warning/35 text-warning font-semibold max-w-full ${sizeClass}`}
          >
            <AlertTriangle size={iconSize} className="shrink-0" />
            <span className="truncate">{t("syncAvailability.pill.downloadFailed")}</span>
          </span>
        ))}

      {availability === "offline" && (
        <span
          data-testid={`book-availability-pill-${book.id}`}
          data-availability="offline"
          className={`inline-flex items-center gap-1 rounded-full bg-surface-chip border border-border-default text-text-secondary font-medium max-w-full ${sizeClass}`}
        >
          <WifiOff size={iconSize} className="shrink-0" />
          <span className="truncate">{t("syncAvailability.pill.offline")}</span>
        </span>
      )}

      {availability === "low_space" && (
        <span
          data-testid={`book-availability-pill-${book.id}`}
          data-availability="low_space"
          className={`inline-flex items-center gap-1 rounded-full bg-warning-tint border border-warning/35 text-warning font-semibold max-w-full ${sizeClass}`}
        >
          <HardDrive size={iconSize} className="shrink-0" />
          <span className="truncate">{t("syncAvailability.pill.lowSpace")}</span>
        </span>
      )}

      {availability === "disconnected" && (
        <span
          data-testid={`book-availability-pill-${book.id}`}
          data-availability="disconnected"
          className={`inline-flex items-center gap-1 rounded-full bg-surface-chip border border-border-default text-text-secondary font-medium max-w-full ${sizeClass}`}
        >
          <CloudOff size={iconSize} className="shrink-0" />
          <span className="truncate">{t("syncAvailability.pill.notOnThisMac")}</span>
        </span>
      )}

      {survival &&
        (onReviewSurvival ? (
          <button
            type="button"
            data-testid={`book-survival-pill-${book.id}`}
            onClick={(e) => {
              e.stopPropagation();
              onReviewSurvival(book, survival, false);
            }}
            className={`inline-flex items-center gap-1 rounded-full bg-accent-tint border border-accent/35 hover:bg-accent-tint-hover text-accent-on-tint font-semibold cursor-pointer transition-colors max-w-full ${sizeClass}`}
          >
            <ShieldAlert size={iconSize} className="shrink-0" />
            <span className="truncate">{t("syncConflict.survival.pill")}</span>
          </button>
        ) : (
          <span
            data-testid={`book-survival-pill-${book.id}`}
            className={`inline-flex items-center gap-1 rounded-full bg-accent-tint border border-accent/35 text-accent-on-tint font-semibold max-w-full ${sizeClass}`}
          >
            <ShieldAlert size={iconSize} className="shrink-0" />
            <span className="truncate">{t("syncConflict.survival.pill")}</span>
          </span>
        ))}
    </div>
  );
}

interface BookActionsOverlayProps {
  contextMenu: BookMenuTarget | null;
  editBook: Book | null;
  deleteTarget: Book | null;
  activeCollectionId?: string;
  bookSyncStates?: ReadonlyMap<string, BookSyncStateView>;
  onCloseMenu: () => void;
  onEditBook: (book: Book | null) => void;
  onDeleteTarget: (book: Book | null) => void;
  onReviewSurvival?: (
    book: Book,
    survival: EntitySurvivalView,
    startInDeleteConfirm?: boolean,
  ) => void;
  onBooksChanged?: () => void;
}

export function BookActionsOverlay({
  contextMenu,
  editBook,
  deleteTarget,
  activeCollectionId,
  bookSyncStates,
  onCloseMenu,
  onEditBook,
  onDeleteTarget,
  onReviewSurvival,
  onBooksChanged,
}: BookActionsOverlayProps) {
  const menuSurvival = contextMenu
    ? (bookSyncStates?.get(contextMenu.book.id)?.survival ?? null)
    : null;

  return (
    <>
      {contextMenu && (
        <BookContextMenu
          x={contextMenu.x}
          y={contextMenu.y}
          bookId={contextMenu.book.id}
          bookStatus={contextMenu.book.status}
          bookProgress={contextMenu.book.progress}
          activeCollectionId={activeCollectionId}
          hasSurvival={Boolean(menuSurvival)}
          onClose={onCloseMenu}
          onOpenBook={() => {
            onCloseMenu();
            void openReaderWindow(contextMenu.book.id);
          }}
          onMarkFinished={async () => {
            await markFinished(contextMenu.book.id);
            onCloseMenu();
            onBooksChanged?.();
          }}
          onMarkReading={async () => {
            await updateBookStatus(contextMenu.book.id, "reading");
            onCloseMenu();
            onBooksChanged?.();
          }}
          onMarkUnread={async () => {
            await updateBookStatus(contextMenu.book.id, "unread");
            onCloseMenu();
            onBooksChanged?.();
          }}
          onEditInfo={() => {
            onEditBook(contextMenu.book);
            onCloseMenu();
          }}
          onReviewSurvival={
            menuSurvival && onReviewSurvival
              ? () => {
                  onReviewSurvival(contextMenu.book, menuSurvival, false);
                  onCloseMenu();
                }
              : undefined
          }
          onBookSurvivalRequired={
            onReviewSurvival
              ? () => {
                  const targetBook = contextMenu.book;
                  if (menuSurvival) {
                    onReviewSurvival(targetBook, menuSurvival, false);
                    return;
                  }
                  void getEntitySurvivals("book", [targetBook.id])
                    .then((rows) => {
                      const match = Array.isArray(rows)
                        ? rows.find((r) => r.entityId === targetBook.id)
                        : undefined;
                      if (match) {
                        onReviewSurvival(targetBook, match, false);
                      }
                    })
                    .catch(() => {});
                }
              : undefined
          }
          onDelete={() => {
            if (menuSurvival && onReviewSurvival) {
              onReviewSurvival(contextMenu.book, menuSurvival, true);
              onCloseMenu();
              return;
            }
            onDeleteTarget(contextMenu.book);
            onCloseMenu();
          }}
          onBooksChanged={onBooksChanged}
        />
      )}

      {editBook && (
        <EditMetadataModal
          bookId={editBook.id}
          currentTitle={editBook.title}
          currentAuthor={editBook.author}
          onClose={() => onEditBook(null)}
          onSaved={() => {
            onEditBook(null);
            onBooksChanged?.();
          }}
        />
      )}

      <DeleteBookModal
        book={deleteTarget}
        onClose={() => onDeleteTarget(null)}
        onConfirm={async (id, expectedDeleteToken) => {
          await deleteBook(id, expectedDeleteToken);
          onBooksChanged?.();
        }}
        onSurvivalRequired={
          onReviewSurvival
            ? (book, survival) => onReviewSurvival(book, survival, true)
            : undefined
        }
      />
    </>
  );
}

export function LoadMoreSentinel({
  loadMore,
  loadingMore,
}: {
  loadMore?: () => void;
  loadingMore?: boolean;
}) {
  const ref = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const el = ref.current;
    if (!el || !loadMore || typeof IntersectionObserver === "undefined") return;
    const observer = new IntersectionObserver(
      ([entry]) => {
        if (entry.isIntersecting) loadMore();
      },
      { rootMargin: "200px" },
    );
    observer.observe(el);
    return () => observer.disconnect();
  }, [loadMore]);

  return (
    <div ref={ref} className="flex justify-center py-4">
      {loadingMore && <Loader2 size={20} className="text-text-tertiary animate-spin" />}
    </div>
  );
}
