import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import {
  AlertTriangle,
  CheckCircle2,
  Cloud,
  CloudOff,
  HardDrive,
  Loader2,
  RefreshCw,
  RotateCcw,
  ShieldAlert,
  X,
} from "lucide-react";
import {
  PROVIDER_MANAGED_DISCLOSURE_ID,
  cancelLibrarySyncPreview,
  cancelLibrarySyncRecovery,
  checkIcloudLibrary,
  confirmLibrarySync,
  disconnectLibrarySync,
  extractSyncErrorCode,
  getLibrarySyncStatus,
  onLibrarySyncStatusChanged,
  previewLibrarySync,
  resumeLibrarySyncRecovery,
  resumeLibrarySyncSameAccount,
  retryLibrarySync,
  retryLibrarySyncBook,
  rollbackLibrarySyncRecovery,
  syncLibraryNow,
  type CheckIcloudResult,
  type ConflictChoice,
  type ConfirmSyncResult,
  type LibrarySyncStatusSnapshot,
  type PreviewConflictItem,
  type SyncPreviewScenario,
  type SyncPreviewView,
} from "../../platform/sync";
import Button from "../ui/Button";
import { StatusBadge } from "../ui/Badge";
import { SettingsGroup, SettingsOverline, SettingsRow } from "../ui/SettingsRow";

export type LibrarySyncInitialAction = "check_recovery" | "resume_recovery" | null;

interface LibrarySyncSettingsProps {
  initialStatus?: LibrarySyncStatusSnapshot | null;
  initialAction?: LibrarySyncInitialAction;
  onInitialActionConsumed?: () => void;
  onStatusChange?: (status: LibrarySyncStatusSnapshot) => void;
  onLibraryUpdated?: () => void;
  onInnerDialogChange?: (open: boolean) => void;
}

type FlowStage =
  | { kind: "idle" }
  | { kind: "checking" }
  | { kind: "choose_recovery_mode"; check: CheckIcloudResult; accountSwitchApproved: boolean }
  | { kind: "multiple_libraries"; accountSwitchApproved: boolean }
  | {
      kind: "preview";
      preview: SyncPreviewView;
      inspectionHandle: string | null;
      accountSwitchApproved: boolean;
      staleReason: boolean;
    };

type ConfirmModalKind = "disconnect" | "switch_account" | null;

function formatVerifiedTimestamp(ts: number | null, notVerifiedLabel: string): string {
  if (!ts || !Number.isFinite(ts)) return notVerifiedLabel;
  try {
    return new Intl.DateTimeFormat(undefined, {
      dateStyle: "medium",
      timeStyle: "short",
    }).format(new Date(ts));
  } catch {
    return new Date(ts).toLocaleString();
  }
}

function statusBadgeProps(
  status: LibrarySyncStatusSnapshot,
  t: (key: string, opts?: Record<string, unknown>) => string,
): { tone: "success" | "accent" | "warning" | "danger" | "neutral"; label: string; pulse?: boolean } {
  switch (status.state) {
    case "off":
      return { tone: "neutral", label: t("settings.librarySync.status.off") };
    case "up_to_date":
      return { tone: "success", label: t("settings.librarySync.status.upToDate") };
    case "syncing":
      return { tone: "accent", label: t("settings.librarySync.status.syncing"), pulse: true };
    case "pending_confirmation":
      return { tone: "warning", label: t("settings.librarySync.status.pendingConfirmation") };
    case "paused_low_space":
      return { tone: "warning", label: t("settings.librarySync.status.pausedLowSpace") };
    case "paused_quota":
      return { tone: "danger", label: t("settings.librarySync.status.pausedQuota") };
    case "paused_offline":
      return { tone: "neutral", label: t("settings.librarySync.status.pausedOffline") };
    case "paused_unavailable":
      return { tone: "warning", label: t("settings.librarySync.status.pausedUnavailable") };
    case "paused_account_mismatch":
      return {
        tone: "danger",
        label:
          status.pausedAccountInfo?.reason === "signed_out"
            ? t("settings.librarySync.status.pausedSignedOut")
            : t("settings.librarySync.status.pausedAccountChanged"),
      };
    case "paused_siblings":
      return { tone: "warning", label: t("settings.librarySync.status.pausedSiblings") };
    case "paused_verification":
      return { tone: "danger", label: t("settings.librarySync.status.pausedVerification") };
    case "paused_unsupported":
      return { tone: "danger", label: t("settings.librarySync.status.pausedUnsupported") };
    default:
      return { tone: "danger", label: t("settings.librarySync.status.error") };
  }
}

function localizedError(
  err: unknown,
  t: (key: string, opts?: Record<string, unknown>) => string,
): string {
  const code = extractSyncErrorCode(err);
  if (code) {
    const key = `settings.librarySync.error.${code}`;
    const translated = t(key);
    if (translated !== key) return translated;
  }
  return t("settings.librarySync.error.generic");
}

function conflictChoiceLabel(
  conflict: PreviewConflictItem,
  choice: ConflictChoice,
  t: (key: string, opts?: Record<string, unknown>) => string,
): string {
  const isReadingPosition =
    conflict.domain === "reading_state" &&
    conflict.localProgress !== null &&
    conflict.remoteProgress !== null;

  if (choice === "keep_remote_or_baseline") {
    return isReadingPosition
      ? t("settings.librarySync.conflict.choiceRemotePos", { progress: conflict.remoteProgress })
      : t("settings.librarySync.conflict.choiceRemoteGeneric");
  }
  if (choice === "keep_local_as_new_edit") {
    return isReadingPosition
      ? t("settings.librarySync.conflict.choiceLocalPos", { progress: conflict.localProgress })
      : t("settings.librarySync.conflict.choiceLocalGeneric");
  }
  return isReadingPosition
    ? t("settings.librarySync.conflict.choiceBothPos", {
        remote: conflict.remoteProgress,
        local: conflict.localProgress,
      })
    : t("settings.librarySync.conflict.choiceBothGeneric");
}

function ConfirmModal({
  open,
  title,
  body,
  warning,
  confirmLabel,
  cancelLabel,
  confirmVariant = "primary",
  busy = false,
  confirmDisabled = false,
  testId,
  onCancel,
  onConfirm,
}: {
  open: boolean;
  title: string;
  body: string;
  warning?: string | null;
  confirmLabel: string;
  cancelLabel: string;
  confirmVariant?: "primary" | "secondary";
  busy?: boolean;
  confirmDisabled?: boolean;
  testId: string;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const cancelBtnRef = useRef<HTMLButtonElement>(null);
  const onCancelRef = useRef(onCancel);
  useEffect(() => {
    onCancelRef.current = onCancel;
  }, [onCancel]);

  useEffect(() => {
    if (!open) return;
    const prevFocus =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;

    cancelBtnRef.current?.focus();

    const getFocusable = (): HTMLElement[] => {
      const dialog = dialogRef.current;
      if (!dialog) return [];
      return Array.from(
        dialog.querySelectorAll<HTMLElement>(
          'button:not([disabled]), a[href], input:not([disabled]), [tabindex]:not([tabindex="-1"])',
        ),
      );
    };

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onCancelRef.current();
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

    window.addEventListener("keydown", onKeyDown, true);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      if (prevFocus && prevFocus.isConnected) {
        prevFocus.focus();
      }
    };
  }, [open]);

  if (!open) return null;

  return createPortal(
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/35 backdrop-blur-[6px] p-4"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !busy) {
          onCancel();
        }
      }}
    >
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby={`${testId}-title`}
        aria-describedby={`${testId}-body`}
        tabIndex={-1}
        data-testid={testId}
        className="w-full max-w-[440px] dawn-glass rounded-surface border border-border-default shadow-2xl p-6 flex flex-col gap-4 focus:outline-none"
      >
        <div className="flex items-start justify-between gap-3">
          <h3
            id={`${testId}-title`}
            className="text-[17px] font-semibold text-text-primary leading-snug"
          >
            {title}
          </h3>
          <button
            type="button"
            disabled={busy}
            onClick={onCancel}
            aria-label={cancelLabel}
            className="size-7 rounded-control flex items-center justify-center text-text-tertiary hover:text-text-primary hover:bg-surface-hover cursor-pointer shrink-0 focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-focus-ring"
          >
            <X size={15} />
          </button>
        </div>

        <p
          id={`${testId}-body`}
          className="text-[13.5px] text-text-secondary leading-[1.55]"
        >
          {body}
        </p>

        {warning && (
          <div className="bg-warning-tint border border-warning/25 rounded-[6px] px-3.5 py-2.5 flex items-start gap-2.5">
            <AlertTriangle size={15} className="text-warning shrink-0 mt-0.5" />
            <p className="text-[12.5px] text-text-secondary leading-[1.5]">{warning}</p>
          </div>
        )}

        <div className="flex items-center justify-end gap-2.5 pt-1">
          <Button
            ref={cancelBtnRef}
            variant="secondary"
            size="sm"
            disabled={busy}
            onClick={onCancel}
          >
            {cancelLabel}
          </Button>
          <Button
            variant={confirmVariant}
            size="sm"
            disabled={busy || confirmDisabled}
            onClick={onConfirm}
          >
            {busy && <Loader2 size={13.5} className="animate-spin" />}
            <span>{confirmLabel}</span>
          </Button>
        </div>
      </div>
    </div>,
    document.body,
  );
}

function formatConflictValue(
  conflict: PreviewConflictItem,
  side: "local" | "remote",
  t: (key: string, opts?: Record<string, unknown>) => string,
): string {
  const valueKind = side === "local" ? conflict.localValueKind : conflict.remoteValueKind;
  const statusRaw = side === "local" ? conflict.localStatus : conflict.remoteStatus;
  const progress = side === "local" ? conflict.localProgress : conflict.remoteProgress;
  const rawSummary = side === "local" ? conflict.localSummary : conflict.remoteSummary;

  if (valueKind === "kept_with_local_edits") {
    return t("settings.librarySync.conflict.keptWithLocalEdits");
  }
  if (valueKind === "deleted_in_icloud") {
    return t("settings.librarySync.conflict.deletedInIcloud");
  }
  if (valueKind === "pinned") {
    return t("settings.librarySync.conflict.pinned");
  }
  if (valueKind === "unpinned") {
    return t("settings.librarySync.conflict.unpinned");
  }
  if (valueKind === "anchor_mismatch") {
    return t("settings.librarySync.conflict.anchorMismatchLabel");
  }
  if (valueKind === "vocab_schedule") {
    const [mastery, reviews] = rawSummary.split("|");
    if (mastery && reviews) {
      return t("settings.librarySync.conflict.vocabSchedule", { mastery, reviews });
    }
  }
  if (valueKind === "empty") {
    return t("settings.librarySync.conflict.emptyValue");
  }
  if (conflict.domain === "reading_state" && progress !== null) {
    if (statusRaw) {
      const statusKey = `settings.librarySync.readingStatus.${statusRaw}`;
      const translatedStatus = t(statusKey);
      const statusLabel = translatedStatus !== statusKey ? translatedStatus : statusRaw;
      return t("settings.librarySync.conflict.readingSummary", {
        status: statusLabel,
        progress,
      });
    }
    return `${progress}%`;
  }
  // Preserve literal user text (e.g. a book titled "None") verbatim without stripping!
  return rawSummary.length > 0 ? rawSummary : t("settings.librarySync.conflict.emptyValue");
}

function blockerTranslationKeys(code: string): { titleKey: string; bodyKey: string } {
  switch (code) {
    case "unverifiable_edits":
      return {
        titleKey: "settings.librarySync.blocker.unverifiableEdits",
        bodyKey: "settings.librarySync.blocker.unverifiableEditsBody",
      };
    case "unresolved_book_originals":
      return {
        titleKey: "settings.librarySync.blocker.unresolvedOriginals",
        bodyKey: "settings.librarySync.blocker.unresolvedOriginalsBody",
      };
    case "evicted_metadata_waiting":
    case "unresolved_legacy_metadata":
    case "incomplete_discovery":
      return {
        titleKey: "settings.librarySync.blocker.evictedMetadata",
        bodyKey: "settings.librarySync.blocker.evictedMetadataBody",
      };
    case "evicted_covers_waiting":
      return {
        titleKey: "settings.librarySync.blocker.evictedCovers",
        bodyKey: "settings.librarySync.blocker.evictedCoversBody",
      };
    case "multiple_incompatible_baselines":
      return {
        titleKey: "settings.librarySync.blocker.multipleBaselines",
        bodyKey: "settings.librarySync.blocker.multipleBaselinesBody",
      };
    case "other_destination_has_unresolved_stage":
      return {
        titleKey: "settings.librarySync.blocker.unresolvedStage",
        bodyKey: "settings.librarySync.blocker.unresolvedStageBody",
      };
    case "cross_destination_history_blocked":
      return {
        titleKey: "settings.librarySync.blocker.crossDestinationHistory",
        bodyKey: "settings.librarySync.blocker.crossDestinationHistoryBody",
      };
    case "remote_format_unsupported":
      return {
        titleKey: "settings.librarySync.blocker.unsupportedFormat",
        bodyKey: "settings.librarySync.blocker.unsupportedFormatBody",
      };
    case "account_switch_confirmation_required":
      return {
        titleKey: "settings.librarySync.blocker.accountSwitchRequired",
        bodyKey: "settings.librarySync.blocker.accountSwitchRequiredBody",
      };
    case "destination_not_empty":
      return {
        titleKey: "settings.librarySync.blocker.destinationNotEmpty",
        bodyKey: "settings.librarySync.blocker.destinationNotEmptyBody",
      };
    case "remote_library_missing":
      return {
        titleKey: "settings.librarySync.blocker.remoteLibraryMissing",
        bodyKey: "settings.librarySync.blocker.remoteLibraryMissingBody",
      };
    case "another_destination_active":
      return {
        titleKey: "settings.librarySync.blocker.anotherDestinationActive",
        bodyKey: "settings.librarySync.blocker.anotherDestinationActiveBody",
      };
    case "account_signed_out":
    case "account_mismatch":
      return {
        titleKey: "settings.librarySync.blocker.accountMismatch",
        bodyKey: "settings.librarySync.blocker.accountMismatchBody",
      };
    case "incomplete_remote_migration":
      return {
        titleKey: "settings.librarySync.blocker.incompleteMigration",
        bodyKey: "settings.librarySync.blocker.incompleteMigrationBody",
      };
    case "missing_or_delayed_baseline":
      return {
        titleKey: "settings.librarySync.blocker.missingBaseline",
        bodyKey: "settings.librarySync.blocker.missingBaselineBody",
      };
    case "unverifiable_remote_baseline":
      return {
        titleKey: "settings.librarySync.blocker.unverifiableBaseline",
        bodyKey: "settings.librarySync.blocker.unverifiableBaselineBody",
      };
    case "incompatible_inputs":
    case "unresolved_ownership":
    case "missing_required_source":
    case "invalid_active_path":
      return {
        titleKey: "settings.librarySync.blocker.incompatibleInputs",
        bodyKey: "settings.librarySync.blocker.incompatibleInputsBody",
      };
    case "anchor_conflicts":
      return {
        titleKey: "settings.librarySync.blocker.anchorConflicts",
        bodyKey: "settings.librarySync.blocker.anchorConflictsBody",
      };
    case "ambiguous_sibling_libraries":
      return {
        titleKey: "settings.librarySync.blocker.siblingLibraries",
        bodyKey: "settings.librarySync.blocker.siblingLibrariesBody",
      };
    default:
      return {
        titleKey: "settings.librarySync.blocker.generic",
        bodyKey: "settings.librarySync.blocker.genericBody",
      };
  }
}

export default function LibrarySyncSettings({
  initialStatus,
  initialAction = null,
  onInitialActionConsumed,
  onStatusChange,
  onLibraryUpdated,
  onInnerDialogChange,
}: LibrarySyncSettingsProps) {
  const { t } = useTranslation();

  const parentManagesStatus = initialStatus !== undefined;
  const [status, setStatus] = useState<LibrarySyncStatusSnapshot | null>(initialStatus ?? null);
  const [stage, setStage] = useState<FlowStage>({ kind: "idle" });
  const [decisions, setDecisions] = useState<Record<string, ConflictChoice>>({});
  const [disclosureChecked, setDisclosureChecked] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [retryingBookId, setRetryingBookId] = useState<string | null>(null);
  const [actionBusy, setActionBusy] = useState(false);
  const [errorBanner, setErrorBanner] = useState<string | null>(null);
  const [staleRollbackBlocked, setStaleRollbackBlocked] = useState(false);
  const [copyCompleteResult, setCopyCompleteResult] = useState<ConfirmSyncResult | null>(null);
  const [recoveryNotice, setRecoveryNotice] = useState<string | null>(null);
  const [sameAccountResumable, setSameAccountResumable] = useState(false);
  const [confirmModal, setConfirmModal] = useState<ConfirmModalKind>(null);
  const [selectedBaselineId, setSelectedBaselineId] = useState<string | null>(null);

  const checkSeqRef = useRef(0);
  const consumedInitialActionRef = useRef<LibrarySyncInitialAction>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (initialStatus !== undefined) {
      setStatus(initialStatus);
    }
  }, [initialStatus]);

  useEffect(() => {
    onInnerDialogChange?.(confirmModal !== null);
    return () => {
      onInnerDialogChange?.(false);
    };
  }, [confirmModal, onInnerDialogChange]);

  const onStatusChangeRef = useRef(onStatusChange);
  useEffect(() => {
    onStatusChangeRef.current = onStatusChange;
  }, [onStatusChange]);

  const refreshStatus = useCallback(async () => {
    try {
      const next = await getLibrarySyncStatus();
      if (next && mountedRef.current) {
        setStatus(next);
        onStatusChangeRef.current?.(next);
      }
    } catch {
      // keep previous status on transient read failure
    }
  }, []);

  const handleOpenDisconnectModal = useCallback(async () => {
    if (actionBusy) return;
    setErrorBanner(null);
    try {
      const next = await getLibrarySyncStatus();
      if (!mountedRef.current) return;
      if (!next) {
        setErrorBanner(t("settings.librarySync.error.generic"));
        return;
      }
      setStatus(next);
      onStatusChangeRef.current?.(next);
      setConfirmModal("disconnect");
    } catch (err) {
      if (mountedRef.current) {
        setErrorBanner(localizedError(err, t));
      }
    }
  }, [actionBusy, t]);

  // Strictly local SQLite status refresh on mount and window focus (ZERO iCloud
  // calls) so pending upload/download counts stay fresh after edits made while
  // paused or in another Reader window, even when the parent owns the event sub.
  useEffect(() => {
    void refreshStatus();
    const onFocus = () => {
      void refreshStatus();
    };
    window.addEventListener("focus", onFocus);
    return () => {
      window.removeEventListener("focus", onFocus);
    };
  }, [refreshStatus]);

  // Subscribe to backend status push notifications ONLY when parent is not
  // already managing the global status subscription (avoids redundant fetches).
  useEffect(() => {
    if (parentManagesStatus) {
      return;
    }
    let active = true;
    let unlisten: (() => void) | undefined;
    void onLibrarySyncStatusChanged(() => {
      if (active) {
        void refreshStatus();
      }
    })
      .then((fn) => {
        if (active) unlisten = fn;
        else fn();
      })
      .catch(() => {});
    return () => {
      active = false;
      unlisten?.();
    };
  }, [parentManagesStatus, refreshStatus]);

  const openPreviewStage = useCallback(
    (
      preview: SyncPreviewView,
      inspectionHandle: string | null,
      accountSwitchApproved: boolean,
    ) => {
      setDecisions({});
      setDisclosureChecked(false);
      setSelectedBaselineId(null);
      setErrorBanner(null);
      setStage({
        kind: "preview",
        preview,
        inspectionHandle,
        accountSwitchApproved,
        staleReason: false,
      });
    },
    [],
  );

  const handleCheckIcloud = useCallback(
    async (mode: "auto" | "recovery_only" | "account_switch" = "auto") => {
      const seq = ++checkSeqRef.current;
      setErrorBanner(null);
      setStaleRollbackBlocked(false);
      setRecoveryNotice(null);
      setSameAccountResumable(false);
      setStage({ kind: "checking" });
      try {
        const res = await checkIcloudLibrary({ mode });
        if (checkSeqRef.current !== seq) return;
        const switchApproved = mode === "account_switch";
        if (res.outcome === "choose_recovery_mode") {
          setStage({
            kind: "choose_recovery_mode",
            check: res,
            accountSwitchApproved: switchApproved,
          });
          return;
        }
        if (res.outcome === "multiple_libraries") {
          setStage({
            kind: "multiple_libraries",
            accountSwitchApproved: switchApproved,
          });
          return;
        }
        if (res.outcome === "same_account_resumable") {
          setSameAccountResumable(true);
          setStage({ kind: "idle" });
          await refreshStatus();
          return;
        }
        if (res.outcome === "reapproval_required") {
          setStage({ kind: "idle" });
          setErrorBanner(t("settings.librarySync.error.reapproval_required"));
          await refreshStatus();
          return;
        }
        if (res.outcome === "account_switch_confirmation_needed") {
          setStage({ kind: "idle" });
          setConfirmModal("switch_account");
          await refreshStatus();
          return;
        }
        if (res.preview) {
          openPreviewStage(res.preview, res.inspectionHandle, switchApproved);
          return;
        }
        setStage({ kind: "idle" });
        await refreshStatus();
      } catch (err) {
        if (checkSeqRef.current !== seq) return;
        setStage({ kind: "idle" });
        const code = extractSyncErrorCode(err);
        if (code !== "cancelled") {
          setErrorBanner(localizedError(err, t));
        }
        await refreshStatus();
      }
    },
    [openPreviewStage, refreshStatus, t],
  );

  // Trigger explicit check ONLY when the user explicitly clicked "Check iCloud…"
  // inside the startup recovery prompt.
  useEffect(() => {
    if (!initialAction || consumedInitialActionRef.current === initialAction) return;
    consumedInitialActionRef.current = initialAction;
    onInitialActionConsumed?.();
    if (initialAction === "check_recovery") {
      void handleCheckIcloud("recovery_only");
    }
  }, [initialAction, onInitialActionConsumed, handleCheckIcloud]);

  const handleCancelFlow = useCallback(async () => {
    checkSeqRef.current += 1;
    const handle =
      stage.kind === "preview"
        ? stage.preview.previewHandle
        : stage.kind === "choose_recovery_mode"
          ? stage.check.inspectionHandle
          : undefined;
    setStage({ kind: "idle" });
    setDecisions({});
    setDisclosureChecked(false);
    setErrorBanner(null);
    try {
      await cancelLibrarySyncPreview(handle);
    } catch {
      // best-effort cancel
    }
    await refreshStatus();
  }, [stage, refreshStatus]);

  const handleRequestPreview = useCallback(
    async (params: {
      scenario: SyncPreviewScenario;
      inspectionHandle?: string | null;
      explicitBaselineId?: string | null;
      accountSwitchApproved?: boolean;
      materializeEvicted?: boolean;
    }) => {
      const seq = ++checkSeqRef.current;
      setErrorBanner(null);
      setStage({ kind: "checking" });
      try {
        const preview = await previewLibrarySync({
          scenario: params.scenario,
          inspectionHandle: params.inspectionHandle ?? undefined,
          explicitBaselineId: params.explicitBaselineId ?? undefined,
          accountSwitchApproved: params.accountSwitchApproved ?? false,
          materializeEvicted: params.materializeEvicted ?? false,
        });
        if (checkSeqRef.current !== seq) return;
        openPreviewStage(
          preview,
          params.inspectionHandle ?? null,
          params.accountSwitchApproved ?? false,
        );
      } catch (err) {
        if (checkSeqRef.current !== seq) return;
        setStage({ kind: "idle" });
        const code = extractSyncErrorCode(err);
        if (code !== "cancelled") {
          setErrorBanner(localizedError(err, t));
        }
        await refreshStatus();
      }
    },
    [openPreviewStage, refreshStatus, t],
  );

  const handleConfirmPreview = useCallback(async () => {
    if (stage.kind !== "preview") return;
    const { preview, accountSwitchApproved } = stage;
    setSubmitting(true);
    setErrorBanner(null);
    try {
      const res = await confirmLibrarySync({
        previewHandle: preview.previewHandle,
        decisions,
        acknowledgedDisclosureId:
          preview.requiresUploadConsent && disclosureChecked
            ? (preview.disclosureId ?? PROVIDER_MANAGED_DISCLOSURE_ID)
            : null,
        accountSwitchConfirmed: preview.accountSwitchNotice && accountSwitchApproved,
      });
      setStage({ kind: "idle" });
      setDecisions({});
      setDisclosureChecked(false);
      if (preview.scenario === "legacy_local_copy_back") {
        setCopyCompleteResult(res);
      } else {
        setCopyCompleteResult(null);
      }
      onLibraryUpdated?.();
      await refreshStatus();
    } catch (err) {
      const code = extractSyncErrorCode(err);
      // Backend atomically consumes `previewHandle` on every confirm attempt,
      // so ANY failed confirm invalidates the displayed preview and resets the
      // disclosure checkbox, requiring a fresh unchecked preview before retry.
      setDisclosureChecked(false);
      if (code === "ambiguous_sibling_libraries") {
        setStage({
          kind: "multiple_libraries",
          accountSwitchApproved,
        });
        await refreshStatus();
        return;
      }
      setStage((prev) =>
        prev.kind === "preview" ? { ...prev, staleReason: true } : prev,
      );
      if (
        code !== "stale_preview" &&
        code !== "invalid_preview_handle" &&
        code !== "account_mismatch" &&
        code !== "account_signed_out"
      ) {
        setErrorBanner(localizedError(err, t));
      }
    } finally {
      setSubmitting(false);
    }
  }, [stage, decisions, disclosureChecked, onLibraryUpdated, refreshStatus, t]);

  const handleSyncNow = useCallback(async () => {
    setActionBusy(true);
    setErrorBanner(null);
    try {
      const next = await syncLibraryNow();
      setStatus(next);
      onStatusChange?.(next);
    } catch (err) {
      setErrorBanner(localizedError(err, t));
    } finally {
      setActionBusy(false);
    }
  }, [onStatusChange, t]);

  const handleRetrySync = useCallback(async () => {
    setActionBusy(true);
    setErrorBanner(null);
    try {
      const next = await retryLibrarySync();
      setStatus(next);
      onStatusChange?.(next);
    } catch (err) {
      setErrorBanner(localizedError(err, t));
    } finally {
      setActionBusy(false);
    }
  }, [onStatusChange, t]);

  const handleRetryBook = useCallback(
    async (bookId: string) => {
      setRetryingBookId(bookId);
      setErrorBanner(null);
      try {
        const next = await retryLibrarySyncBook(bookId);
        setStatus(next);
        onStatusChange?.(next);
      } catch (err) {
        setErrorBanner(localizedError(err, t));
      } finally {
        setRetryingBookId(null);
      }
    },
    [onStatusChange, t],
  );

  const handleResumeSameAccount = useCallback(async () => {
    setActionBusy(true);
    setErrorBanner(null);
    try {
      const next = await resumeLibrarySyncSameAccount();
      setSameAccountResumable(false);
      setStatus(next);
      onStatusChange?.(next);
    } catch (err) {
      setErrorBanner(localizedError(err, t));
    } finally {
      setActionBusy(false);
    }
  }, [onStatusChange, t]);

  const handleDisconnectConfirm = useCallback(async () => {
    setActionBusy(true);
    setErrorBanner(null);
    try {
      const next = await disconnectLibrarySync();
      setConfirmModal(null);
      setStage({ kind: "idle" });
      setSameAccountResumable(false);
      setStatus(next);
      onStatusChange?.(next);
    } catch (err) {
      setConfirmModal(null);
      setErrorBanner(localizedError(err, t));
    } finally {
      setActionBusy(false);
    }
  }, [onStatusChange, t]);

  const handleResumeRecovery = useCallback(
    async (runId: string) => {
      setActionBusy(true);
      setErrorBanner(null);
      setStaleRollbackBlocked(false);
      try {
        await resumeLibrarySyncRecovery(runId);
        onLibraryUpdated?.();
        await refreshStatus();
      } catch (err) {
        const code = extractSyncErrorCode(err);
        if (code === "rollback_rejected_stale") {
          setStaleRollbackBlocked(true);
        } else {
          setErrorBanner(localizedError(err, t));
        }
        await refreshStatus();
      } finally {
        setActionBusy(false);
      }
    },
    [onLibraryUpdated, refreshStatus, t],
  );

  const handleRollbackRecovery = useCallback(
    async (runId: string) => {
      setActionBusy(true);
      setErrorBanner(null);
      setStaleRollbackBlocked(false);
      setRecoveryNotice(null);
      try {
        await rollbackLibrarySyncRecovery(runId);
        setCopyCompleteResult(null);
        setRecoveryNotice(t("settings.librarySync.recovery.restoredFromBackup"));
        onLibraryUpdated?.();
        await refreshStatus();
      } catch (err) {
        const code = extractSyncErrorCode(err);
        if (code === "rollback_rejected_stale") {
          setStaleRollbackBlocked(true);
        } else {
          setErrorBanner(localizedError(err, t));
        }
        await refreshStatus();
      } finally {
        setActionBusy(false);
      }
    },
    [onLibraryUpdated, refreshStatus, t],
  );

  const handleCancelRecovery = useCallback(
    async (runId: string) => {
      setActionBusy(true);
      setErrorBanner(null);
      try {
        await cancelLibrarySyncRecovery(runId);
        await refreshStatus();
      } catch (err) {
        setErrorBanner(localizedError(err, t));
      } finally {
        setActionBusy(false);
      }
    },
    [refreshStatus, t],
  );

  const previewConflicts = useMemo(
    () =>
      stage.kind === "preview"
        ? stage.preview.conflicts.filter(
            (c) => c.requiresDecision && c.allowedChoices.length > 0,
          )
        : [],
    [stage],
  );

  const allConflictsResolved = useMemo(() => {
    if (stage.kind !== "preview") return false;
    return previewConflicts.every((c) => {
      const chosen = decisions[c.conflictId];
      return Boolean(chosen && c.allowedChoices.includes(chosen));
    });
  }, [stage, previewConflicts, decisions]);

  const canConfirmPreview = useMemo(() => {
    if (stage.kind !== "preview") return false;
    if (submitting || stage.staleReason) return false;
    if (!stage.preview.canCommit) return false;
    if (!allConflictsResolved) return false;
    if (stage.preview.requiresUploadConsent && !disclosureChecked) return false;
    return true;
  }, [stage, submitting, allConflictsResolved, disclosureChecked]);

  // Dynamic Option A header per active stage / connection state
  const headerInfo = useMemo(() => {
    if (stage.kind === "checking") {
      return {
        title: t("settings.librarySync.title"),
        subtitle: t("settings.librarySync.checking.title"),
      };
    }
    if (stage.kind === "choose_recovery_mode") {
      return {
        title: t("settings.librarySync.chooseMode.title"),
        subtitle: t("settings.librarySync.chooseMode.subtitle"),
      };
    }
    if (stage.kind === "multiple_libraries") {
      return {
        title: t("settings.librarySync.multipleLibraries.title"),
        subtitle: t("settings.librarySync.multipleLibraries.subtitle"),
      };
    }
    if (stage.kind === "preview") {
      const p = stage.preview;
      if (!p.canCommit && p.missingOriginals.length > 0) {
        return {
          title: t("settings.librarySync.preview.titleBlocked"),
          subtitle: t("settings.librarySync.preview.subtitleBlocked"),
        };
      }
      if (p.scenario === "legacy_local_copy_back") {
        return {
          title: t("settings.librarySync.preview.titleCopy"),
          subtitle: t("settings.librarySync.preview.subtitleCopy"),
        };
      }
      if (p.scenario === "legacy_migrate_to_v2") {
        return {
          title: t("settings.librarySync.preview.titleRecover"),
          subtitle: t("settings.librarySync.preview.subtitleRecover"),
        };
      }
      if (p.scenario === "join_existing_v2") {
        const subtitle =
          p.counts.localBooks === 0
            ? t("settings.librarySync.preview.subtitleJoinEmptyMac", {
                count: p.counts.remoteOrSourceBooks,
              })
            : p.counts.inBoth > 0
              ? t("settings.librarySync.preview.subtitleJoinPopulatedWithOverlap", {
                  local: p.counts.localBooks,
                  remote: p.counts.remoteOrSourceBooks,
                  inBoth: p.counts.inBoth,
                })
              : t("settings.librarySync.preview.subtitleJoinPopulated", {
                  local: p.counts.localBooks,
                  remote: p.counts.remoteOrSourceBooks,
                });
        return {
          title: t("settings.librarySync.preview.titleJoin"),
          subtitle,
        };
      }
      return {
        title: t("settings.librarySync.preview.titleFirstSync"),
        subtitle: t("settings.librarySync.preview.subtitleFirstSync"),
      };
    }
    if (status?.connectedLibrary || status?.pausedAccountInfo) {
      return {
        title: t("settings.librarySync.title"),
        subtitle: t("settings.librarySync.connectedSubtitle"),
      };
    }
    return {
      title: t("settings.librarySync.title"),
      subtitle: t("settings.librarySync.subtitle"),
    };
  }, [stage, status, t]);

  const confirmButtonLabel = useMemo(() => {
    if (stage.kind !== "preview") return "";
    switch (stage.preview.scenario) {
      case "legacy_local_copy_back":
        return t("settings.librarySync.actions.copyToMac");
      case "legacy_migrate_to_v2":
        return t("settings.librarySync.actions.recoverAndSync");
      default:
        return t("settings.librarySync.actions.startSyncing");
    }
  }, [stage, t]);

  const isConnectedOrPaused = Boolean(
    status &&
      status.state !== "off" &&
      status.state !== "disabled" &&
      (status.connectedLibrary || status.pausedAccountInfo),
  );

  const badge = status ? statusBadgeProps(status, t) : null;

  const pendingSummaryText = useMemo(() => {
    const conn = status?.connectedLibrary;
    if (!conn) return t("settings.librarySync.activity.nonePending");
    const parts: string[] = [];
    if (conn.pendingUploads > 0) {
      parts.push(
        t("settings.librarySync.activity.pendingUploads", { count: conn.pendingUploads }),
      );
    }
    if (conn.pendingDownloads > 0) {
      parts.push(
        t("settings.librarySync.activity.pendingDownloads", { count: conn.pendingDownloads }),
      );
    }
    if (conn.pendingCoverDownloads > 0) {
      parts.push(
        t("settings.librarySync.activity.pendingCovers", { count: conn.pendingCoverDownloads }),
      );
    }
    return parts.length > 0 ? parts.join(" · ") : t("settings.librarySync.activity.nonePending");
  }, [status, t]);

  const attentionMessage = useMemo(() => {
    if (!status) return null;
    switch (status.state) {
      case "paused_low_space":
        return t("settings.librarySync.attention.lowSpace");
      case "paused_quota":
        return t("settings.librarySync.attention.quota");
      case "paused_offline":
        return t("settings.librarySync.attention.offline");
      case "paused_unavailable":
        return t("settings.librarySync.attention.unavailable");
      case "paused_account_mismatch":
        if (status.pausedAccountInfo?.requiresFreshSetup) {
          return t("settings.librarySync.attention.unfinishedSetup");
        }
        return status.pausedAccountInfo?.reason === "signed_out"
          ? t("settings.librarySync.attention.signedOut")
          : t("settings.librarySync.attention.accountChanged");
      case "paused_siblings":
        return t("settings.librarySync.attention.siblings");
      case "paused_verification":
        if (status.errorCode === "remote_library_missing") {
          return t("settings.librarySync.attention.remoteLibraryMissing");
        }
        return t("settings.librarySync.attention.verification");
      case "paused_unsupported":
        return t("settings.librarySync.attention.unsupported");
      case "error":
        if (status.errorCode === "cross_destination_history_blocked") {
          return t("settings.librarySync.error.cross_destination_history_blocked");
        }
        return t("settings.librarySync.attention.generic");
      default:
        return null;
    }
  }, [status, t]);

  return (
    <div data-testid="library-sync-settings" className="flex flex-col gap-7">
      {/* Option A Dynamic Section Header */}
      <div className="flex flex-col gap-1">
        <h2 className="text-[22px] font-semibold tracking-[-0.4px] leading-tight text-text-primary">
          {headerInfo.title}
        </h2>
        <p className="text-[14px] text-text-tertiary">{headerInfo.subtitle}</p>
      </div>

      {/* Error Alert Banner */}
      {errorBanner && (
        <div
          role="alert"
          data-testid="library-sync-error-banner"
          className="bg-danger-tint border border-danger/25 rounded-[6px] px-[18px] py-3.5 flex items-center justify-between gap-4"
        >
          <div className="flex items-start gap-2.5 min-w-0">
            <ShieldAlert size={16} className="text-danger shrink-0 mt-0.5" />
            <p className="text-[13px] text-danger leading-[1.45] break-words">{errorBanner}</p>
          </div>
          <Button variant="ghost" size="sm" onClick={() => setErrorBanner(null)}>
            {t("common.dismiss")}
          </Button>
        </div>
      )}

      {/* STAGE 1: CHECKING SPINNER */}
      {stage.kind === "checking" && (
        <section
          data-testid="library-sync-checking"
          className="dawn-inset rounded-[6px] px-5 py-6 flex items-center justify-between gap-4"
        >
          <div className="flex items-center gap-3.5 min-w-0">
            <Loader2 size={20} className="text-accent animate-spin shrink-0" />
            <div className="min-w-0">
              <p className="text-[14px] font-medium text-text-primary">
                {t("settings.librarySync.checking.title")}
              </p>
              <p className="text-[12.5px] text-text-tertiary mt-0.5">
                {t("settings.librarySync.checking.subtitle")}
              </p>
            </div>
          </div>
          <Button variant="secondary" size="sm" onClick={() => void handleCancelFlow()}>
            {t("common.cancel")}
          </Button>
        </section>
      )}

      {/* STAGE 2: CHOOSE RECOVERY MODE (Legacy Copy Back vs Recover & Sync) */}
      {stage.kind === "choose_recovery_mode" && (
        <section
          data-testid="library-sync-choose-mode"
          className="flex flex-col gap-3"
        >
          <SettingsOverline>{t("settings.librarySync.recoveryOverline")}</SettingsOverline>
          <SettingsGroup>
            <SettingsRow
              title={t("settings.librarySync.chooseMode.copyTitle")}
              hint={t("settings.librarySync.chooseMode.copyHint")}
            >
              <Button
                variant="secondary"
                size="sm"
                onClick={() =>
                  void handleRequestPreview({
                    scenario: "legacy_local_copy_back",
                    inspectionHandle: stage.check.inspectionHandle,
                    accountSwitchApproved: stage.accountSwitchApproved,
                  })
                }
              >
                {t("settings.librarySync.actions.previewCopy")}
              </Button>
            </SettingsRow>
            <SettingsRow
              title={t("settings.librarySync.chooseMode.syncTitle")}
              hint={t("settings.librarySync.chooseMode.syncHint")}
            >
              <Button
                variant="primary"
                size="sm"
                data-testid="library-sync-choose-migrate-btn"
                onClick={() =>
                  void handleRequestPreview({
                    scenario: "legacy_migrate_to_v2",
                    inspectionHandle: stage.check.inspectionHandle,
                    accountSwitchApproved: stage.accountSwitchApproved,
                  })
                }
              >
                {t("settings.librarySync.actions.previewSync")}
              </Button>
            </SettingsRow>
          </SettingsGroup>
          <div className="flex justify-end">
            <Button variant="ghost" size="sm" onClick={() => void handleCancelFlow()}>
              {t("common.cancel")}
            </Button>
          </div>
        </section>
      )}

      {/* STAGE 3: MULTIPLE LIBRARIES BLOCKED (Fail-closed, no picker or codes) */}
      {stage.kind === "multiple_libraries" && (
        <section
          role="alert"
          data-testid="library-sync-multiple-libraries"
          className="bg-warning-tint border border-warning/30 rounded-[6px] p-5 flex flex-col gap-4"
        >
          <div className="flex items-start gap-3">
            <AlertTriangle size={18} className="text-warning shrink-0 mt-0.5" />
            <div className="min-w-0 flex flex-col gap-1">
              <p className="text-[14px] font-semibold text-text-primary">
                {t("settings.librarySync.multipleLibraries.title")}
              </p>
              <p className="text-[13px] text-text-secondary leading-[1.55]">
                {t("settings.librarySync.multipleLibraries.body")}
              </p>
            </div>
          </div>
          <div className="flex items-center justify-end gap-2.5">
            <Button variant="ghost" size="sm" onClick={() => void handleCancelFlow()}>
              {t("common.cancel")}
            </Button>
            <Button
              variant="primary"
              size="sm"
              data-testid="library-sync-multiple-recheck-btn"
              onClick={() =>
                void handleCheckIcloud(stage.accountSwitchApproved ? "account_switch" : "auto")
              }
            >
              <RefreshCw size={13.5} />
              <span>{t("settings.librarySync.actions.checkAgain")}</span>
            </Button>
          </div>
        </section>
      )}

      {/* STAGE 4: IN-SETTINGS PREVIEW (Join / Create / Copy-back / Recover / Blocked / Conflicts) */}
      {stage.kind === "preview" && (
        <div data-testid="library-sync-preview" className="flex flex-col gap-6">
          {/* Stale / Changed During Preview Notice */}
          {stage.staleReason && (
            <div
              role="alert"
              data-testid="library-sync-stale-preview"
              className="bg-warning-tint border border-warning/30 rounded-[6px] px-4 py-3.5 flex items-center justify-between gap-4"
            >
              <div className="flex items-start gap-2.5 min-w-0">
                <AlertTriangle size={16} className="text-warning shrink-0 mt-0.5" />
                <div className="min-w-0">
                  <p className="text-[13.5px] font-medium text-text-primary">
                    {t("settings.librarySync.preview.changedDuringPreviewTitle")}
                  </p>
                  <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                    {t("settings.librarySync.preview.changedDuringPreviewBody")}
                  </p>
                </div>
              </div>
              <Button
                variant="secondary"
                size="sm"
                data-testid="library-sync-refresh-preview-btn"
                onClick={() => {
                  if (
                    stage.preview.scenario === "empty_destination" ||
                    stage.preview.scenario === "join_existing_v2"
                  ) {
                    void handleCheckIcloud(
                      stage.accountSwitchApproved ? "account_switch" : "auto",
                    );
                  } else {
                    void handleRequestPreview({
                      scenario: stage.preview.scenario as SyncPreviewScenario,
                      accountSwitchApproved: stage.accountSwitchApproved,
                    });
                  }
                }}
              >
                <RefreshCw size={13.5} />
                <span>{t("settings.librarySync.actions.refreshPreview")}</span>
              </Button>
            </div>
          )}

          {/* Account Switch Notice */}
          {stage.preview.accountSwitchNotice && (
            <div className="bg-accent-tint/60 border border-accent/25 rounded-[6px] px-4 py-3 text-[13px] text-text-primary leading-[1.5]">
              {t("settings.librarySync.preview.accountSwitchNotice")}
            </div>
          )}

          {/* Subsequent Legacy Writes Warning */}
          {stage.preview.subsequentLegacyWritesCount > 0 && (
            <div className="bg-warning-tint border border-warning/25 rounded-[6px] px-4 py-3 flex items-start gap-2.5">
              <AlertTriangle size={16} className="text-warning shrink-0 mt-0.5" />
              <p className="text-[12.5px] text-text-secondary leading-[1.5]">
                {t("settings.librarySync.preview.subsequentLegacyWrites", {
                  count: stage.preview.subsequentLegacyWritesCount,
                })}
              </p>
            </div>
          )}

          {/* Real Preview Counts */}
          <section className="flex flex-col gap-2.5">
            <SettingsOverline>{t("settings.librarySync.previewSummaryOverline")}</SettingsOverline>
            {stage.preview.scenario === "empty_destination" ? (
              <div className="dawn-inset rounded-[6px] p-4 grid grid-cols-2 gap-4">
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricBooksToUpload")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.toUpload}
                  </p>
                </div>
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricToDownload")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.toDownload}
                  </p>
                </div>
              </div>
            ) : stage.preview.scenario === "join_existing_v2" &&
              stage.preview.counts.localBooks === 0 ? (
              <div className="dawn-inset rounded-[6px] p-4 grid grid-cols-3 gap-4">
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricInIcloud")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.remoteOrSourceBooks}
                  </p>
                </div>
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricOnMac")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.localBooks}
                  </p>
                </div>
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricToDownload")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.toDownload}
                  </p>
                </div>
              </div>
            ) : stage.preview.scenario === "join_existing_v2" ? (
              <div className="dawn-inset rounded-[6px] p-4 grid grid-cols-2 sm:grid-cols-4 gap-4">
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricBooksAfterSync")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.totalBooksAfter}
                  </p>
                </div>
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricToUpload")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.toUpload}
                  </p>
                </div>
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricToDownload")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.toDownload}
                  </p>
                </div>
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricInBoth")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.inBoth}
                  </p>
                </div>
              </div>
            ) : (
              <div className="dawn-inset rounded-[6px] p-4 grid grid-cols-2 sm:grid-cols-3 gap-4">
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricTotalAfter")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.totalBooksAfter}
                  </p>
                </div>
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricOnMac")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.localBooks}
                  </p>
                </div>
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricInIcloud")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.remoteOrSourceBooks}
                  </p>
                </div>
                {stage.preview.scenario !== "legacy_local_copy_back" && (
                  <div>
                    <p className="text-[11.5px] text-text-tertiary">
                      {t("settings.librarySync.preview.metricToUpload")}
                    </p>
                    <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                      {stage.preview.counts.toUpload}
                    </p>
                  </div>
                )}
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricToDownload")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.toDownload}
                  </p>
                </div>
                <div>
                  <p className="text-[11.5px] text-text-tertiary">
                    {t("settings.librarySync.preview.metricInBoth")}
                  </p>
                  <p className="text-[19px] font-semibold text-text-primary tabular-nums mt-0.5">
                    {stage.preview.counts.inBoth}
                  </p>
                </div>
              </div>
            )}

            {(stage.preview.counts.staleDeletedBooksSuppressed > 0 ||
              stage.preview.counts.provenLocalUnpublishedEdits > 0 ||
              stage.preview.alreadyMigratedRepeatJoin ||
              stage.preview.scenario === "legacy_local_copy_back" ||
              stage.preview.scenario === "legacy_migrate_to_v2") && (
              <div className="flex flex-col gap-1 text-[12.5px] text-text-tertiary leading-[1.45]">
                {stage.preview.alreadyMigratedRepeatJoin && (
                  <p>{t("settings.librarySync.preview.repeatJoinNote")}</p>
                )}
                {(stage.preview.scenario === "legacy_local_copy_back" ||
                  stage.preview.scenario === "legacy_migrate_to_v2") && (
                  <>
                    <p>{t("settings.librarySync.preview.recoveryBackupNote")}</p>
                    <p>{t("settings.librarySync.preview.recoveryPauseOldClientsNote")}</p>
                  </>
                )}
                {stage.preview.counts.staleDeletedBooksSuppressed > 0 && (
                  <p>
                    {t("settings.librarySync.preview.staleDeletedNote", {
                      count: stage.preview.counts.staleDeletedBooksSuppressed,
                    })}
                  </p>
                )}
                {stage.preview.counts.provenLocalUnpublishedEdits > 0 && (
                  <p>
                    {t("settings.librarySync.preview.offlineEditsNote", {
                      count: stage.preview.counts.provenLocalUnpublishedEdits,
                    })}
                  </p>
                )}
              </div>
            )}
          </section>

          {/* Missing / Waiting Originals */}
          {stage.preview.missingOriginals.length > 0 && (
            <section
              data-testid="library-sync-missing-originals"
              className="flex flex-col gap-2.5"
            >
              <SettingsOverline>{t("settings.librarySync.originalsOverline")}</SettingsOverline>
              <SettingsGroup>
                {stage.preview.missingOriginals.map((item) => {
                  const statusTone =
                    item.status === "waiting" ? "warning" : "danger";
                  const statusKey =
                    item.status === "waiting"
                      ? "settings.librarySync.originalStatus.waiting"
                      : item.status === "missing"
                        ? "settings.librarySync.originalStatus.missing"
                        : "settings.librarySync.originalStatus.unavailable";
                  return (
                    <SettingsRow
                      key={item.bookId}
                      title={item.title}
                      hint={item.author ?? undefined}
                    >
                      <StatusBadge tone={statusTone} label={t(statusKey)} />
                    </SettingsRow>
                  );
                })}
              </SettingsGroup>
              {stage.preview.missingOriginals.some((m) => m.status === "waiting") && (
                <div className="flex justify-start">
                  <Button
                    variant="secondary"
                    size="sm"
                    data-testid="library-sync-download-originals-btn"
                    onClick={() =>
                      void handleRequestPreview({
                        scenario: stage.preview.scenario as SyncPreviewScenario,
                        inspectionHandle: stage.inspectionHandle,
                        accountSwitchApproved: stage.accountSwitchApproved,
                        materializeEvicted: true,
                      })
                    }
                  >
                    <RefreshCw size={13.5} />
                    <span>{t("settings.librarySync.actions.downloadOriginals")}</span>
                  </Button>
                </div>
              )}
            </section>
          )}

          {/* Blockers */}
          {stage.preview.blockers.length > 0 && (
            <section data-testid="library-sync-blockers" className="flex flex-col gap-2.5">
              <SettingsOverline>{t("settings.librarySync.blockersOverline")}</SettingsOverline>
              <div className="flex flex-col gap-2.5">
                {stage.preview.blockers.map((blocker, idx) => {
                  const { titleKey, bodyKey } = blockerTranslationKeys(blocker.code);

                  return (
                    <div
                      key={`${blocker.code}-${idx}`}
                      className="bg-danger-tint/70 border border-danger/25 rounded-[6px] px-4 py-3.5 flex flex-col gap-2"
                    >
                      <div className="flex items-start gap-2.5">
                        <ShieldAlert size={16} className="text-danger shrink-0 mt-0.5" />
                        <div className="min-w-0 flex-1">
                          <p className="text-[13.5px] font-medium text-text-primary">
                            {t(titleKey)}
                          </p>
                          <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                            {t(bodyKey)}
                          </p>
                          {blocker.affectedItems.length > 0 && (
                            <ul className="mt-2 list-disc list-inside text-[12.5px] text-text-secondary space-y-0.5">
                              {blocker.affectedItems.map((name, i) => (
                                <li key={`${name}-${i}`}>{name}</li>
                              ))}
                            </ul>
                          )}
                        </div>
                      </div>

                      {blocker.code === "multiple_incompatible_baselines" &&
                        blocker.candidateIds.length > 0 && (
                          <div className="pl-6 flex flex-wrap items-center gap-2 pt-1">
                            {blocker.candidateIds.map((cid, cIdx) => (
                              <Button
                                key={cid}
                                variant={selectedBaselineId === cid ? "tonal" : "secondary"}
                                size="sm"
                                onClick={() => {
                                  setSelectedBaselineId(cid);
                                  void handleRequestPreview({
                                    scenario: stage.preview.scenario as SyncPreviewScenario,
                                    inspectionHandle: stage.inspectionHandle,
                                    explicitBaselineId: cid,
                                    accountSwitchApproved: stage.accountSwitchApproved,
                                  });
                                }}
                              >
                                {t("settings.librarySync.baselineOption", {
                                  index: cIdx + 1,
                                })}
                              </Button>
                            ))}
                          </div>
                        )}
                    </div>
                  );
                })}
              </div>
              {(stage.preview.hasRetryableEvictedItems ||
                stage.preview.blockers.some((b) => b.retryable)) &&
                !stage.preview.missingOriginals.some((m) => m.status === "waiting") && (
                  <div className="flex justify-start">
                    <Button
                      variant="secondary"
                      size="sm"
                      data-testid="library-sync-check-again-btn"
                      onClick={() =>
                        void handleRequestPreview({
                          scenario: stage.preview.scenario as SyncPreviewScenario,
                          inspectionHandle: stage.inspectionHandle,
                          accountSwitchApproved: stage.accountSwitchApproved,
                          materializeEvicted: stage.preview.hasRetryableEvictedItems,
                        })
                      }
                    >
                      <RefreshCw size={13.5} />
                      <span>
                        {stage.preview.hasRetryableEvictedItems
                          ? t("settings.librarySync.actions.downloadOriginals")
                          : t("settings.librarySync.actions.checkAgain")}
                      </span>
                    </Button>
                  </div>
                )}
            </section>
          )}

          {/* Inline Conflict Resolution ("Review a difference" — Option A) */}
          {previewConflicts.length > 0 && (
            <section
              data-testid="library-sync-conflicts"
              className="flex flex-col gap-2.5"
            >
              <SettingsOverline>{t("settings.librarySync.conflictsOverline")}</SettingsOverline>
              <p className="text-[13px] text-text-secondary">
                {t("settings.librarySync.conflict.subtitle", {
                  count: previewConflicts.length,
                })}
              </p>
              <div className="flex flex-col gap-3">
                {previewConflicts.map((conflict) => {
                  const chosen = decisions[conflict.conflictId];
                  const domainKey = `settings.librarySync.domain.${conflict.domain}`;
                  const translatedDomain = t(domainKey);
                  const domainLabel =
                    translatedDomain !== domainKey
                      ? translatedDomain
                      : t("settings.librarySync.conflict.heading");
                  const fieldKey = conflict.field
                    ? `settings.librarySync.field.${conflict.field}`
                    : "";
                  const translatedField = fieldKey ? t(fieldKey) : "";
                  const fieldLabel =
                    fieldKey && translatedField !== fieldKey ? translatedField : null;
                  const baseTitle =
                    conflict.bookTitle && conflict.itemLabel
                      ? `${conflict.bookTitle} · ${conflict.itemLabel}`
                      : conflict.bookTitle ?? conflict.itemLabel ?? domainLabel;
                  const titleText =
                    conflict.domain === "reading_state" || !fieldLabel
                      ? baseTitle
                      : `${baseTitle} — ${fieldLabel}`;
                  const localVal = formatConflictValue(conflict, "local", t);
                  const remoteVal = formatConflictValue(conflict, "remote", t);
                  return (
                    <fieldset
                      key={conflict.conflictId}
                      data-conflict-id={conflict.conflictId}
                      className="dawn-inset rounded-[6px] p-4 flex flex-col gap-3 border border-border-subtle"
                    >
                      <legend className="sr-only">{titleText}</legend>
                      <div className="flex flex-col gap-0.5">
                        <p className="text-[14px] font-semibold text-text-primary">
                          {titleText}
                        </p>
                        {conflict.bookAuthor && (
                          <p className="text-[12.5px] text-text-tertiary">
                            {conflict.bookAuthor}
                          </p>
                        )}
                        <p className="text-[12.5px] text-text-secondary mt-1">
                          {t("settings.librarySync.conflict.thisMacLabel", {
                            summary: localVal,
                          })}{" "}
                          ·{" "}
                          {t("settings.librarySync.conflict.icloudLabel", {
                            summary: remoteVal,
                          })}
                        </p>
                      </div>

                      <div className="flex flex-col gap-2" role="radiogroup" aria-label={titleText}>
                        {conflict.allowedChoices.map((choice) => {
                          const inputId = `conflict-${conflict.conflictId}-${choice}`;
                          const checked = chosen === choice;
                          return (
                            <label
                              key={choice}
                              htmlFor={inputId}
                              className={`flex items-center gap-2.5 px-3 py-2.5 rounded-[6px] border cursor-pointer transition-colors ${
                                checked
                                  ? "border-accent bg-accent-tint/50 text-text-primary"
                                  : "border-border-subtle bg-surface-solid/60 text-text-secondary hover:bg-surface-hover"
                              }`}
                            >
                              <input
                                id={inputId}
                                type="radio"
                                name={`conflict-${conflict.conflictId}`}
                                value={choice}
                                checked={checked}
                                onChange={() =>
                                  setDecisions((prev) => ({
                                    ...prev,
                                    [conflict.conflictId]: choice,
                                  }))
                                }
                                className="accent-accent"
                              />
                              <span className="text-[13px] font-medium text-text-primary">
                                {conflictChoiceLabel(conflict, choice, t)}
                              </span>
                            </label>
                          );
                        })}
                      </div>
                    </fieldset>
                  );
                })}
              </div>
            </section>
          )}

          {/* Mandatory Managed-Storage Disclosure (NEVER shown for local-only copy-back) */}
          {stage.preview.requiresUploadConsent && (
            <section
              data-testid="library-sync-disclosure"
              className="bg-surface-solid border border-border-default rounded-[6px] p-4 flex flex-col gap-3"
            >
              <p className="text-[13px] font-semibold text-text-primary">
                {t("settings.librarySync.preview.disclosureTitle")}
              </p>
              <div className="flex flex-col gap-1.5 text-[12.5px] text-text-secondary leading-[1.5]">
                <p>{t("settings.librarySync.preview.disclosureScope")}</p>
                <p>{t("settings.librarySync.preview.disclosureLocalOnly")}</p>
                <p>{t("settings.librarySync.preview.disclosureDeleteWarning")}</p>
              </div>
              <p
                data-testid="library-sync-disclosure-text"
                className="text-[12.5px] text-text-secondary leading-[1.55] pt-1 border-t border-border-subtle"
              >
                {t("settings.librarySync.preview.disclosureText")}
              </p>
              <label
                htmlFor="library-sync-disclosure-checkbox"
                className="flex items-start gap-2.5 cursor-pointer pt-1"
              >
                <input
                  id="library-sync-disclosure-checkbox"
                  type="checkbox"
                  checked={disclosureChecked}
                  onChange={(e) => setDisclosureChecked(e.target.checked)}
                  className="mt-0.5 accent-accent"
                />
                <span className="text-[13px] text-text-primary leading-[1.45]">
                  {t("settings.librarySync.preview.disclosureAckLabel")}
                </span>
              </label>
            </section>
          )}

          {/* Preview Footer Actions */}
          <div className="flex items-center justify-end gap-2.5 pt-1">
            <Button
              variant="secondary"
              size="sm"
              disabled={submitting}
              onClick={() => void handleCancelFlow()}
            >
              {t("common.cancel")}
            </Button>
            <Button
              variant="primary"
              size="sm"
              data-testid="library-sync-confirm-btn"
              disabled={!canConfirmPreview}
              onClick={() => void handleConfirmPreview()}
            >
              {submitting && <Loader2 size={13.5} className="animate-spin" />}
              <span>{confirmButtonLabel}</span>
            </Button>
          </div>
        </div>
      )}

      {/* STAGE 0 (IDLE): OFF STATE OR CONNECTED / ATTENTION STATES */}
      {stage.kind === "idle" && status && (
        <>
          {/* Interrupted Recovery Card (persists until finished or restored) */}
          {status.recovery.incompleteRun && (
            <section
              data-testid="library-sync-incomplete-recovery"
              className="bg-warning-tint border border-warning/30 rounded-[6px] p-4 flex flex-col gap-3"
            >
              <div className="flex items-start gap-2.5">
                <AlertTriangle size={17} className="text-warning shrink-0 mt-0.5" />
                <div className="min-w-0">
                  <p className="text-[14px] font-semibold text-text-primary">
                    {t("settings.librarySync.recovery.launchResumeTitle")}
                  </p>
                  <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.5]">
                    {t("settings.librarySync.recovery.launchResumeBody")}
                  </p>
                </div>
              </div>
              <div className="flex flex-wrap items-center gap-2 pl-6">
                {status.recovery.incompleteRun.canResume && (
                  <Button
                    variant="primary"
                    size="sm"
                    disabled={actionBusy}
                    onClick={() =>
                      void handleResumeRecovery(status.recovery.incompleteRun!.runId)
                    }
                  >
                    {t("settings.librarySync.actions.resumeRecovery")}
                  </Button>
                )}
                {status.recovery.incompleteRun.canRollback && (
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={actionBusy}
                    onClick={() =>
                      void handleRollbackRecovery(status.recovery.incompleteRun!.runId)
                    }
                  >
                    <RotateCcw size={13.5} />
                    <span>{t("settings.librarySync.actions.restoreBackup")}</span>
                  </Button>
                )}
                {status.recovery.incompleteRun.canCancel && (
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={actionBusy}
                    onClick={() =>
                      void handleCancelRecovery(status.recovery.incompleteRun!.runId)
                    }
                  >
                    {t("settings.librarySync.actions.cancelRecovery")}
                  </Button>
                )}
              </div>
            </section>
          )}

          {/* Copy-Back Complete Card */}
          {copyCompleteResult && (
            <section
              data-testid="library-sync-copy-complete"
              className="bg-success-tint border border-success/25 rounded-[6px] p-4 flex items-center justify-between gap-4"
            >
              <div className="flex items-start gap-2.5 min-w-0">
                <CheckCircle2 size={17} className="text-success shrink-0 mt-0.5" />
                <div className="min-w-0">
                  <p className="text-[14px] font-semibold text-text-primary">
                    {t("settings.librarySync.recovery.copyCompleteTitle")}
                  </p>
                  <p className="text-[12.5px] text-text-secondary mt-0.5">
                    {t("settings.librarySync.recovery.copyCompleteBody", {
                      count: copyCompleteResult.totalLocalBooks,
                    })}
                  </p>
                </div>
              </div>
              {copyCompleteResult.hasVerifiedBackup && (
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={actionBusy}
                  onClick={() => void handleRollbackRecovery(copyCompleteResult.runId)}
                >
                  <RotateCcw size={13.5} />
                  <span>{t("settings.librarySync.actions.restoreBackup")}</span>
                </Button>
              )}
            </section>
          )}

          {/* Stale Rollback Warning ("Newer changes are on this Mac") */}
          {staleRollbackBlocked && (
            <section
              role="alert"
              data-testid="library-sync-stale-rollback"
              className="bg-warning-tint border border-warning/30 rounded-[6px] p-4 flex items-start gap-2.5"
            >
              <AlertTriangle size={16} className="text-warning shrink-0 mt-0.5" />
              <div className="min-w-0">
                <p className="text-[13.5px] font-semibold text-text-primary">
                  {t("settings.librarySync.recovery.staleRollbackTitle")}
                </p>
                <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.5]">
                  {t("settings.librarySync.recovery.staleRollbackBody")}
                </p>
              </div>
            </section>
          )}

          {recoveryNotice && (
            <div className="bg-success-tint border border-success/25 rounded-[6px] px-4 py-3 text-[13px] text-text-primary flex items-center gap-2">
              <CheckCircle2 size={15} className="text-success shrink-0" />
              <span>{recoveryNotice}</span>
            </div>
          )}

          {/* Persistent Recovery Re-entry Card when Off + Missing Books / Legacy Evidence */}
          {!isConnectedOrPaused &&
            !status.recovery.incompleteRun &&
            status.recovery.needsAttention && (
              <section
                data-testid="library-sync-recovery-banner"
                className="bg-warning-tint border border-warning/25 rounded-[6px] p-4 flex items-center justify-between gap-4"
              >
                <div className="flex items-start gap-2.5 min-w-0">
                  <AlertTriangle size={17} className="text-warning shrink-0 mt-0.5" />
                  <div className="min-w-0">
                    <p className="text-[14px] font-semibold text-text-primary">
                      {t("settings.librarySync.recovery.launchMissingTitle")}
                    </p>
                    <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                      {status.recovery.missingBookCount > 0
                        ? t("settings.librarySync.recovery.launchMissingBody", {
                            missing: status.recovery.missingBookCount,
                            total: status.recovery.totalLocalBooks,
                          })
                        : t("settings.librarySync.recovery.launchLegacyBody")}
                    </p>
                  </div>
                </div>
                <Button
                  variant="primary"
                  size="sm"
                  onClick={() => void handleCheckIcloud("recovery_only")}
                >
                  {t("settings.librarySync.actions.checkIcloud")}
                </Button>
              </section>
            )}

          {/* OFF STATE */}
          {!isConnectedOrPaused && (
            <section data-testid="library-sync-off" className="flex flex-col gap-2.5">
              <SettingsOverline>{t("settings.librarySync.providerOverline")}</SettingsOverline>
              <SettingsGroup>
                <SettingsRow
                  title={t("settings.librarySync.icloudDriveRow")}
                  hint={t("settings.librarySync.icloudDriveOffHint")}
                >
                  <StatusBadge tone="neutral" label={t("settings.librarySync.status.off")} />
                  <Button
                    variant="primary"
                    size="sm"
                    data-testid="library-sync-check-btn"
                    onClick={() => void handleCheckIcloud("auto")}
                  >
                    {t("settings.librarySync.actions.checkIcloud")}
                  </Button>
                </SettingsRow>
              </SettingsGroup>
              <p className="text-[12.5px] text-text-tertiary leading-[1.5]">
                {t("settings.librarySync.offFootnote")}
              </p>

              {/* Show Restore Backup option if lastCompletedRecovery has verified backup and copyCompleteResult isn't already showing */}
              {!copyCompleteResult &&
                status.recovery.lastCompletedRecovery?.hasVerifiedBackup && (
                  <div className="pt-2 flex justify-start">
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={actionBusy}
                      onClick={() =>
                        void handleRollbackRecovery(
                          status.recovery.lastCompletedRecovery!.runId,
                        )
                      }
                    >
                      <RotateCcw size={13.5} />
                      <span>{t("settings.librarySync.actions.restoreBackup")}</span>
                    </Button>
                  </div>
                )}
            </section>
          )}

          {/* CONNECTED / ATTENTION STATES */}
          {isConnectedOrPaused && (
            <>
              <section
                data-testid="library-sync-connected"
                className="flex flex-col gap-3"
              >
                <SettingsOverline>{t("settings.librarySync.providerOverline")}</SettingsOverline>
                <SettingsGroup>
                  <SettingsRow
                    title={t("settings.librarySync.icloudDriveRow")}
                    hint={
                      status.state === "up_to_date" ||
                      status.state === "syncing" ||
                      status.state === "pending_confirmation"
                        ? t("settings.librarySync.icloudDriveConnectedHint")
                        : undefined
                    }
                  >
                    {badge && (
                      <StatusBadge
                        tone={badge.tone}
                        label={badge.label}
                        pulse={badge.pulse}
                      />
                    )}
                    {status.state === "paused_account_mismatch" ? (
                      status.pausedAccountInfo?.requiresFreshSetup ? (
                        <Button
                          variant="primary"
                          size="sm"
                          data-testid="library-sync-reapproval-disconnect-btn"
                          disabled={actionBusy}
                          onClick={() => void handleOpenDisconnectModal()}
                        >
                          {t("settings.librarySync.actions.disconnectOpen")}
                        </Button>
                      ) : sameAccountResumable ? (
                        <Button
                          variant="primary"
                          size="sm"
                          disabled={actionBusy}
                          onClick={() => void handleResumeSameAccount()}
                        >
                          {t("settings.librarySync.actions.resumeSync")}
                        </Button>
                      ) : (
                        <Button
                          variant="primary"
                          size="sm"
                          disabled={actionBusy}
                          onClick={() => void handleCheckIcloud("auto")}
                        >
                          {t("settings.librarySync.actions.checkIcloud")}
                        </Button>
                      )
                    ) : status.state === "up_to_date" || status.state === "syncing" ? (
                      <Button
                        variant="secondary"
                        size="sm"
                        disabled={actionBusy}
                        onClick={() => void handleSyncNow()}
                      >
                        <RefreshCw
                          size={13.5}
                          className={actionBusy || status.state === "syncing" ? "animate-spin" : ""}
                        />
                        <span>{t("settings.librarySync.actions.syncNow")}</span>
                      </Button>
                    ) : (
                      <Button
                        variant="primary"
                        size="sm"
                        disabled={actionBusy}
                        onClick={() => void handleRetrySync()}
                      >
                        <RefreshCw size={13.5} className={actionBusy ? "animate-spin" : ""} />
                        <span>{t("settings.librarySync.actions.retry")}</span>
                      </Button>
                    )}
                  </SettingsRow>
                </SettingsGroup>

                {/* Attention Card */}
                {attentionMessage && (
                  <div
                    role="status"
                    data-testid="library-sync-attention"
                    className={`rounded-[6px] px-4 py-3.5 flex flex-col gap-2.5 border ${
                      status.state === "paused_offline"
                        ? "bg-surface-solid border-border-subtle"
                        : status.state === "paused_quota" ||
                            status.state === "paused_account_mismatch" ||
                            status.state === "paused_verification" ||
                            status.state === "paused_unsupported" ||
                            status.state === "error"
                          ? "bg-danger-tint/70 border-danger/25"
                          : "bg-warning-tint border-warning/25"
                    }`}
                  >
                    <div className="flex items-start gap-2.5">
                      {status.state === "paused_offline" ? (
                        <CloudOff size={16} className="text-text-secondary shrink-0 mt-0.5" />
                      ) : status.state === "paused_low_space" ? (
                        <HardDrive size={16} className="text-warning shrink-0 mt-0.5" />
                      ) : (
                        <AlertTriangle
                          size={16}
                          className={`shrink-0 mt-0.5 ${
                            status.state === "paused_low_space" ||
                            status.state === "paused_unavailable" ||
                            status.state === "paused_siblings"
                              ? "text-warning"
                              : "text-danger"
                          }`}
                        />
                      )}
                      <div className="min-w-0 flex-1 flex flex-col gap-1">
                        <p className="text-[13px] text-text-primary leading-[1.5]">
                          {attentionMessage}
                        </p>
                        {status.pausedAccountInfo &&
                          status.pausedAccountInfo.pendingUploadCount > 0 && (
                            <p className="text-[12.5px] text-text-secondary">
                              {t("settings.librarySync.attention.pendingOnPreviousAccount", {
                                count: status.pausedAccountInfo.pendingUploadCount,
                              })}
                            </p>
                          )}
                      </div>
                    </div>

                    {status.state === "paused_account_mismatch" &&
                      !status.pausedAccountInfo?.requiresFreshSetup && (
                        <div className="pl-6 flex flex-wrap items-center gap-2">
                          <Button
                            variant="secondary"
                            size="sm"
                            onClick={() => setConfirmModal("switch_account")}
                          >
                            {t("settings.librarySync.actions.switchAccount")}
                          </Button>
                        </div>
                      )}
                  </div>
                )}
              </section>

              {/* Activity & Progress Rows */}
              {status.connectedLibrary && (
                <section className="flex flex-col gap-2.5">
                  <SettingsOverline>{t("settings.librarySync.activityOverline")}</SettingsOverline>
                  <SettingsGroup>
                    <SettingsRow title={t("settings.librarySync.activity.lastVerified")}>
                      <span
                        data-testid="library-sync-last-verified"
                        className="text-[13px] text-text-secondary"
                      >
                        {formatVerifiedTimestamp(
                          status.connectedLibrary.lastVerifiedSyncAt,
                          t("settings.librarySync.activity.notYetVerified"),
                        )}
                      </span>
                    </SettingsRow>
                    <SettingsRow title={t("settings.librarySync.activity.onThisMac")}>
                      <span className="text-[13px] text-text-secondary tabular-nums">
                        {t("settings.librarySync.activity.booksReady", {
                          available: status.connectedLibrary.availableOfflineBooks,
                          total: status.connectedLibrary.totalBooks,
                        })}
                      </span>
                    </SettingsRow>
                    <SettingsRow title={t("settings.librarySync.activity.pendingTransfers")}>
                      <span
                        data-testid="library-sync-pending-summary"
                        className="text-[13px] text-text-secondary tabular-nums"
                      >
                        {pendingSummaryText}
                      </span>
                    </SettingsRow>
                  </SettingsGroup>
                </section>
              )}

              {/* Books Needing Retry */}
              {status.connectedLibrary &&
                status.connectedLibrary.failedDownloads.length > 0 && (
                  <section
                    data-testid="library-sync-failed-books"
                    className="flex flex-col gap-2.5"
                  >
                    <SettingsOverline>
                      {t("settings.librarySync.retryBooksOverline")}
                    </SettingsOverline>
                    <SettingsGroup>
                      {status.connectedLibrary.failedDownloads.map((item) => {
                        const reasonKey = `settings.librarySync.downloadError.${item.errorCode}`;
                        const translated = t(reasonKey);
                        const reasonLabel =
                          translated !== reasonKey
                            ? translated
                            : t("settings.librarySync.downloadError.retry_required");
                        return (
                          <SettingsRow
                            key={item.bookId}
                            title={item.title}
                            hint={reasonLabel}
                          >
                            <Button
                              variant="secondary"
                              size="sm"
                              disabled={retryingBookId === item.bookId}
                              onClick={() => void handleRetryBook(item.bookId)}
                            >
                              {retryingBookId === item.bookId ? (
                                <Loader2 size={13.5} className="animate-spin" />
                              ) : (
                                <RefreshCw size={13.5} />
                              )}
                              <span>{t("settings.librarySync.actions.retry")}</span>
                            </Button>
                          </SettingsRow>
                        );
                      })}
                    </SettingsGroup>
                  </section>
                )}

              {/* Disconnect & Eligible Backup Restore Row */}
              <section className="flex flex-col gap-2.5">
                <SettingsOverline>{t("settings.librarySync.thisMacOverline")}</SettingsOverline>
                <SettingsGroup>
                  <SettingsRow
                    title={t("settings.librarySync.disconnectRow.title")}
                    hint={t("settings.librarySync.disconnectRow.hint")}
                  >
                    <Button
                      variant="secondary"
                      size="sm"
                      data-testid="library-sync-disconnect-open-btn"
                      onClick={() => void handleOpenDisconnectModal()}
                    >
                      <Cloud size={13.5} className="text-text-secondary" />
                      <span>{t("settings.librarySync.actions.disconnectOpen")}</span>
                    </Button>
                  </SettingsRow>
                  {!copyCompleteResult &&
                    !status.recovery.incompleteRun &&
                    status.recovery.lastCompletedRecovery?.hasVerifiedBackup && (
                      <SettingsRow
                        title={t("settings.librarySync.actions.restoreBackup")}
                        hint={t("settings.librarySync.preview.recoveryBackupNote")}
                      >
                        <Button
                          variant="secondary"
                          size="sm"
                          data-testid="library-sync-restore-backup-btn"
                          disabled={actionBusy}
                          onClick={() =>
                            void handleRollbackRecovery(
                              status.recovery.lastCompletedRecovery!.runId,
                            )
                          }
                        >
                          <RotateCcw size={13.5} />
                          <span>{t("settings.librarySync.actions.restoreBackup")}</span>
                        </Button>
                      </SettingsRow>
                    )}
                </SettingsGroup>
              </section>
            </>
          )}
        </>
      )}

      {/* Short Confirmation Dialog: Disconnect */}
      <ConfirmModal
        open={confirmModal === "disconnect"}
        testId="library-sync-disconnect-dialog"
        title={t("settings.librarySync.disconnectDialog.title")}
        body={(() => {
          const pendingUploads =
            status?.connectedLibrary?.pendingUploads ??
            status?.pausedAccountInfo?.pendingUploadCount ??
            0;
          const pendingDownloads = status?.connectedLibrary?.pendingDownloads ?? 0;
          if (pendingUploads > 0 && pendingDownloads > 0) {
            return t("settings.librarySync.disconnectDialog.bodyPending", {
              uploads: pendingUploads,
              downloads: pendingDownloads,
            });
          }
          if (pendingUploads > 0) {
            return t("settings.librarySync.disconnectDialog.bodyPendingUploadsOnly", {
              uploads: pendingUploads,
            });
          }
          if (pendingDownloads > 0) {
            return t("settings.librarySync.disconnectDialog.bodyPendingDownloadsOnly", {
              downloads: pendingDownloads,
            });
          }
          return t("settings.librarySync.disconnectDialog.bodyClean");
        })()}
        cancelLabel={t("common.cancel")}
        confirmLabel={t("settings.librarySync.actions.disconnectConfirm")}
        busy={actionBusy}
        onCancel={() => setConfirmModal(null)}
        onConfirm={() => void handleDisconnectConfirm()}
      />

      {/* Short Confirmation Dialog: Switch Apple Account */}
      <ConfirmModal
        open={confirmModal === "switch_account"}
        testId="library-sync-switch-account-dialog"
        title={t("settings.librarySync.switchAccountDialog.title")}
        body={t("settings.librarySync.switchAccountDialog.body")}
        warning={
          status?.pausedAccountInfo?.hasUnresolvedStage
            ? t("settings.librarySync.switchAccountDialog.unresolvedWarning")
            : null
        }
        cancelLabel={t("common.cancel")}
        confirmLabel={t("settings.librarySync.actions.checkCurrentAccount")}
        confirmDisabled={Boolean(status?.pausedAccountInfo?.hasUnresolvedStage)}
        busy={actionBusy}
        onCancel={() => setConfirmModal(null)}
        onConfirm={() => {
          setConfirmModal(null);
          void handleCheckIcloud("account_switch");
        }}
      />
    </div>
  );
}
