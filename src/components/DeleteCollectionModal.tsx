import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { AlertCircle, FolderX } from "lucide-react";
import type { Collection } from "../hooks/useCollections";
import { extractSyncErrorCode } from "../platform/sync";

interface DeleteCollectionModalProps {
  collection: Collection | null;
  onClose: () => void;
  onConfirm: (id: string) => Promise<void>;
}

export default function DeleteCollectionModal({
  collection,
  onClose,
  onConfirm,
}: DeleteCollectionModalProps) {
  const { t } = useTranslation();
  const [deleting, setDeleting] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const collectionId = collection?.id ?? null;

  useEffect(() => {
    if (!collectionId) {
      setErrorMsg(null);
      return;
    }
    setErrorMsg(null);
    cancelRef.current?.focus();
    const handleKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        onCloseRef.current();
      }
    };
    document.addEventListener("keydown", handleKey);
    return () => document.removeEventListener("keydown", handleKey);
  }, [collectionId]);

  if (!collection) return null;

  const handleConfirm = async () => {
    if (deleting) return;
    setDeleting(true);
    setErrorMsg(null);
    try {
      await onConfirm(collection.id);
      onCloseRef.current();
    } catch (err) {
      if (extractSyncErrorCode(err) === "book_survival_review_required") {
        setErrorMsg(t("syncConflict.survival.bookReviewRequiredFirst"));
        return;
      }
      console.error("Failed to delete collection:", err);
    } finally {
      setDeleting(false);
    }
  };

  return (
    <div
      className="fixed inset-0 z-50 bg-scrim backdrop-blur-[6px] flex items-center justify-center p-4"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="delete-collection-title"
        className="w-full max-w-[460px] p-[22px] rounded-surface bg-surface-solid border border-border-subtle shadow-menu flex flex-col gap-3.5"
      >
        <div className="flex items-center gap-2.5">
          <div className="size-8 rounded-[10px] bg-danger-tint flex items-center justify-center text-danger shrink-0">
            <FolderX size={15} />
          </div>
          <h3
            id="delete-collection-title"
            className="text-[16px] font-semibold text-text-primary tracking-[-0.3px] truncate"
          >
            {t("collections.deleteTitle", { name: collection.name })}
          </h3>
        </div>

        <p className="text-[13px] text-text-secondary leading-[1.5]">
          {t("collections.deleteBody", { count: collection.book_count })}
        </p>

        {errorMsg && (
          <div
            role="alert"
            className="rounded-[8px] px-3 py-2 bg-warning-tint border border-warning/35 flex items-start gap-2 text-[12px] text-warning"
          >
            <AlertCircle size={14} className="shrink-0 mt-0.5" />
            <span>{errorMsg}</span>
          </div>
        )}

        <div className="flex items-center justify-end gap-2">
          <button
            ref={cancelRef}
            type="button"
            onClick={onClose}
            className="px-[15px] py-2 rounded-control bg-surface-chip border border-accent text-[13px] font-medium text-text-primary hover:bg-surface-inset cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-focus-ring"
          >
            {t("common.cancel")}
          </button>
          <button
            type="button"
            disabled={deleting}
            onClick={handleConfirm}
            className="px-4 py-2 rounded-control bg-danger hover:bg-danger-hover text-text-on-accent text-[13px] font-semibold cursor-pointer transition-colors disabled:opacity-50"
          >
            {t("collections.deleteConfirm")}
          </button>
        </div>
      </div>
    </div>
  );
}
