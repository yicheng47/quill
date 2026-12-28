import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { AlertCircle } from "lucide-react";
import type { Book } from "../hooks/useBooks";
import {
  extractSyncErrorCode,
  getBookDeleteState,
  type EntitySurvivalView,
} from "../platform/sync";

interface DeleteBookModalProps {
  book: Book | null;
  onClose: () => void;
  onConfirm: (id: string, expectedDeleteToken?: string | null) => Promise<void>;
  onSurvivalRequired?: (book: Book, survival: EntitySurvivalView) => void;
}

export default function DeleteBookModal({
  book,
  onClose,
  onConfirm,
  onSurvivalRequired,
}: DeleteBookModalProps) {
  const { t } = useTranslation();
  const [deleting, setDeleting] = useState(false);
  const [loadingState, setLoadingState] = useState(false);
  const [loadError, setLoadError] = useState(false);
  const [expectedDeleteToken, setExpectedDeleteToken] = useState<string | null>(null);
  const [staleNotice, setStaleNotice] = useState(false);
  const [reloadSeq, setReloadSeq] = useState(0);
  const cancelRef = useRef<HTMLButtonElement>(null);

  const bookRef = useRef<Book | null>(book);
  bookRef.current = book;
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const onSurvivalRequiredRef = useRef(onSurvivalRequired);
  onSurvivalRequiredRef.current = onSurvivalRequired;

  const bookId = book?.id ?? null;

  // Fetch and pin the causal delete token once per modal open / bookId (never
  // resetting on parent rerenders that allocate fresh inline callbacks).
  useEffect(() => {
    if (!bookId) {
      setExpectedDeleteToken(null);
      setLoadingState(false);
      setLoadError(false);
      setStaleNotice(false);
      return;
    }
    let cancelled = false;
    setExpectedDeleteToken(null);
    setLoadingState(true);
    setLoadError(false);
    setStaleNotice(false);
    cancelRef.current?.focus();

    void getBookDeleteState(bookId)
      .then((state) => {
        if (cancelled) return;
        if (state === null) {
          onCloseRef.current();
          return;
        }
        if (state && typeof state === "object") {
          if (state.survival && onSurvivalRequiredRef.current && bookRef.current) {
            onCloseRef.current();
            onSurvivalRequiredRef.current(bookRef.current, state.survival);
            return;
          }
          if (typeof state.deleteStateToken === "string" && state.deleteStateToken.length > 0) {
            setExpectedDeleteToken(state.deleteStateToken);
            setLoadingState(false);
            return;
          }
        }
        setExpectedDeleteToken(null);
        setLoadError(true);
        setLoadingState(false);
      })
      .catch(() => {
        if (cancelled) return;
        setExpectedDeleteToken(null);
        setLoadError(true);
        setLoadingState(false);
      });

    return () => {
      cancelled = true;
    };
  }, [bookId, reloadSeq]);

  useEffect(() => {
    if (!bookId) return;
    const handleKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        onCloseRef.current();
      }
    };
    document.addEventListener("keydown", handleKey);
    return () => {
      document.removeEventListener("keydown", handleKey);
    };
  }, [bookId]);

  if (!book) return null;

  const canConfirm = !deleting && !loadingState && !loadError && Boolean(expectedDeleteToken);

  const handleConfirm = async () => {
    if (!canConfirm || !expectedDeleteToken) return;
    setDeleting(true);
    setStaleNotice(false);
    setLoadError(false);
    try {
      await onConfirm(book.id, expectedDeleteToken);
      onCloseRef.current();
    } catch (err) {
      const code = extractSyncErrorCode(err);
      if (code === "survival_review_required" || code === "delete_stale") {
        try {
          const fresh = await getBookDeleteState(book.id);
          if (fresh === null) {
            onCloseRef.current();
            return;
          }
          if (fresh?.survival && onSurvivalRequiredRef.current) {
            onCloseRef.current();
            onSurvivalRequiredRef.current(book, fresh.survival);
            return;
          }
          if (fresh?.deleteStateToken) {
            setExpectedDeleteToken(fresh.deleteStateToken);
            setStaleNotice(true);
            return;
          }
          setExpectedDeleteToken(null);
          setLoadError(true);
        } catch {
          setExpectedDeleteToken(null);
          setLoadError(true);
        }
        return;
      }
      console.error("Failed to delete book:", err);
    } finally {
      setDeleting(false);
    }
  };

  return (
    <div
      className="fixed inset-0 z-50 bg-scrim backdrop-blur-[6px] flex items-center justify-center p-4"
      onClick={(e) => {
        if (e.target === e.currentTarget) onCloseRef.current();
      }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="delete-book-title"
        className="w-full max-w-[400px] p-5 rounded-surface bg-surface-solid border border-border-subtle shadow-menu flex flex-col gap-3"
      >
        <h3
          id="delete-book-title"
          className="text-[16px] font-semibold text-text-primary tracking-[-0.3px]"
        >
          {t("deleteBookModal.title", { title: book.title })}
        </h3>
        <p className="text-[12.5px] text-text-secondary leading-[1.45]">
          {t("deleteBookModal.body")}
        </p>
        {staleNotice && (
          <div
            role="alert"
            className="rounded-[8px] px-3 py-2 bg-warning-tint border border-warning/35 flex items-start gap-2 text-[12px] text-warning"
          >
            <AlertCircle size={14} className="shrink-0 mt-0.5" />
            <span>{t("syncConflict.survival.staleNotice")}</span>
          </div>
        )}
        {loadError && (
          <div
            role="alert"
            className="rounded-[8px] px-3 py-2 bg-danger-tint border border-danger/35 flex items-start justify-between gap-2 text-[12px] text-danger"
          >
            <div className="flex items-start gap-2 min-w-0">
              <AlertCircle size={14} className="shrink-0 mt-0.5" />
              <span>{t("deleteBookModal.loadFailed")}</span>
            </div>
            <button
              type="button"
              onClick={() => setReloadSeq((n) => n + 1)}
              className="shrink-0 px-2 py-0.5 rounded-control bg-surface-solid border border-border-default text-[11.5px] font-semibold text-text-primary hover:bg-surface-hover cursor-pointer"
            >
              {t("settings.librarySync.actions.retry")}
            </button>
          </div>
        )}
        <div className="flex items-center justify-end gap-2 mt-1">
          <button
            ref={cancelRef}
            type="button"
            onClick={() => onCloseRef.current()}
            className="px-[13px] py-[7px] rounded-control bg-surface-chip border border-accent text-[13px] font-medium text-text-primary hover:bg-surface-inset cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-focus-ring"
          >
            {t("common.cancel")}
          </button>
          <button
            type="button"
            disabled={!canConfirm}
            onClick={handleConfirm}
            className="px-3.5 py-[7px] rounded-control bg-danger hover:bg-danger-hover text-text-on-accent text-[13px] font-semibold cursor-pointer transition-colors disabled:opacity-50"
          >
            {t("deleteBookModal.confirm")}
          </button>
        </div>
      </div>
    </div>
  );
}
