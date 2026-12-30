import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { AlertCircle, Check, GitBranch, Loader2 } from "lucide-react";
import {
  resolveHighlightNote,
  type HighlightSyncStateView,
  type NoteVariantView,
} from "../platform/sync";

interface HighlightNoteConflictEditorProps {
  syncState: HighlightSyncStateView;
  expanded: boolean;
  onExpand: () => void;
  onCancel: () => void;
  onResolved: (nextNote: string | null) => void;
  compact?: boolean;
}

export default function HighlightNoteConflictEditor({
  syncState,
  expanded,
  onExpand,
  onCancel,
  onResolved,
  compact = false,
}: HighlightNoteConflictEditorProps) {
  const { t } = useTranslation();
  const triggerRef = useRef<HTMLButtonElement>(null);
  const textareaRef = useRef<HTMLTextAreaElement>(null);

  // Snapshot the displayed conflict version list & tokens while the editor is
  // open so a newer remote edit arriving mid-draft NEVER overwrites the user's
  // draft text and instead surfaces the draft-protection banner!
  const [displayedState, setDisplayedState] = useState<HighlightSyncStateView>(syncState);
  const displayedStateRef = useRef<HighlightSyncStateView>(displayedState);
  displayedStateRef.current = displayedState;
  const lastPropNoteTokenRef = useRef<string>(syncState.noteStateToken);
  const [pendingLatest, setPendingLatest] = useState<HighlightSyncStateView | null>(null);
  const [draft, setDraft] = useState<string>(
    syncState.noteVariants.find((v) => v.value != null)?.value ?? "",
  );
  const [saving, setSaving] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  // When opening freshly, sync displayedState and seed draft from first non-empty variant.
  const wasExpandedRef = useRef(false);
  useEffect(() => {
    if (expanded && !wasExpandedRef.current) {
      setDisplayedState(syncState);
      displayedStateRef.current = syncState;
      lastPropNoteTokenRef.current = syncState.noteStateToken;
      setPendingLatest(null);
      setErrorMsg(null);
      const initial = syncState.noteVariants.find((v) => v.value != null)?.value ?? "";
      setDraft(initial);
      window.requestAnimationFrame(() => {
        textareaRef.current?.focus();
      });
    } else if (!expanded && wasExpandedRef.current) {
      setDisplayedState(syncState);
      displayedStateRef.current = syncState;
      lastPropNoteTokenRef.current = syncState.noteStateToken;
      setPendingLatest(null);
      setErrorMsg(null);
    }
    wasExpandedRef.current = expanded;
  }, [expanded, syncState]);

  // If a newer remote edit arrives while expanded, keep user's draft intact
  // and prompt them to review the latest changes. Only react to ACTUAL prop
  // token changes so clicking "Review changes" after a stale Save response
  // before the library-updated event arrives NEVER re-queues the old prop!
  useEffect(() => {
    if (!expanded) {
      lastPropNoteTokenRef.current = syncState.noteStateToken;
      setDisplayedState(syncState);
      displayedStateRef.current = syncState;
      return;
    }
    const propChanged = syncState.noteStateToken !== lastPropNoteTokenRef.current;
    lastPropNoteTokenRef.current = syncState.noteStateToken;
    if (propChanged && syncState.noteStateToken !== displayedStateRef.current.noteStateToken) {
      setPendingLatest(syncState);
    }
  }, [expanded, syncState]);

  const handleReviewLatest = () => {
    if (!pendingLatest) return;
    setDisplayedState(pendingLatest);
    displayedStateRef.current = pendingLatest;
    setPendingLatest(null);
    setErrorMsg(null);
  };

  const handleUseVariant = (variant: NoteVariantView) => {
    setDraft(variant.value ?? "");
    textareaRef.current?.focus();
  };

  const handleCancelClick = () => {
    onCancel();
    window.requestAnimationFrame(() => {
      triggerRef.current?.focus();
    });
  };

  const handleSave = async () => {
    if (saving) return;
    setSaving(true);
    setErrorMsg(null);
    try {
      const normalized = draft.trim().length > 0 ? draft.trim() : null;
      const res = await resolveHighlightNote({
        highlightId: displayedState.highlightId,
        note: normalized,
        shownVersionTokens: displayedState.allNoteVersionTokens,
        expectedStateToken: displayedState.noteStateToken,
      });
      if (res.status === "stale") {
        if (res.highlightState) {
          setPendingLatest(res.highlightState);
        }
        setSaving(false);
        return;
      }
      if (res.status === "not_found") {
        setErrorMsg(t("syncConflict.notes.notFound"));
        setSaving(false);
        return;
      }
      onResolved(res.note);
    } catch {
      setErrorMsg(t("syncConflict.notes.saveFailed"));
    } finally {
      setSaving(false);
    }
  };

  if (!syncState.hasNoteConflict && !expanded) {
    return null;
  }

  if (!expanded) {
    return (
      <div
        onClick={(e) => e.stopPropagation()}
        className="mt-2 flex flex-wrap items-center justify-between gap-2 px-2.5 py-2 rounded-[8px] bg-accent-tint/55 border border-accent/25"
      >
        <span className="inline-flex items-center gap-1.5 text-[11.5px] font-semibold text-accent-on-tint">
          <GitBranch size={12} className="shrink-0" />
          <span>
            {t("syncConflict.notes.versionCount", {
              count: syncState.noteVariants.length,
            })}
          </span>
        </span>
        <button
          ref={triggerRef}
          type="button"
          onClick={(e) => {
            e.stopPropagation();
            onExpand();
          }}
          className="h-6 px-2.5 rounded-full bg-surface-solid border border-border-default hover:bg-surface-hover text-[11.5px] font-medium text-text-primary cursor-pointer transition-colors"
        >
          {t("syncConflict.notes.review")}
        </button>
      </div>
    );
  }

  const variants = displayedState.noteVariants;

  const formatVariantLabel = (variant: NoteVariantView, idx: number): string => {
    const duplicateOrigin =
      variant.origin !== "unknown" &&
      variants.filter((v) => v.origin === variant.origin).length > 1;
    if (variant.origin === "this_device") {
      return duplicateOrigin
        ? `${t("syncConflict.notes.savedOnThisMac")} · ${t("syncConflict.notes.versionLabel", { index: idx + 1 })}`
        : t("syncConflict.notes.savedOnThisMac");
    }
    if (variant.origin === "other_device") {
      return duplicateOrigin
        ? `${t("syncConflict.notes.savedOnAnotherDevice")} · ${t("syncConflict.notes.versionLabel", { index: idx + 1 })}`
        : t("syncConflict.notes.savedOnAnotherDevice");
    }
    return t("syncConflict.notes.versionLabel", { index: idx + 1 });
  };

  return (
    <div
      data-testid="highlight-note-conflict-editor"
      onClick={(e) => e.stopPropagation()}
      onKeyDown={(e) => {
        e.stopPropagation();
        if (e.key === "Escape") {
          e.preventDefault();
          handleCancelClick();
        }
      }}
      className={`mt-2.5 rounded-[10px] border border-accent/40 bg-surface-solid ${
        compact ? "p-2.5" : "p-3.5"
      } flex flex-col gap-2.5`}
    >
      <div className="flex items-center justify-between gap-2">
        <span className="inline-flex items-center gap-1.5 px-2 py-0.5 rounded-full bg-accent-tint text-accent-on-tint text-[11.5px] font-semibold">
          <GitBranch size={11.5} className="shrink-0" />
          <span>
            {t("syncConflict.notes.versionCount", {
              count: variants.length,
            })}
          </span>
        </span>
      </div>

      {pendingLatest && (
        <div
          role="alert"
          data-testid="note-conflict-stale-banner"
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
            </div>
          </div>
          <div className="flex justify-end">
            <button
              type="button"
              onClick={handleReviewLatest}
              className="h-7 px-2.5 rounded-control bg-surface-solid border border-border-default hover:bg-surface-hover text-[11.5px] font-semibold text-text-primary cursor-pointer"
            >
              {t("syncConflict.notes.reviewChanges")}
            </button>
          </div>
        </div>
      )}

      {/* All surviving note versions, including cleared notes */}
      <div className="rounded-[8px] border border-border-subtle divide-y divide-border-subtle overflow-hidden bg-surface-inset">
        {variants.map((variant, idx) => (
          <div key={idx} className="p-2.5 flex flex-col gap-1.5">
            <div className="flex items-center justify-between gap-2">
              <span className="text-[11px] font-semibold text-text-tertiary">
                {formatVariantLabel(variant, idx)}
              </span>
              <button
                type="button"
                onClick={() => handleUseVariant(variant)}
                className="text-[11.5px] font-semibold text-accent-fg hover:underline cursor-pointer shrink-0"
              >
                {variant.value == null
                  ? t("syncConflict.notes.useCleared")
                  : t("syncConflict.notes.useThisText")}
              </button>
            </div>
            {variant.value == null ? (
              <p className="text-[12px] italic text-text-tertiary">
                {t("syncConflict.notes.clearedValue")}
              </p>
            ) : (
              <p className="text-[12.5px] leading-[1.5] text-text-primary whitespace-pre-wrap break-words select-text max-h-[120px] overflow-y-auto">
                {variant.value}
              </p>
            )}
          </div>
        ))}
      </div>

      {/* Editable combined or single draft */}
      <div className="flex flex-col gap-1">
        <label
          htmlFor={`conflict-note-${displayedState.highlightId}`}
          className="text-[11.5px] font-semibold text-text-secondary"
        >
          {t("syncConflict.notes.noteToKeep")}
        </label>
        <textarea
          id={`conflict-note-${displayedState.highlightId}`}
          ref={textareaRef}
          rows={3}
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
              e.preventDefault();
              void handleSave();
            }
          }}
          placeholder={t("syncConflict.notes.draftPlaceholder")}
          className="w-full rounded-[8px] border border-border-default focus:border-accent bg-surface-inset px-2.5 py-2 text-[12.5px] leading-[1.5] text-text-primary placeholder:text-text-tertiary outline-none resize-y min-h-[68px]"
        />
        <p className="text-[11px] text-text-tertiary leading-snug">
          {variants.length <= 1
            ? t("syncConflict.notes.replaceCaptionOne")
            : variants.length === 2
              ? t("syncConflict.notes.replaceCaptionTwo")
              : t("syncConflict.notes.replaceCaptionMany", { count: variants.length })}
        </p>
      </div>

      {errorMsg && (
        <p role="alert" className="text-[11.5px] text-danger">
          {errorMsg}
        </p>
      )}

      <div className="flex items-center justify-end gap-2 pt-0.5">
        <button
          type="button"
          onClick={handleCancelClick}
          className="h-7 px-3 rounded-control bg-surface-chip border border-border-default hover:bg-surface-hover text-[12px] font-medium text-text-primary cursor-pointer"
        >
          {t("common.cancel")}
        </button>
        <button
          type="button"
          disabled={saving || Boolean(pendingLatest)}
          onClick={() => void handleSave()}
          className="h-7 px-3.5 rounded-control bg-accent hover:bg-accent-hover text-text-on-accent text-[12px] font-semibold inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-60"
        >
          {saving ? <Loader2 size={12} className="animate-spin" /> : <Check size={12} />}
          <span>{t("highlights.saveNote")}</span>
        </button>
      </div>
    </div>
  );
}
