import { memo, useState } from "react";
import type { Book } from "../hooks/useBooks";
import type { BookSyncStateView, EntitySurvivalView } from "../platform/sync";
import { openReaderWindow } from "../utils/openReaderWindow";
import BookCover from "./ui/BookCover";
import { DoneBadge, PercentBadge } from "./ui/Badge";
import {
  BookActionsOverlay,
  BookSyncBadges,
  LoadMoreSentinel,
  type BookMenuTarget,
} from "./BookViewSupport";

interface BookGridProps {
  books: Book[];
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

function BookGrid({
  books,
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
}: BookGridProps) {
  const [contextMenu, setContextMenu] = useState<BookMenuTarget | null>(null);
  const [editBook, setEditBook] = useState<Book | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<Book | null>(null);

  const handleContextMenu = (e: React.MouseEvent, book: Book) => {
    e.preventDefault();
    setContextMenu({ x: e.clientX, y: e.clientY, book });
  };

  return (
    <>
      <div className="grid grid-cols-[repeat(auto-fill,minmax(185px,1fr))] gap-7 pt-2">
        {books.map((book) => {
          const syncState = bookSyncStates?.get(book.id);
          return (
            <div
              key={book.id}
              onContextMenu={(e) => handleContextMenu(e, book)}
              className="flex flex-col gap-2 min-w-0"
            >
              <button
                type="button"
                onClick={() => openReaderWindow(book.id)}
                className="text-left cursor-pointer group flex flex-col gap-2.5 focus-visible:outline-none"
              >
                <BookCover
                  title={book.title}
                  author={book.author}
                  coverData={book.cover_data}
                  coverPath={book.cover_path}
                  coverVersion={coverVersions?.get(book.id)}
                  className="w-full aspect-[3/4] transition-shadow duration-200 group-hover:shadow-[var(--shadow-cover-hover)] group-focus-visible:ring-[3px] group-focus-visible:ring-focus-ring"
                >
                  <div className="absolute inset-0 p-2.5 flex items-end justify-end pointer-events-none">
                    {book.status === "finished" ? (
                      <DoneBadge />
                    ) : book.status === "reading" ? (
                      <PercentBadge percent={book.progress} />
                    ) : null}
                  </div>
                </BookCover>

                <div className="flex flex-col gap-0.5 min-w-0">
                  <h3 className="text-[14px] font-medium text-text-primary leading-snug truncate">
                    {book.title}
                  </h3>
                  <p className="text-[12.5px] text-text-tertiary leading-snug truncate">
                    {book.author}
                  </p>
                </div>
              </button>

              <BookSyncBadges
                book={book}
                syncState={syncState}
                syncControlsEnabled={syncControlsEnabled}
                retrying={retryingBookIds?.has(book.id) ?? false}
                onRetryBook={onRetryBook}
                onReviewSurvival={onReviewSurvival}
              />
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

export default memo(BookGrid);
