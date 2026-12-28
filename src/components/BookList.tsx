import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Check, Loader2, RefreshCw, ShieldAlert } from "lucide-react";
import type { Book } from "../hooks/useBooks";
import type { Collection } from "../hooks/useCollections";
import type { BookSyncStateView, EntitySurvivalView } from "../platform/sync";
import { openReaderWindow } from "../utils/openReaderWindow";
import BookCover from "./ui/BookCover";
import {
  BookActionsOverlay,
  LoadMoreSentinel,
  type BookMenuTarget,
} from "./BookViewSupport";

interface BookListProps {
  books: Book[];
  bookCollectionsMap?: Map<string, Collection[]>;
  bookSyncStates?: ReadonlyMap<string, BookSyncStateView>;
  coverVersions?: ReadonlyMap<string, number>;
  syncControlsEnabled?: boolean;
  retryingBookIds?: ReadonlySet<string>;
  hasMore?: boolean;
  loadMore?: () => void;
  loadingMore?: boolean;
  activeCollectionId?: string;
  onRetryBook?: (bookId: string) => void;
  onReviewSurvival?: (
    book: Book,
    survival: EntitySurvivalView,
    startInDeleteConfirm?: boolean,
  ) => void;
  onBooksChanged?: () => void;
}

export default function BookList({
  books,
  bookCollectionsMap,
  bookSyncStates,
  coverVersions,
  syncControlsEnabled = false,
  retryingBookIds,
  hasMore,
  loadMore,
  loadingMore,
  activeCollectionId,
  onRetryBook,
  onReviewSurvival,
  onBooksChanged,
}: BookListProps) {
  const { t } = useTranslation();
  const [contextMenu, setContextMenu] = useState<BookMenuTarget | null>(null);
  const [editBook, setEditBook] = useState<Book | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<Book | null>(null);

  const handleContextMenu = (e: React.MouseEvent, book: Book) => {
    e.preventDefault();
    setContextMenu({ x: e.clientX, y: e.clientY, book });
  };

  const availabilityStatusLabel = (state?: BookSyncStateView): string | null => {
    if (!state) return null;
    switch (state.bookAvailability) {
      case "downloading":
        return t("syncAvailability.pill.downloading");
      case "failed":
        return t("syncAvailability.pill.downloadFailed");
      case "offline":
        return t("syncAvailability.pill.offline");
      case "low_space":
        return t("syncAvailability.pill.lowSpace");
      case "disconnected":
        return t("syncAvailability.pill.notOnThisMac");
      default:
        return null;
    }
  };

  const availabilityDetailLine = (state?: BookSyncStateView): string | null => {
    if (!state) return null;
    switch (state.bookAvailability) {
      case "failed":
        return state.errorCode === "verification_failed"
          ? t("syncAvailability.list.verificationFailedLine")
          : t("syncAvailability.list.failedLine");
      case "downloading":
        return t("syncAvailability.list.downloadingLine");
      case "offline":
        return t("syncAvailability.list.offlineLine");
      case "low_space":
        return t("syncAvailability.list.lowSpaceLine");
      case "disconnected":
        return t("syncAvailability.list.disconnectedLine");
      default:
        return null;
    }
  };

  return (
    <>
      <div className="dawn-glass rounded-surface px-5 py-3.5 flex flex-col gap-1">
        {books.map((book) => {
          const isFinished = book.status === "finished";
          const collections = bookCollectionsMap?.get(book.id) ?? [];
          const syncState = bookSyncStates?.get(book.id);
          const survival = syncState?.survival ?? null;
          const statusSuffix = availabilityStatusLabel(syncState);
          const syncDetailLine = availabilityDetailLine(syncState);
          const isFailed = syncState?.bookAvailability === "failed";
          const isRetrying = retryingBookIds?.has(book.id) ?? false;
          const pct =
            book.status === "finished"
              ? 100
              : book.status === "reading"
                ? Math.max(0, Math.min(100, book.progress))
                : 0;
          const progressText = isFinished
            ? t("library.status.finished")
            : book.status === "reading"
              ? t("library.percentComplete", { progress: book.progress })
              : t("library.notStarted");

          return (
            <div
              key={book.id}
              role="button"
              tabIndex={0}
              onClick={() => openReaderWindow(book.id)}
              onKeyDown={(e) => {
                if (e.target !== e.currentTarget) return;
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  void openReaderWindow(book.id);
                }
              }}
              onContextMenu={(e) => handleContextMenu(e, book)}
              className="w-full min-h-[122px] px-3.5 py-3 rounded-[6px] border border-border-subtle flex items-center gap-[18px] text-left cursor-pointer transition-colors hover:bg-surface-chip focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-focus-ring"
            >
              <BookCover
                title={book.title}
                author={book.author}
                coverData={book.cover_data}
                coverPath={book.cover_path}
                coverVersion={coverVersions?.get(book.id)}
                shadow={false}
                className="w-[66px] h-[98px] shrink-0"
              >
                {isFinished ? (
                  <span className="absolute top-1.5 right-1.5 size-5 rounded-full bg-success flex items-center justify-center text-text-on-accent">
                    <Check size={11} strokeWidth={2.5} />
                  </span>
                ) : null}
              </BookCover>

              <div className="flex-1 min-w-0 self-stretch flex flex-col justify-between py-0.5">
                <div className="flex flex-col gap-[3px]">
                  <div className="flex items-center justify-between gap-3">
                    <div className="flex items-center gap-2.5 min-w-0 flex-1 flex-wrap">
                      <h3 className="text-[16px] font-semibold text-text-primary tracking-[-0.25px] truncate">
                        {book.title}
                      </h3>
                      {collections.map((c) => (
                        <span
                          key={c.id}
                          className="inline-flex items-center px-[9px] py-[2px] rounded-full bg-surface-chip border border-border-subtle text-[11px] font-medium text-text-secondary shrink-0 max-w-[160px] truncate"
                        >
                          {c.name}
                        </span>
                      ))}
                      {survival && onReviewSurvival && (
                        <button
                          type="button"
                          data-testid={`book-list-survival-pill-${book.id}`}
                          onClick={(e) => {
                            e.stopPropagation();
                            onReviewSurvival(book, survival, false);
                          }}
                          className="inline-flex items-center gap-1 px-2.5 py-0.5 rounded-full bg-accent-tint border border-accent/35 hover:bg-accent-tint-hover text-[11px] font-semibold text-accent-on-tint shrink-0 cursor-pointer transition-colors"
                        >
                          <ShieldAlert size={11.5} />
                          <span>{t("syncConflict.survival.pill")}</span>
                        </button>
                      )}
                    </div>

                    <div className="flex items-center gap-2.5 shrink-0">
                      {isFailed && syncControlsEnabled && onRetryBook && (
                        <button
                          type="button"
                          disabled={isRetrying}
                          data-testid={`book-list-retry-btn-${book.id}`}
                          onClick={(e) => {
                            e.stopPropagation();
                            onRetryBook(book.id);
                          }}
                          className="h-7 px-3 rounded-control bg-warning-tint border border-warning/35 hover:bg-warning/20 text-[12px] font-semibold text-warning inline-flex items-center gap-1.5 cursor-pointer transition-colors disabled:opacity-60"
                        >
                          {isRetrying ? (
                            <Loader2 size={12} className="animate-spin" />
                          ) : (
                            <RefreshCw size={12} />
                          )}
                          <span>{t("syncAvailability.action.retryDownload")}</span>
                        </button>
                      )}
                      {book.pages != null && book.pages > 0 && (
                        <span className="font-mono text-[11.5px] text-text-tertiary shrink-0">
                          {t("library.pages", { count: book.pages })}
                        </span>
                      )}
                    </div>
                  </div>

                  <p className="text-[13px] text-text-secondary truncate">{book.author}</p>
                  {syncDetailLine ? (
                    <p
                      className={`text-[12.5px] truncate ${
                        isFailed || syncState?.bookAvailability === "low_space"
                          ? "text-warning"
                          : "text-text-tertiary"
                      }`}
                    >
                      {syncDetailLine}
                    </p>
                  ) : (
                    book.description && (
                      <p className="text-[12.5px] text-text-tertiary truncate">
                        {book.description}
                      </p>
                    )
                  )}
                </div>

                <div className="flex items-center gap-3 w-full max-w-[520px] pt-2">
                  <div className="w-[260px] max-w-[55%] h-[5px] rounded-[3px] bg-track overflow-hidden shrink-0">
                    <div
                      className={`h-full rounded-[3px] transition-[width] duration-200 ${
                        isFinished ? "bg-success" : "bg-progress"
                      }`}
                      style={{ width: `${pct}%` }}
                    />
                  </div>
                  <span
                    className={`font-mono text-[11.5px] truncate ${
                      isFailed || syncState?.bookAvailability === "low_space"
                        ? "text-warning"
                        : isFinished
                          ? "text-success"
                          : "text-text-secondary"
                    }`}
                  >
                    {statusSuffix ? `${progressText} · ${statusSuffix}` : progressText}
                  </span>
                </div>
              </div>
            </div>
          );
        })}
      </div>

      <BookActionsOverlay
        contextMenu={contextMenu}
        editBook={editBook}
        deleteTarget={deleteTarget}
        activeCollectionId={activeCollectionId}
        bookSyncStates={bookSyncStates}
        onCloseMenu={() => setContextMenu(null)}
        onEditBook={setEditBook}
        onDeleteTarget={setDeleteTarget}
        onReviewSurvival={onReviewSurvival}
        onBooksChanged={onBooksChanged}
      />

      {hasMore && <LoadMoreSentinel loadMore={loadMore} loadingMore={loadingMore} />}
    </>
  );
}
