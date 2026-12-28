import { useState, useEffect, useCallback, useRef } from "react";
import { invoke, openFileDialog } from "../platform";

export interface Book {
  id: string;
  title: string;
  author: string;
  description: string | null;
  cover_path: string | null;
  file_path: string;
  format: "epub" | "pdf";
  genre: string | null;
  pages: number | null;
  status: "reading" | "finished" | "unread";
  progress: number;
  current_cfi: string | null;
  created_at: number;
  updated_at: number;
  available: boolean;
  cover_data: string | null;
}

interface BookPage {
  books: Book[];
  next_cursor: string | null;
  total: number;
}

const DEFAULT_PAGE_SIZE = 20;

export function useBooks(filter?: string, search?: string, collectionId?: string) {
  const [books, setBooks] = useState<Book[]>([]);
  const [total, setTotal] = useState(0);
  const [loading, setLoading] = useState(true);
  const [loadingMore, setLoadingMore] = useState(false);
  const [cursor, setCursor] = useState<string | null>(null);
  const [hasMore, setHasMore] = useState(false);
  const booksLengthRef = useRef(0);
  const listReqSeqRef = useRef(0);
  const orderSeqRef = useRef(0);
  const patchedByIdRef = useRef<Map<string, { order: number; partial: Partial<Book> }>>(new Map());

  useEffect(() => {
    booksLengthRef.current = books.length;
  }, [books.length]);

  const runRefresh = useCallback(async (showLoading: boolean) => {
    const reqSeq = ++listReqSeqRef.current;
    const snapshotOrder = ++orderSeqRef.current;
    if (showLoading) setLoading(true);
    try {
      const page = await invoke<BookPage>("list_books", {
        filter: filter || null,
        search: search || null,
        collectionId: collectionId || null,
        cursor: null,
        limit: showLoading ? null : Math.max(booksLengthRef.current, DEFAULT_PAGE_SIZE),
      });
      if (reqSeq !== listReqSeqRef.current) return;
      setBooks(
        page.books.map((b) => {
          const patch = patchedByIdRef.current.get(b.id);
          if (patch && patch.order > snapshotOrder) {
            return { ...b, ...patch.partial };
          }
          if (patch && patch.order <= snapshotOrder) {
            patchedByIdRef.current.delete(b.id);
          }
          return b;
        }),
      );
      setTotal(page.total);
      setCursor(page.next_cursor);
      setHasMore(page.next_cursor !== null);
    } catch (err) {
      if (reqSeq === listReqSeqRef.current) {
        console.error("Failed to load books:", err);
      }
    } finally {
      if (reqSeq === listReqSeqRef.current) {
        setLoading(false);
      }
    }
  }, [filter, search, collectionId]);

  const refresh = useCallback(() => runRefresh(true), [runRefresh]);
  const refreshSilently = useCallback(() => runRefresh(false), [runRefresh]);
  const patchBook = useCallback((id: string, partial: Partial<Book>) => {
    const order = ++orderSeqRef.current;
    const existing = patchedByIdRef.current.get(id);
    patchedByIdRef.current.set(id, {
      order,
      partial: existing ? { ...existing.partial, ...partial } : partial,
    });
    setBooks((prev) => prev.map((book) => book.id === id ? { ...book, ...partial } : book));
  }, []);

  const loadMore = useCallback(async () => {
    if (!cursor || loadingMore) return;
    setLoadingMore(true);
    try {
      const page = await invoke<BookPage>("list_books", {
        filter: filter || null,
        search: search || null,
        collectionId: collectionId || null,
        cursor,
        limit: null,
      });
      setBooks((prev) => [...prev, ...page.books]);
      setCursor(page.next_cursor);
      setHasMore(page.next_cursor !== null);
    } catch (err) {
      console.error("Failed to load more books:", err);
    } finally {
      setLoadingMore(false);
    }
  }, [cursor, filter, search, collectionId, loadingMore]);

  useEffect(() => {
    refresh();
  }, [refresh]);

  return { books, total, loading, loadingMore, hasMore, loadMore, refresh, refreshSilently, patchBook };
}

async function pickFile(): Promise<string | null> {
  return openFileDialog({
    multiple: false,
    filters: [{ name: "Books", extensions: ["epub", "pdf"] }],
  });
}

async function importFile(filePath: string): Promise<Book> {
  return invoke<Book>("import_book", { filePath });
}

export const importBookDialog = { pickFile, importFile };

export async function getBook(id: string): Promise<Book> {
  return invoke<Book>("get_book", { id });
}

export async function deleteBook(
  id: string,
  expectedDeleteToken?: string | null,
): Promise<void> {
  return expectedDeleteToken
    ? invoke("delete_book", { id, expectedDeleteToken })
    : invoke("delete_book", { id });
}

export async function updateReadingProgress(
  id: string,
  progress: number,
  cfi?: string,
  initialLayout = false,
  sessionId?: string | null,
): Promise<void> {
  return invoke("update_reading_progress", {
    id,
    progress,
    cfi: cfi || null,
    initialLayout,
    sessionId: sessionId ?? null,
  });
}

export async function markFinished(id: string): Promise<void> {
  return invoke("mark_finished", { id });
}

export async function updateBookStatus(id: string, status: "reading" | "finished" | "unread"): Promise<void> {
  return invoke("update_book_status", { id, status });
}

export async function updateBookMetadata(
  id: string,
  title: string,
  author: string
): Promise<void> {
  return invoke("update_book_metadata", { id, title, author });
}
