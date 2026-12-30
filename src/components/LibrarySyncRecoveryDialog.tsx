import { useEffect, useRef } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { AlertTriangle, CloudDownload, X } from "lucide-react";
import type { LocalRecoverySummary } from "../platform/sync";
import Button from "./ui/Button";

interface LibrarySyncRecoveryDialogProps {
  open: boolean;
  recovery: LocalRecoverySummary;
  onLater: () => void;
  onPrimaryAction: (action: "check_recovery" | "resume_recovery") => void;
}

export default function LibrarySyncRecoveryDialog({
  open,
  recovery,
  onLater,
  onPrimaryAction,
}: LibrarySyncRecoveryDialogProps) {
  const { t } = useTranslation();
  const dialogRef = useRef<HTMLDivElement>(null);
  const primaryBtnRef = useRef<HTMLButtonElement>(null);
  const onLaterRef = useRef(onLater);
  useEffect(() => {
    onLaterRef.current = onLater;
  }, [onLater]);

  useEffect(() => {
    if (!open) return;
    const previousFocus =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;

    const getFocusable = (): HTMLElement[] => {
      const dialog = dialogRef.current;
      if (!dialog) return [];
      return Array.from(
        dialog.querySelectorAll<HTMLElement>(
          'button:not([disabled]), a[href], input:not([disabled]), [tabindex]:not([tabindex="-1"])',
        ),
      );
    };

    const target = primaryBtnRef.current ?? dialogRef.current;
    target?.focus();

    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onLaterRef.current();
        return;
      }
      if (e.key !== "Tab") return;
      const focusable = getFocusable();
      if (focusable.length === 0) {
        e.preventDefault();
        return;
      }
      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      const active = document.activeElement;
      if (e.shiftKey) {
        if (active === first || !dialogRef.current?.contains(active)) {
          e.preventDefault();
          last.focus();
        }
      } else if (active === last || !dialogRef.current?.contains(active)) {
        e.preventDefault();
        first.focus();
      }
    };

    window.addEventListener("keydown", handleKeyDown, true);
    return () => {
      window.removeEventListener("keydown", handleKeyDown, true);
      if (previousFocus && previousFocus.isConnected) {
        previousFocus.focus();
      }
    };
  }, [open]);

  if (!open) return null;

  const hasIncompleteRun = Boolean(recovery.incompleteRun);
  const title = hasIncompleteRun
    ? t("settings.librarySync.recovery.launchResumeTitle")
    : t("settings.librarySync.recovery.launchMissingTitle");
  const body = hasIncompleteRun
    ? t("settings.librarySync.recovery.launchResumeBody")
    : recovery.missingBookCount > 0
      ? t("settings.librarySync.recovery.launchMissingBody", {
          missing: recovery.missingBookCount,
          total: recovery.totalLocalBooks,
        })
      : t("settings.librarySync.recovery.launchLegacyBody");
  const primaryLabel = hasIncompleteRun
    ? t("settings.librarySync.actions.resumeRecovery")
    : t("settings.librarySync.actions.checkIcloud");
  const actionKind: "check_recovery" | "resume_recovery" = hasIncompleteRun
    ? "resume_recovery"
    : "check_recovery";

  return createPortal(
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/35 backdrop-blur-[6px] p-4"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) {
          onLater();
        }
      }}
    >
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby="library-sync-recovery-title"
        aria-describedby="library-sync-recovery-body"
        tabIndex={-1}
        data-testid="library-sync-recovery-dialog"
        className="w-full max-w-[440px] dawn-glass rounded-surface border border-border-default shadow-2xl p-6 flex flex-col gap-5 focus:outline-none"
      >
        <div className="flex items-start gap-3.5">
          <div className="size-10 rounded-[10px] bg-warning-tint text-warning flex items-center justify-center shrink-0">
            {hasIncompleteRun ? <AlertTriangle size={20} /> : <CloudDownload size={20} />}
          </div>
          <div className="min-w-0 flex-1 flex flex-col gap-1.5">
            <h2
              id="library-sync-recovery-title"
              className="text-[17px] font-semibold text-text-primary leading-snug tracking-[-0.2px]"
            >
              {title}
            </h2>
            <p
              id="library-sync-recovery-body"
              className="text-[13.5px] text-text-secondary leading-[1.5]"
            >
              {body}
            </p>
            {!hasIncompleteRun && (
              <p className="text-[12px] text-text-tertiary leading-[1.45]">
                {t("settings.librarySync.recovery.launchLaterNote")}
              </p>
            )}
          </div>
          <button
            type="button"
            onClick={onLater}
            aria-label={t("common.dismiss")}
            className="size-7 rounded-control flex items-center justify-center text-text-tertiary hover:text-text-primary hover:bg-surface-hover cursor-pointer shrink-0 focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-focus-ring"
          >
            <X size={15} />
          </button>
        </div>

        <div className="flex items-center justify-end gap-2.5">
          <Button variant="secondary" size="sm" onClick={onLater}>
            {t("settings.librarySync.actions.later")}
          </Button>
          <Button
            ref={primaryBtnRef}
            variant="primary"
            size="sm"
            onClick={() => onPrimaryAction(actionKind)}
          >
            {primaryLabel}
          </Button>
        </div>
      </div>
    </div>,
    document.body,
  );
}
