import { useEffect, useId, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { AlertCircle, Check, Loader2, ShieldAlert, Trash2 } from "lucide-react";
import type { Book } from "../hooks/useBooks";
import {
  deleteSurvivedEntity,
  extractSyncErrorCode,
  keepSurvivedEntity,
  type EntitySurvivalView,
  type SurvivalEntityKind,
} from "../platform/sync";
import BookCover from "./ui/BookCover";

function formatSurvivalReason(
  survival: EntitySurvivalView,
  t: ReturnType<typeof useTranslation>["t"],
): string {
  const hasDescendant = (kind: string) =>
    survival.causes.some((c) => c.kind === "surviving_descendant" && c.descendantKind === kind);
  const hasField = (field: string) =>
    survival.causes.some((c) => c.kind === "concurrent_field_edit" && c.field === field);

  if (survival.entityKind === "book") {
    if (hasDescendant("highlight")) {
      return t("syncConflict.survival.reasonBookHighlight");
    }
    if (hasDescendant("bookmark")) {
      return t("syncConflict.survival.reasonBookBookmark");
    }
    if (hasDescendant("vocab_word")) {
      return t("syncConflict.survival.reasonBookWord");
    }
    if (hasDescendant("chat")) {
      return t("syncConflict.survival.reasonBookChat");
    }
    if (hasField("reading_state")) {
      return t("syncConflict.survival.reasonBookProgress");
    }
    return t("syncConflict.survival.reasonBookGeneric");
  }
  if (survival.entityKind === "highlight") {
    if (hasField("note")) return t("syncConflict.survival.reasonHighlightNote");
    if (hasField("color")) return t("syncConflict.survival.reasonHighlightColor");
    return t("syncConflict.survival.reasonHighlightGeneric");
  }
  if (survival.entityKind === "bookmark") {
    return t("syncConflict.survival.reasonBookmarkGeneric");
  }
  if (survival.entityKind === "vocab_word") {
    return t("syncConflict.survival.reasonWordGeneric");
  }
  if (survival.entityKind === "collection") {
    return t("syncConflict.survival.reasonCollectionGeneric");
  }
  if (survival.entityKind === "chat") {
    return t("syncConflict.survival.reasonChatGeneric");
  }
  return t("syncConflict.survival.reasonGeneric");
}

function buildConsequenceParts(
  survival: EntitySurvivalView,
  t: ReturnType<typeof useTranslation>["t"],
): string[] {
  const parts: string[] = [];
  if (survival.highlightCount > 0) {
    parts.push(t("syncConflict.survival.countHighlights", { count: survival.highlightCount }));
  }
  if (survival.bookmarkCount > 0) {
    parts.push(t("syncConflict.survival.countBookmarks", { count: survival.bookmarkCount }));
  }
  if (survival.vocabCount > 0) {
    parts.push(t("syncConflict.survival.countWords", { count: survival.vocabCount }));
  }
  if (survival.chatCount > 0) {
    parts.push(
      survival.entityKind === "chat"
        ? t("syncConflict.survival.countMessages", { count: survival.chatCount })
        : t("syncConflict.survival.countChats", { count: survival.chatCount }),
    );
  }
  if (survival.collectionMembershipCount > 0) {
    parts.push(
      t("syncConflict.survival.countCollectionLinks", {
        count: survival.collectionMembershipCount,
      }),
    );
  }
  return parts;
}

interface EntitySurvivalBannerProps {
  survival: EntitySurvivalView;
  itemLabel: string;
  onUpdated: (outcome: "kept" | "deleted") => void;
  onBookSurvivalRequired?: () => void;
  compact?: boolean;
}

export function EntitySurvivalBanner({
  survival,
  itemLabel,
  onUpdated,
  onBookSurvivalRequired,
  compact = false,
}: EntitySurvivalBannerProps) {
  const { t } = useTranslation();
  const [currentSurvival, setCurrentSurvival] = useState<EntitySurvivalView>(survival);
  const [pinnedDeleteSurvival, setPinnedDeleteSurvival] = useState<EntitySurvivalView | null>(null);
  const [confirmingDelete, setConfirmingDelete] = useState(false);
  const [staleMsg, setStaleMsg] = useState(false);
  const [bookReviewRequiredMsg, setBookReviewRequiredMsg] = useState(false);
  const [busy, setBusy] = useState<"keep" | "delete" | null>(null);
  const lastPropTokenRef = useRef<string>(survival.stateToken);

  useEffect(() => {
    if (survival.stateToken === lastPropTokenRef.current) return;
    lastPropTokenRef.current = survival.stateToken;
    if (confirmingDelete && pinnedDeleteSurvival) {
      if (survival.stateToken !== pinnedDeleteSurvival.stateToken) {
        // Underlying item or descendants changed mid-confirmation: invalidate
        // confirmation and require a fresh decision on the updated state.
        setCurrentSurvival(survival);
        setConfirmingDelete(false);
        setPinnedDeleteSurvival(null);
        setStaleMsg(true);
      }
      return;
    }
    setCurrentSurvival(survival);
  }, [survival, confirmingDelete, pinnedDeleteSurvival]);

  const kind = currentSurvival.entityKind as SurvivalEntityKind;
  const keepLabelKey = `syncConflict.survival.keep.${kind}`;
  const deleteTitleKey = `syncConflict.survival.deleteTitle.${kind}`;
  const deleteActionKey = `syncConflict.survival.deleteAction.${kind}`;

  const handleKeep = async () => {
    if (busy) return;
    setBusy("keep");
    setStaleMsg(false);
    try {
      const res = await keepSurvivedEntity({
        entityKind: kind,
        entityId: currentSurvival.entityId,
        shownDeletionTokens: currentSurvival.deletionVersionTokens,
        expectedStateToken: currentSurvival.stateToken,
      });
      if (res.status === "stale") {
        if (res.survival) setCurrentSurvival(res.survival);
        setStaleMsg(true);
        return;
      }
      onUpdated("kept");
    } finally {
      setBusy(null);
    }
  };

  const handleDelete = async () => {
    if (busy) return;
    const snapshot = pinnedDeleteSurvival ?? currentSurvival;
    setBusy("delete");
    setStaleMsg(false);
    setBookReviewRequiredMsg(false);
    try {
      const res = await deleteSurvivedEntity({
        entityKind: kind,
        entityId: snapshot.entityId,
        expectedStateToken: snapshot.stateToken,
      });
      if (res.status === "stale") {
        if (res.survival) setCurrentSurvival(res.survival);
        setStaleMsg(true);
        setConfirmingDelete(false);
        setPinnedDeleteSurvival(null);
        return;
      }
      setConfirmingDelete(false);
      setPinnedDeleteSurvival(null);
      onUpdated("deleted");
    } catch (err) {
      if (extractSyncErrorCode(err) === "book_survival_review_required") {
        setBookReviewRequiredMsg(true);
        setConfirmingDelete(false);
        setPinnedDeleteSurvival(null);
        onBookSurvivalRequired?.();
        return;
      }
      console.error("Failed to delete survived entity:", err);
    } finally {
      setBusy(null);
    }
  };

  const consequenceParts = buildConsequenceParts(currentSurvival, t);

  return (
    <div
      data-testid={`entity-survival-banner-${kind}`}
      onClick={(e) => e.stopPropagation()}
      className={`rounded-[10px] border border-accent/35 bg-accent-tint/40 ${
        compact ? "p-2.5" : "p-3"
      } flex flex-col gap-2`}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="inline-flex items-center gap-1.5 px-2 py-0.5 rounded-full bg-accent-tint text-accent-on-tint text-[11px] font-semibold">
          <ShieldAlert size={11.5} className="shrink-0" />
          <span>{t("syncConflict.survival.pill")}</span>
        </span>
      </div>

      <p className="text-[12px] leading-[1.45] text-text-secondary">
        {formatSurvivalReason(currentSurvival, t)}
      </p>

      {staleMsg && (
        <div
          role="alert"
          className="rounded-[8px] px-2.5 py-1.5 bg-warning-tint border border-warning/30 flex items-start gap-1.5 text-[11.5px] text-warning"
        >
          <AlertCircle size={13} className="shrink-0 mt-0.5" />
          <span>{t("syncConflict.survival.staleNotice")}</span>
        </div>
      )}

      {bookReviewRequiredMsg && (
        <div
          role="alert"
          className="rounded-[8px] px-2.5 py-1.5 bg-warning-tint border border-warning/30 flex items-start gap-1.5 text-[11.5px] text-warning"
        >
          <AlertCircle size={13} className="shrink-0 mt-0.5" />
          <span>{t("syncConflict.survival.bookReviewRequiredFirst")}</span>
        </div>
      )}

      {confirmingDelete ? (
        <div
          role="group"
          aria-label={t(deleteTitleKey, { defaultValue: t("syncConflict.survival.deleteTitle.generic") })}
          className="rounded-[8px] p-2.5 bg-surface-solid border border-danger/35 flex flex-col gap-2"
        >
          <p className="text-[12.5px] font-semibold text-text-primary">
            {t(deleteTitleKey, { defaultValue: t("syncConflict.survival.deleteTitle.generic") })}
          </p>
          <p className="text-[12px] text-text-secondary leading-snug break-words">
            {t("syncConflict.survival.deleteItemDetail", { item: itemLabel })}
            {consequenceParts.length > 0
              ? ` ${t("syncConflict.survival.deleteConsequences", {
                  items: consequenceParts.join(", "),
                })}`
              : ""}
          </p>
          <div className="flex items-center justify-end gap-2">
            <button
              type="button"
              onClick={() => {
                setConfirmingDelete(false);
                setPinnedDeleteSurvival(null);
              }}
              className="h-7 px-3 rounded-control bg-surface-chip border border-border-default hover:bg-surface-hover text-[12px] font-medium text-text-primary cursor-pointer"
            >
              {t("common.cancel")}
            </button>
            <button
              type="button"
              disabled={busy !== null}
              onClick={() => void handleDelete()}
              className="h-7 px-3 rounded-control bg-danger hover:bg-danger-hover text-text-on-accent text-[12px] font-semibold inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-60"
            >
              {busy === "delete" ? (
                <Loader2 size={12} className="animate-spin" />
              ) : (
                <Trash2 size={12} />
              )}
              <span>
                {t(deleteActionKey, { defaultValue: t("common.delete") })}
              </span>
            </button>
          </div>
        </div>
      ) : (
        <div className="flex flex-wrap items-center justify-end gap-2">
          <button
            type="button"
            disabled={busy !== null}
            onClick={() => {
              setStaleMsg(false);
              setPinnedDeleteSurvival(currentSurvival);
              setConfirmingDelete(true);
            }}
            className="h-7 px-3 rounded-control bg-surface-solid border border-border-default hover:border-danger/45 hover:text-danger text-[12px] font-medium text-text-primary cursor-pointer transition-colors"
          >
            {t("syncConflict.survival.deleteEllipsis")}
          </button>
          <button
            type="button"
            disabled={busy !== null}
            onClick={() => void handleKeep()}
            className="h-7 px-3 rounded-control bg-accent hover:bg-accent-hover text-text-on-accent text-[12px] font-semibold inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-60 transition-colors"
          >
            {busy === "keep" ? <Loader2 size={12} className="animate-spin" /> : <Check size={12} />}
            <span>{t(keepLabelKey, { defaultValue: t("syncConflict.survival.keep.generic") })}</span>
          </button>
        </div>
      )}
    </div>
  );
}

interface BookSurvivalReviewModalProps {
  open: boolean;
  book: Book | null;
  survival: EntitySurvivalView | null;
  startInDeleteConfirm?: boolean;
  onClose: () => void;
  onResolved: () => void;
}

export function BookSurvivalReviewModal({
  open,
  book,
  survival,
  startInDeleteConfirm = false,
  onClose,
  onResolved,
}: BookSurvivalReviewModalProps) {
  const { t } = useTranslation();
  const titleId = useId();
  const primaryBtnRef = useRef<HTMLButtonElement>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);
  const wasOpenRef = useRef(false);
  const lastPropTokenRef = useRef<string | null>(null);
  const [currentSurvival, setCurrentSurvival] = useState<EntitySurvivalView | null>(survival);
  const [pinnedDeleteSurvival, setPinnedDeleteSurvival] = useState<EntitySurvivalView | null>(
    startInDeleteConfirm ? survival : null,
  );
  const [confirmingDelete, setConfirmingDelete] = useState(startInDeleteConfirm);
  const [staleNotice, setStaleNotice] = useState(false);
  const [busy, setBusy] = useState<"keep" | "delete" | null>(null);

  useEffect(() => {
    if (!open) {
      wasOpenRef.current = false;
      lastPropTokenRef.current = null;
      setPinnedDeleteSurvival(null);
      return;
    }
    if (!wasOpenRef.current) {
      wasOpenRef.current = true;
      lastPropTokenRef.current = survival?.stateToken ?? null;
      previousFocusRef.current = document.activeElement as HTMLElement | null;
      setCurrentSurvival(survival);
      setConfirmingDelete(startInDeleteConfirm);
      setPinnedDeleteSurvival(startInDeleteConfirm ? survival : null);
      setStaleNotice(false);
      const raf = window.requestAnimationFrame(() => {
        primaryBtnRef.current?.focus();
      });
      return () => {
        window.cancelAnimationFrame(raf);
      };
    }
    // Already open: react ONLY when the survival prop itself changes to a new
    // stateToken (never overwrite a fresher stateToken returned by a stale response).
    if (survival && survival.stateToken !== lastPropTokenRef.current) {
      lastPropTokenRef.current = survival.stateToken;
      setCurrentSurvival(survival);
      setConfirmingDelete(false);
      setPinnedDeleteSurvival(null);
      setStaleNotice(true);
    }
  }, [open, survival, startInDeleteConfirm]);

  useEffect(() => {
    if (!open) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("keydown", onKeyDown);
      previousFocusRef.current?.focus?.();
    };
  }, [open, onClose]);

  if (!open || !book || !currentSurvival) return null;

  const consequenceParts = buildConsequenceParts(currentSurvival, t);

  const handleKeepBook = async () => {
    if (busy) return;
    setBusy("keep");
    setStaleNotice(false);
    try {
      const res = await keepSurvivedEntity({
        entityKind: "book",
        entityId: book.id,
        shownDeletionTokens: currentSurvival.deletionVersionTokens,
        expectedStateToken: currentSurvival.stateToken,
      });
      if (res.status === "stale") {
        if (res.survival) setCurrentSurvival(res.survival);
        setStaleNotice(true);
        return;
      }
      onResolved();
      onClose();
    } finally {
      setBusy(null);
    }
  };

  const handleDeleteBook = async () => {
    if (busy) return;
    const snapshot = pinnedDeleteSurvival ?? currentSurvival;
    setBusy("delete");
    setStaleNotice(false);
    try {
      const res = await deleteSurvivedEntity({
        entityKind: "book",
        entityId: book.id,
        expectedStateToken: snapshot.stateToken,
      });
      if (res.status === "stale") {
        if (res.survival) setCurrentSurvival(res.survival);
        setStaleNotice(true);
        setConfirmingDelete(false);
        setPinnedDeleteSurvival(null);
        return;
      }
      onResolved();
      onClose();
    } finally {
      setBusy(null);
    }
  };

  return (
    <div
      className="fixed inset-0 z-50 bg-black/40 backdrop-blur-[2px] flex items-center justify-center p-4"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        data-testid="book-survival-review-modal"
        className="w-full max-w-[440px] rounded-surface dawn-menu border border-border-default p-5 flex flex-col gap-4"
      >
        {!confirmingDelete ? (
          <>
            <div className="flex items-start gap-3.5">
              <BookCover
                title={book.title}
                author={book.author}
                coverData={book.cover_data}
                coverPath={book.cover_path}
                shadow={false}
                className="w-12 h-[68px] shrink-0"
              />
              <div className="min-w-0 flex-1 flex flex-col gap-1">
                <span className="inline-flex items-center gap-1 w-fit px-2 py-0.5 rounded-full bg-accent-tint text-accent-on-tint text-[11px] font-semibold">
                  <ShieldAlert size={11} />
                  <span>{t("syncConflict.survival.pill")}</span>
                </span>
                <h2
                  id={titleId}
                  className="text-[15.5px] font-semibold text-text-primary leading-snug truncate"
                >
                  {book.title}
                </h2>
                <p className="text-[12.5px] text-text-secondary truncate">{book.author}</p>
              </div>
            </div>

            <p className="text-[13px] leading-[1.5] text-text-secondary">
              {formatSurvivalReason(currentSurvival, t)}
            </p>

            {consequenceParts.length > 0 && (
              <div className="rounded-[8px] px-3 py-2.5 bg-surface-inset border border-border-subtle text-[12.5px] text-text-secondary leading-snug">
                {t("syncConflict.survival.affectsSummary", {
                  items: consequenceParts.join(" · "),
                })}
              </div>
            )}

            <p className="text-[12px] leading-[1.45] text-text-tertiary">
              {t("syncConflict.survival.bookStepOneConsequence")}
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

            <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
              <button
                type="button"
                onClick={onClose}
                className="h-8 px-3.5 rounded-control bg-surface-chip border border-border-default hover:bg-surface-hover text-[12.5px] font-medium text-text-primary cursor-pointer"
              >
                {t("common.cancel")}
              </button>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  disabled={busy !== null}
                  onClick={() => {
                    setStaleNotice(false);
                    setPinnedDeleteSurvival(currentSurvival);
                    setConfirmingDelete(true);
                  }}
                  className="h-8 px-3.5 rounded-control bg-surface-solid border border-border-default hover:border-danger/45 hover:text-danger text-[12.5px] font-medium text-text-primary cursor-pointer"
                >
                  {t("syncConflict.survival.deleteEllipsis")}
                </button>
                <button
                  ref={primaryBtnRef}
                  type="button"
                  disabled={busy !== null}
                  onClick={() => void handleKeepBook()}
                  className="h-8 px-4 rounded-control bg-accent hover:bg-accent-hover text-text-on-accent text-[12.5px] font-semibold inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-60"
                >
                  {busy === "keep" ? (
                    <Loader2 size={13} className="animate-spin" />
                  ) : (
                    <Check size={13} />
                  )}
                  <span>{t("syncConflict.survival.keep.book")}</span>
                </button>
              </div>
            </div>
          </>
        ) : (
          <>
            <div className="flex items-center gap-2 text-text-primary">
              <Trash2 size={16} className="text-danger shrink-0" />
              <h2 id={titleId} className="text-[16px] font-semibold">
                {t("syncConflict.survival.deleteTitle.book")}
              </h2>
            </div>

            <div className="flex flex-col gap-2 text-[13px] leading-[1.5] text-text-secondary">
              <p>
                {t("syncConflict.survival.deleteBookBody", { title: book.title })}
              </p>
              {consequenceParts.length > 0 && (
                <p className="text-[12.5px] text-text-primary font-medium">
                  {t("syncConflict.survival.deleteConsequences", {
                    items: consequenceParts.join(", "),
                  })}
                </p>
              )}
            </div>

            {staleNotice && (
              <div
                role="alert"
                className="rounded-[8px] px-3 py-2 bg-warning-tint border border-warning/35 flex items-start gap-2 text-[12px] text-warning"
              >
                <AlertCircle size={14} className="shrink-0 mt-0.5" />
                <span>{t("syncConflict.survival.staleNotice")}</span>
              </div>
            )}

            <div className="flex items-center justify-end gap-2 pt-1">
              <button
                type="button"
                onClick={onClose}
                className="h-8 px-3.5 rounded-control bg-surface-chip border border-border-default hover:bg-surface-hover text-[12.5px] font-medium text-text-primary cursor-pointer"
              >
                {t("common.cancel")}
              </button>
              <button
                ref={primaryBtnRef}
                type="button"
                disabled={busy !== null}
                onClick={() => void handleDeleteBook()}
                className="h-8 px-4 rounded-control bg-danger hover:bg-danger-hover text-text-on-accent text-[12.5px] font-semibold inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-60"
              >
                {busy === "delete" ? (
                  <Loader2 size={13} className="animate-spin" />
                ) : (
                  <Trash2 size={13} />
                )}
                <span>{t("syncConflict.survival.deleteAction.book")}</span>
              </button>
            </div>
          </>
        )}
      </div>
    </div>
  );
}
