import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import {
  AlertTriangle,
  Archive,
  ArrowRight,
  ArrowUpCircle,
  BookOpen,
  CheckCircle2,
  Clock,
  Cloud,
  CloudDownload,
  CloudOff,
  CloudUpload,
  Eye,
  GitBranch,
  HardDrive,
  Laptop,
  Loader2,
  RefreshCw,
  RotateCcw,
  ShieldAlert,
  ShieldCheck,
  Trash2,
  Unplug,
  User,
  UserX,
  WifiOff,
  X,
} from "lucide-react";
import {
  PROVIDER_MANAGED_DISCLOSURE_ID,
  cancelLegacyLibraryResetPreview,
  cancelLibrarySyncPreview,
  cancelLibrarySyncRecovery,
  checkIcloudLibrary,
  confirmLegacyLibraryReset,
  confirmLibrarySync,
  disconnectLibrarySync,
  dismissLegacyLibraryReset,
  extractSyncErrorCode,
  getLibrarySyncStatus,
  onLibrarySyncStatusChanged,
  previewLegacyLibraryReset,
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
  type LegacyResetPreviewView,
  type LibrarySyncStatusSnapshot,
  type PreviewConflictItem,
  type SyncPreviewScenario,
  type SyncPreviewView,
} from "../../platform/sync";
import Button from "../ui/Button";
import { StatusBadge } from "../ui/Badge";
import { SettingsGroup, SettingsOverline, SettingsRow } from "../ui/SettingsRow";

export type LibrarySyncInitialAction = "check_recovery" | "resume_recovery" | null;

type LegacyRecoveryMode =
  | "legacy_migrate_to_v2"
  | "legacy_local_copy_back"
  | "fresh_start_from_mac";
type LegacyChoice = { check: CheckIcloudResult; selectedMode?: LegacyRecoveryMode };
type CheckMode = "auto" | "recovery_only" | "account_switch";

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
  | { kind: "multiple_libraries"; accountSwitchApproved: boolean; checkMode: CheckMode }
  | {
      kind: "preview";
      preview: SyncPreviewView | null;
      loadingPreview: boolean;
      previewError: string | null;
      inspectionHandle: string | null;
      accountSwitchApproved: boolean;
      staleReason: boolean;
      checkMode: CheckMode;
      legacyChoice: LegacyChoice | null;
    };

type ConfirmModalKind =
  | "disconnect"
  | "switch_account"
  | "fresh_start_upload"
  | "legacy_reset"
  | null;

function isFatalLegacyPreviewError(code: string | null): boolean {
  return (
    code === "cancelled" ||
    code === "account_mismatch" ||
    code === "account_signed_out" ||
    code === "stale_preview" ||
    code === "invalid_preview_handle" ||
    code === "worker_already_active"
  );
}

/**
 * Only reading-position and highlight-note diffs on v2 sync scenarios that
 * explicitly permit `keep_both_as_conflict` are auto-kept during setup.
 * Book metadata, highlight color, vocab schedule, collections, chats,
 * DeletedInBaselineWithLocalEdit, AnchorMismatch, and EVERY conflict under
 * `legacy_local_copy_back` must always require an explicit user choice.
 */
function isAutoKeepBothConflict(
  scenario: string,
  conflict: PreviewConflictItem,
): boolean {
  if (scenario !== "join_existing_v2" && scenario !== "legacy_migrate_to_v2") {
    return false;
  }
  if (!conflict.requiresDecision || conflict.allowedChoices.length === 0) {
    return false;
  }
  if (!conflict.allowedChoices.includes("keep_both_as_conflict")) {
    return false;
  }
  if (
    conflict.kind !== "ambiguous_field_difference" &&
    conflict.kind !== "concurrent_local_and_remote_edit"
  ) {
    return false;
  }
  const isReadingPosition = conflict.domain === "reading_state";
  const isHighlightNote = conflict.domain === "highlights" && conflict.field === "note";
  return isReadingPosition || isHighlightNote;
}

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
  icon,
  iconClassName,
  title,
  body,
  secondaryBody,
  note,
  details,
  warning,
  warningTone = "warning",
  confirmLabel,
  cancelLabel,
  confirmVariant = "primary",
  busy = false,
  confirmDisabled = false,
  testId,
  confirmTestId,
  cancelTestId,
  onCancel,
  onConfirm,
}: {
  open: boolean;
  icon?: ReactNode;
  iconClassName?: string;
  title: string;
  body: string;
  secondaryBody?: string | null;
  note?: string | null;
  details?: ReactNode;
  warning?: string | null;
  warningTone?: "warning" | "danger";
  confirmLabel: string;
  cancelLabel: string;
  confirmVariant?: "primary" | "secondary" | "danger";
  busy?: boolean;
  confirmDisabled?: boolean;
  testId: string;
  confirmTestId?: string;
  cancelTestId?: string;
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
          <div className="flex items-center gap-3 min-w-0">
            {icon && (
              <div
                className={`size-9 rounded-[9px] flex items-center justify-center shrink-0 ${
                  iconClassName ?? "bg-accent-tint text-accent-on-tint"
                }`}
              >
                {icon}
              </div>
            )}
            <h3
              id={`${testId}-title`}
              className="text-[16.5px] font-semibold text-text-primary leading-snug"
            >
              {title}
            </h3>
          </div>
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

        <div id={`${testId}-body`} className="flex flex-col gap-2">
          <p className="text-[13.5px] text-text-secondary leading-[1.55]">{body}</p>
          {secondaryBody && (
            <p className="text-[12.5px] text-text-tertiary leading-[1.5]">{secondaryBody}</p>
          )}
          {note && (
            <p className="text-[12px] text-text-tertiary leading-[1.45]">{note}</p>
          )}
        </div>

        {details}

        {warning && (
          <div
            className={`rounded-[8px] px-3.5 py-2.5 flex items-start gap-2.5 border ${
              warningTone === "danger"
                ? "bg-danger-tint/70 border-danger/25"
                : "bg-warning-tint border-warning/25"
            }`}
          >
            <AlertTriangle
              size={15}
              className={`${warningTone === "danger" ? "text-danger" : "text-warning"} shrink-0 mt-0.5`}
            />
            <p
              className={`text-[12.5px] leading-[1.5] ${
                warningTone === "danger" ? "font-medium text-text-primary" : "text-text-secondary"
              }`}
            >
              {warning}
            </p>
          </div>
        )}

        <div className="flex items-center justify-end gap-2.5 pt-1">
          <Button
            ref={cancelBtnRef}
            variant="secondary"
            size="sm"
            data-testid={cancelTestId}
            disabled={busy}
            onClick={onCancel}
          >
            {cancelLabel}
          </Button>
          <Button
            variant={confirmVariant}
            size="sm"
            data-testid={confirmTestId}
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
    case "empty_local_library":
      return {
        titleKey: "settings.librarySync.blocker.emptyLocalLibrary",
        bodyKey: "settings.librarySync.blocker.emptyLocalLibraryBody",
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
  const [resetPreview, setResetPreview] = useState<LegacyResetPreviewView | null>(null);
  const [resetPreviewLoading, setResetPreviewLoading] = useState(false);
  const [resetDeleting, setResetDeleting] = useState(false);

  const checkSeqRef = useRef(0);
  const loadingPreviewRef = useRef(false);
  const resetDeletingRef = useRef(false);
  const legacyRadioRefs = useRef<Record<LegacyRecoveryMode, HTMLButtonElement | null>>({
    legacy_migrate_to_v2: null,
    legacy_local_copy_back: null,
    fresh_start_from_mac: null,
  });
  const consumedInitialActionRef = useRef<LibrarySyncInitialAction>(null);
  const mountedRef = useRef(true);
  const statusRef = useRef<LibrarySyncStatusSnapshot | null>(status);
  statusRef.current = status;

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

  const refreshStatus = useCallback(async (): Promise<LibrarySyncStatusSnapshot | null> => {
    try {
      const next = await getLibrarySyncStatus();
      if (next && mountedRef.current) {
        setStatus(next);
        onStatusChangeRef.current?.(next);
        return next;
      }
      return null;
    } catch {
      return null;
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
      checkMode: CheckMode,
      legacyChoice: LegacyChoice | null,
    ) => {
      setDecisions({});
      setDisclosureChecked(false);
      setSelectedBaselineId(null);
      setErrorBanner(null);
      setStage({
        kind: "preview",
        preview,
        loadingPreview: false,
        previewError: null,
        inspectionHandle,
        accountSwitchApproved,
        staleReason: false,
        checkMode,
        legacyChoice,
      });
    },
    [],
  );

  const handleCheckIcloud = useCallback(
    async (
      mode: CheckMode = "auto",
      opts?: {
        preferredLegacyMode?: LegacyRecoveryMode;
        materializeEvicted?: boolean;
        keepLegacyShell?: LegacyChoice;
      },
    ) => {
      const seq = ++checkSeqRef.current;
      loadingPreviewRef.current = true;
      const switchApproved = mode === "account_switch";
      setErrorBanner(null);
      setStaleRollbackBlocked(false);
      setRecoveryNotice(null);
      setSameAccountResumable(false);
      setDecisions({});
      setDisclosureChecked(false);
      setSelectedBaselineId(null);

      if (opts?.keepLegacyShell) {
        setStage({
          kind: "preview",
          preview: null,
          loadingPreview: true,
          previewError: null,
          inspectionHandle: null,
          accountSwitchApproved: switchApproved,
          staleReason: false,
          checkMode: mode,
          legacyChoice: opts.keepLegacyShell,
        });
      } else {
        setStage({ kind: "checking" });
      }

      try {
        const res = await checkIcloudLibrary({
          mode,
          materializeEvicted: opts?.materializeEvicted ?? false,
        });
        if (checkSeqRef.current !== seq) return;
        if (res.outcome === "choose_recovery_mode") {
          const selectedMode = opts?.preferredLegacyMode;
          const nextLegacyChoice = { check: res, selectedMode };
          setStage({
            kind: "preview",
            preview: null,
            loadingPreview: !!selectedMode,
            previewError: null,
            inspectionHandle: res.inspectionHandle,
            accountSwitchApproved: switchApproved,
            staleReason: false,
            checkMode: mode,
            legacyChoice: nextLegacyChoice,
          });
          if (!selectedMode) return;

          try {
            const preview = await previewLibrarySync({
              scenario: selectedMode,
              inspectionHandle: res.inspectionHandle,
              accountSwitchApproved: switchApproved,
              materializeEvicted: opts?.materializeEvicted ?? false,
            });
            if (checkSeqRef.current !== seq) return;
            loadingPreviewRef.current = false;
            openPreviewStage(
              preview,
              res.inspectionHandle,
              switchApproved,
              mode,
              nextLegacyChoice,
            );
          } catch (previewErr) {
            if (checkSeqRef.current !== seq) return;
            loadingPreviewRef.current = false;
            const code = extractSyncErrorCode(previewErr);
            setDecisions({});
            setDisclosureChecked(false);
            setSelectedBaselineId(null);
            if (!isFatalLegacyPreviewError(code)) {
              setErrorBanner(null);
              setStage({
                kind: "preview",
                preview: null,
                loadingPreview: false,
                previewError: localizedError(previewErr, t),
                inspectionHandle: res.inspectionHandle,
                accountSwitchApproved: switchApproved,
                staleReason: false,
                checkMode: mode,
                legacyChoice: nextLegacyChoice,
              });
            } else {
              setStage({ kind: "idle" });
              if (code !== "cancelled") {
                setErrorBanner(localizedError(previewErr, t));
              }
            }
            await refreshStatus();
          }
          return;
        }
        if (res.outcome === "multiple_libraries") {
          loadingPreviewRef.current = false;
          setStage({
            kind: "multiple_libraries",
            accountSwitchApproved: switchApproved,
            checkMode: mode,
          });
          return;
        }
        if (res.outcome === "same_account_resumable") {
          loadingPreviewRef.current = false;
          setSameAccountResumable(true);
          setStage({ kind: "idle" });
          await refreshStatus();
          return;
        }
        if (res.outcome === "reapproval_required") {
          loadingPreviewRef.current = false;
          setStage({ kind: "idle" });
          setErrorBanner(t("settings.librarySync.error.reapproval_required"));
          await refreshStatus();
          return;
        }
        if (res.outcome === "account_switch_confirmation_needed") {
          loadingPreviewRef.current = false;
          setStage({ kind: "idle" });
          setConfirmModal("switch_account");
          await refreshStatus();
          return;
        }
        if (res.preview) {
          loadingPreviewRef.current = false;
          openPreviewStage(res.preview, res.inspectionHandle, switchApproved, mode, null);
          return;
        }
        loadingPreviewRef.current = false;
        setStage({ kind: "idle" });
        await refreshStatus();
      } catch (err) {
        if (checkSeqRef.current !== seq) return;
        loadingPreviewRef.current = false;
        setStage({ kind: "idle" });
        const code = extractSyncErrorCode(err);
        if (code !== "cancelled") {
          setErrorBanner(localizedError(err, t));
        }
        await refreshStatus();
      } finally {
        if (checkSeqRef.current === seq) {
          loadingPreviewRef.current = false;
        }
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
    loadingPreviewRef.current = false;
    setStage({ kind: "idle" });
    setDecisions({});
    setDisclosureChecked(false);
    setSelectedBaselineId(null);
    setErrorBanner(null);
    try {
      await cancelLibrarySyncPreview(undefined);
    } catch {
      // best-effort cancel
    }
    await refreshStatus();
  }, [refreshStatus]);

  const handleRequestPreview = useCallback(
    async (params: {
      scenario: SyncPreviewScenario;
      inspectionHandle?: string | null;
      explicitBaselineId?: string | null;
      accountSwitchApproved?: boolean;
      materializeEvicted?: boolean;
      checkMode?: CheckMode;
      legacyChoice?: LegacyChoice | null;
      allowStaleFallback?: boolean;
    }) => {
      const seq = ++checkSeqRef.current;
      loadingPreviewRef.current = true;
      const checkMode: CheckMode =
        params.checkMode ?? (params.accountSwitchApproved ? "account_switch" : "auto");
      const legacyChoice = params.legacyChoice ?? null;

      setDecisions({});
      setDisclosureChecked(false);
      setErrorBanner(null);
      if (!params.explicitBaselineId) {
        setSelectedBaselineId(null);
      }

      if (legacyChoice) {
        setStage({
          kind: "preview",
          preview: null,
          loadingPreview: true,
          previewError: null,
          inspectionHandle: params.inspectionHandle ?? null,
          accountSwitchApproved: params.accountSwitchApproved ?? false,
          staleReason: false,
          checkMode,
          legacyChoice,
        });
      } else {
        setStage({ kind: "checking" });
      }

      try {
        const preview = await previewLibrarySync({
          scenario: params.scenario,
          inspectionHandle: params.inspectionHandle ?? undefined,
          explicitBaselineId: params.explicitBaselineId ?? undefined,
          accountSwitchApproved: params.accountSwitchApproved ?? false,
          materializeEvicted: params.materializeEvicted ?? false,
        });
        if (checkSeqRef.current !== seq) return;
        loadingPreviewRef.current = false;
        openPreviewStage(
          preview,
          params.inspectionHandle ?? null,
          params.accountSwitchApproved ?? false,
          checkMode,
          legacyChoice,
        );
      } catch (err) {
        if (checkSeqRef.current !== seq) return;
        const code = extractSyncErrorCode(err);

        // If the saved inspection handle expired while switching modes or
        // retrying, fall back once to a fresh read-only check / unpinned preview.
        if (
          params.allowStaleFallback &&
          (code === "stale_preview" || code === "invalid_preview_handle")
        ) {
          if (params.explicitBaselineId) {
            void handleRequestPreview({
              ...params,
              inspectionHandle: null,
              allowStaleFallback: false,
            });
            return;
          }
          void handleCheckIcloud(checkMode, {
            preferredLegacyMode:
              legacyChoice?.selectedMode ??
              (params.scenario === "legacy_local_copy_back" ||
              params.scenario === "legacy_migrate_to_v2" ||
              params.scenario === "fresh_start_from_mac"
                ? params.scenario
                : undefined),
            materializeEvicted: params.materializeEvicted ?? false,
            keepLegacyShell: legacyChoice ?? undefined,
          });
          return;
        }

        loadingPreviewRef.current = false;
        setDecisions({});
        setDisclosureChecked(false);
        setSelectedBaselineId(null);

        if (legacyChoice && !isFatalLegacyPreviewError(code)) {
          setErrorBanner(null);
          setStage({
            kind: "preview",
            preview: null,
            loadingPreview: false,
            previewError: localizedError(err, t),
            inspectionHandle: params.inspectionHandle ?? null,
            accountSwitchApproved: params.accountSwitchApproved ?? false,
            staleReason: false,
            checkMode,
            legacyChoice,
          });
          await refreshStatus();
          return;
        }

        setStage({ kind: "idle" });
        if (code !== "cancelled") {
          setErrorBanner(localizedError(err, t));
        }
        await refreshStatus();
      } finally {
        if (checkSeqRef.current === seq) {
          loadingPreviewRef.current = false;
        }
      }
    },
    [handleCheckIcloud, openPreviewStage, refreshStatus, t],
  );

  const handleSwitchLegacyMode = useCallback(
    (nextMode: LegacyRecoveryMode) => {
      if (stage.kind !== "preview" || !stage.legacyChoice) return;
      if (stage.loadingPreview || loadingPreviewRef.current || submitting) return;
      if (
        stage.legacyChoice.selectedMode === nextMode &&
        !stage.staleReason &&
        !stage.previewError
      ) {
        return;
      }

      const updatedLegacyChoice = {
        ...stage.legacyChoice,
        selectedMode: nextMode,
      };
      if (stage.staleReason || !stage.inspectionHandle) {
        void handleCheckIcloud(
          stage.accountSwitchApproved ? "account_switch" : stage.checkMode,
          {
            preferredLegacyMode: nextMode,
            keepLegacyShell: updatedLegacyChoice,
          },
        );
        return;
      }
      void handleRequestPreview({
        scenario: nextMode,
        inspectionHandle: stage.inspectionHandle,
        accountSwitchApproved: stage.accountSwitchApproved,
        checkMode: stage.checkMode,
        legacyChoice: updatedLegacyChoice,
        allowStaleFallback: true,
      });
    },
    [stage, submitting, handleCheckIcloud, handleRequestPreview],
  );

  const requiredConflicts = useMemo(
    () =>
      stage.kind === "preview" && stage.preview
        ? stage.preview.conflicts.filter(
            (c) => c.requiresDecision && c.allowedChoices.length > 0,
          )
        : [],
    [stage],
  );

  const { autoKeepBothConflicts, explicitConflicts } = useMemo(() => {
    if (stage.kind !== "preview" || !stage.preview) {
      return {
        autoKeepBothConflicts: [] as PreviewConflictItem[],
        explicitConflicts: [] as PreviewConflictItem[],
      };
    }
    const auto: PreviewConflictItem[] = [];
    const explicit: PreviewConflictItem[] = [];
    for (const conflict of requiredConflicts) {
      if (isAutoKeepBothConflict(stage.preview.scenario, conflict)) {
        auto.push(conflict);
      } else {
        explicit.push(conflict);
      }
    }
    return { autoKeepBothConflicts: auto, explicitConflicts: explicit };
  }, [stage, requiredConflicts]);

  const showAutoKeepBothReassurance = useMemo(() => {
    if (stage.kind !== "preview" || !stage.preview) return false;
    const p = stage.preview;
    if (p.scenario !== "join_existing_v2" && p.scenario !== "legacy_migrate_to_v2") {
      return false;
    }
    const hasM2PositionOrNoteConflict = p.conflicts.some(
      (c) =>
        !c.requiresDecision &&
        (c.kind === "reading_position_conflict" || c.kind === "highlight_note_conflict"),
    );
    return (
      autoKeepBothConflicts.length > 0 ||
      p.counts.inBoth > 0 ||
      hasM2PositionOrNoteConflict
    );
  }, [stage, autoKeepBothConflicts]);

  const handleConfirmPreview = useCallback(async () => {
    if (stage.kind !== "preview" || !stage.preview || stage.loadingPreview) return;
    const { preview, accountSwitchApproved } = stage;
    const wasOff = statusRef.current?.state === "off";
    const hadIncompleteRun = Boolean(statusRef.current?.recovery.incompleteRun);

    const effectiveDecisions: Record<string, ConflictChoice> = {};
    for (const conflict of autoKeepBothConflicts) {
      effectiveDecisions[conflict.conflictId] = "keep_both_as_conflict";
    }
    for (const conflict of explicitConflicts) {
      const chosen = decisions[conflict.conflictId];
      if (chosen && conflict.allowedChoices.includes(chosen)) {
        effectiveDecisions[conflict.conflictId] = chosen;
      }
    }

    const isLocalCopyBack = preview.scenario === "legacy_local_copy_back";
    const acknowledgedDisclosureId =
      !isLocalCopyBack && preview.requiresUploadConsent && disclosureChecked
        ? (preview.disclosureId ?? PROVIDER_MANAGED_DISCLOSURE_ID)
        : null;

    setSubmitting(true);
    setConfirmModal(null);
    setErrorBanner(null);
    try {
      const res = await confirmLibrarySync({
        previewHandle: preview.previewHandle,
        decisions: effectiveDecisions,
        acknowledgedDisclosureId,
        accountSwitchConfirmed: preview.accountSwitchNotice && accountSwitchApproved,
      });
      setStage({ kind: "idle" });
      setDecisions({});
      setDisclosureChecked(false);
      setSelectedBaselineId(null);
      if (isLocalCopyBack) {
        setCopyCompleteResult(res);
      } else {
        setCopyCompleteResult(null);
      }
      onLibraryUpdated?.();
      await refreshStatus();
    } catch (err) {
      const code = extractSyncErrorCode(err);
      // Backend atomically consumes `previewHandle` on every confirm attempt,
      // so ANY failed confirm clears decisions and resets upload consent,
      // requiring a fresh unchecked preview, and refreshes local status in case
      // `controller.rs` persisted local recovery state before failing remotely.
      setDecisions({});
      setDisclosureChecked(false);
      setSelectedBaselineId(null);
      if (code === "ambiguous_sibling_libraries") {
        setStage({
          kind: "multiple_libraries",
          accountSwitchApproved,
          checkMode: stage.checkMode,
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
      const refreshed = await refreshStatus();
      const transitionedFromOff =
        wasOff &&
        Boolean(refreshed && refreshed.state !== "off" && refreshed.state !== "disabled");
      if (
        (refreshed?.recovery.incompleteRun && !hadIncompleteRun) ||
        transitionedFromOff
      ) {
        setStage({ kind: "idle" });
      }
    } finally {
      setSubmitting(false);
    }
  }, [
    stage,
    autoKeepBothConflicts,
    explicitConflicts,
    decisions,
    disclosureChecked,
    onLibraryUpdated,
    refreshStatus,
    t,
  ]);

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

  const handleOpenLegacyResetReview = useCallback(async () => {
    if (resetPreviewLoading || resetDeletingRef.current || actionBusy) return;
    setResetPreviewLoading(true);
    setErrorBanner(null);
    try {
      const view = await previewLegacyLibraryReset();
      if (!mountedRef.current) return;
      if (view.alreadyEmpty) {
        setResetPreview(null);
        await refreshStatus();
        return;
      }
      setResetPreview(view);
      setConfirmModal("legacy_reset");
      await refreshStatus();
    } catch (err) {
      const refreshed = await refreshStatus();
      if (mountedRef.current) {
        const coveredByPausedCard =
          refreshed !== null &&
          (refreshed.state === "paused_verification" ||
            refreshed.state === "paused_account_mismatch" ||
            refreshed.state === "paused_siblings");
        setErrorBanner(coveredByPausedCard ? null : localizedError(err, t));
      }
    } finally {
      if (mountedRef.current) {
        setResetPreviewLoading(false);
      }
    }
  }, [actionBusy, refreshStatus, resetPreviewLoading, t]);

  const handleCancelLegacyReset = useCallback(() => {
    const handle = resetPreview?.resetHandle;
    setConfirmModal(null);
    setResetPreview(null);
    if (handle) {
      void cancelLegacyLibraryResetPreview(handle).catch(() => {});
    }
  }, [resetPreview]);

  const handleConfirmLegacyReset = useCallback(async () => {
    if (!resetPreview || resetDeletingRef.current) return;
    const handle = resetPreview.resetHandle;
    resetDeletingRef.current = true;
    setResetDeleting(true);
    setConfirmModal(null);
    setResetPreview(null);
    setErrorBanner(null);
    try {
      await confirmLegacyLibraryReset(handle);
      await refreshStatus();
    } catch (err) {
      const refreshed = await refreshStatus();
      if (mountedRef.current) {
        const coveredByPausedCard =
          refreshed !== null &&
          (refreshed.state === "paused_verification" ||
            refreshed.state === "paused_account_mismatch" ||
            refreshed.state === "paused_siblings");
        setErrorBanner(coveredByPausedCard ? null : localizedError(err, t));
      }
    } finally {
      resetDeletingRef.current = false;
      if (mountedRef.current) {
        setResetDeleting(false);
      }
    }
  }, [refreshStatus, resetPreview, t]);

  const handleDismissLegacyReset = useCallback(async () => {
    if (actionBusy || resetDeletingRef.current) return;
    setActionBusy(true);
    setErrorBanner(null);
    try {
      const next = await dismissLegacyLibraryReset();
      if (mountedRef.current) {
        setStatus(next);
        onStatusChangeRef.current?.(next);
      }
    } catch (err) {
      if (mountedRef.current) {
        setErrorBanner(localizedError(err, t));
      }
    } finally {
      if (mountedRef.current) {
        setActionBusy(false);
      }
    }
  }, [actionBusy, t]);

  const allExplicitConflictsResolved = useMemo(() => {
    if (stage.kind !== "preview" || !stage.preview) return false;
    return explicitConflicts.every((c) => {
      const chosen = decisions[c.conflictId];
      return Boolean(chosen && c.allowedChoices.includes(chosen));
    });
  }, [stage, explicitConflicts, decisions]);

  const canConfirmPreview = useMemo(() => {
    if (stage.kind !== "preview" || !stage.preview || stage.loadingPreview) return false;
    if (submitting || stage.staleReason) return false;
    if (!stage.preview.canCommit) return false;
    if (!allExplicitConflictsResolved) return false;
    const requiresConsent =
      stage.preview.requiresUploadConsent &&
      stage.preview.scenario !== "legacy_local_copy_back";
    if (requiresConsent && !disclosureChecked) return false;
    return true;
  }, [stage, submitting, allExplicitConflictsResolved, disclosureChecked]);

  // Dynamic section header per active stage / connection state
  const headerInfo = useMemo(() => {
    if (stage.kind === "checking") {
      return {
        title: t("settings.librarySync.title"),
        subtitle: t("settings.librarySync.checking.title"),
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
      if (stage.legacyChoice?.check.canStartFresh) {
        return {
          title: t("settings.librarySync.chooseMode.title"),
          subtitle: t("settings.librarySync.chooseMode.subtitleWithFresh"),
        };
      }
      if (p && !p.canCommit && p.missingOriginals.length > 0) {
        return {
          title: t("settings.librarySync.preview.titleBlocked"),
          subtitle: t("settings.librarySync.preview.subtitleBlocked"),
        };
      }
      if (stage.legacyChoice) {
        return {
          title: t("settings.librarySync.chooseMode.title"),
          subtitle: t("settings.librarySync.chooseMode.subtitle"),
        };
      }
      if (!p) {
        return {
          title: t("settings.librarySync.title"),
          subtitle: t("settings.librarySync.checking.previewLoading"),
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
    const activeScenario = stage.preview?.scenario ?? stage.legacyChoice?.selectedMode;
    switch (activeScenario) {
      case "legacy_local_copy_back":
        return t("settings.librarySync.actions.copyToMac");
      case "legacy_migrate_to_v2":
        return t("settings.librarySync.actions.recoverAndSync");
      case "fresh_start_from_mac":
        return t("settings.librarySync.actions.reviewUpload");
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

  const lastVerifiedText = useMemo(() => {
    const ts = status?.connectedLibrary?.lastVerifiedSyncAt ?? null;
    if (!ts || !Number.isFinite(ts)) {
      return t("settings.librarySync.activity.notYetVerified");
    }
    return t("settings.librarySync.activity.lastVerifiedAt", {
      time: formatVerifiedTimestamp(ts, t("settings.librarySync.activity.notYetVerified")),
    });
  }, [status, t]);

  const selectedLegacyMode = stage.kind === "preview" ? stage.legacyChoice?.selectedMode : undefined;

  const handleLegacyRadioKeyDown = (
    e: React.KeyboardEvent,
    currentMode: LegacyRecoveryMode,
  ) => {
    if (
      e.key === "ArrowDown" ||
      e.key === "ArrowRight" ||
      e.key === "ArrowUp" ||
      e.key === "ArrowLeft"
    ) {
      e.preventDefault();
      if (
        stage.kind !== "preview" ||
        !stage.legacyChoice ||
        stage.loadingPreview ||
        loadingPreviewRef.current ||
        submitting
      ) {
        return;
      }
      const availableModes: LegacyRecoveryMode[] = stage.legacyChoice.check.canStartFresh
        ? ["legacy_migrate_to_v2", "legacy_local_copy_back", "fresh_start_from_mac"]
        : ["legacy_migrate_to_v2", "legacy_local_copy_back"];
      const currentIdx = availableModes.indexOf(currentMode);
      const step = e.key === "ArrowDown" || e.key === "ArrowRight" ? 1 : -1;
      const next =
        availableModes[(currentIdx + step + availableModes.length) % availableModes.length];
      legacyRadioRefs.current[next]?.focus();
      handleSwitchLegacyMode(next);
    }
  };

  const renderConnectedStatusCard = () => {
    if (!status) return null;
    const conn = status.connectedLibrary;
    const failedCount = conn?.failedDownloads.length ?? 0;

    // 05 · Healthy Up to date (never collides with failed downloads)
    if (status.state === "up_to_date" && failedCount === 0) {
      return (
        <div
          data-testid="library-sync-up-to-date-card"
          className="dawn-inset rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
        >
          <div className="flex items-center gap-3.5 min-w-0 flex-1">
            <div className="size-10 rounded-[9px] bg-success-tint text-success flex items-center justify-center shrink-0">
              <CheckCircle2 size={19} />
            </div>
            <div className="min-w-0">
              <p className="text-[15px] font-semibold text-text-primary leading-snug">
                {t("settings.librarySync.status.upToDate")}
              </p>
              <p
                data-testid="library-sync-last-verified"
                className="text-[12.5px] text-text-tertiary mt-0.5 leading-snug"
              >
                {lastVerifiedText}
              </p>
            </div>
          </div>
          <Button
            variant="secondary"
            size="sm"
            disabled={actionBusy}
            onClick={() => void handleSyncNow()}
          >
            <RefreshCw size={13.5} className={actionBusy ? "animate-spin" : ""} />
            <span>{t("settings.librarySync.actions.syncNow")}</span>
          </Button>
        </div>
      );
    }

    // Up to date with failed book downloads: keep separate from green Up to date
    if (status.state === "up_to_date" && failedCount > 0) {
      return (
        <div
          role="status"
          data-testid="library-sync-attention"
          className="bg-warning-tint border border-warning/30 rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
        >
          <div className="flex items-center gap-3.5 min-w-0 flex-1">
            <div className="size-10 rounded-[9px] bg-surface-solid/80 text-warning flex items-center justify-center shrink-0">
              <AlertTriangle size={18} />
            </div>
            <div className="min-w-0">
              <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                {t("settings.librarySync.statusCard.downloadsNeedAttentionTitle")}
              </p>
              <p
                data-testid="library-sync-last-verified"
                className="text-[12.5px] text-text-secondary mt-0.5 leading-snug"
              >
                {lastVerifiedText}
              </p>
            </div>
          </div>
          <Button
            variant="secondary"
            size="sm"
            disabled={actionBusy}
            onClick={() => void handleSyncNow()}
          >
            <RefreshCw size={13.5} className={actionBusy ? "animate-spin" : ""} />
            <span>{t("settings.librarySync.actions.syncNow")}</span>
          </Button>
        </div>
      );
    }

    // 07 · Syncing
    if (status.state === "syncing") {
      return (
        <div
          data-testid="library-sync-syncing-card"
          className="dawn-inset rounded-[10px] overflow-hidden flex flex-col"
        >
          <div className="px-5 py-4 flex items-center justify-between gap-4 flex-wrap">
            <div className="flex items-center gap-3.5 min-w-0 flex-1">
              <div className="size-10 rounded-[9px] bg-accent-tint text-accent-on-tint flex items-center justify-center shrink-0">
                <RefreshCw size={18} className="animate-spin" />
              </div>
              <div className="min-w-0">
                <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                  {t("settings.librarySync.statusCard.syncingTitle")}
                </p>
                <p className="text-[12.5px] text-text-secondary mt-0.5 leading-snug">
                  {pendingSummaryText}
                  {conn
                    ? ` · ${t("settings.librarySync.activity.booksReady", {
                        available: conn.availableOfflineBooks,
                        total: conn.totalBooks,
                      })}`
                    : ""}
                </p>
              </div>
            </div>
            <Button
              variant="secondary"
              size="sm"
              disabled={actionBusy}
              onClick={() => void handleSyncNow()}
            >
              <RefreshCw size={13.5} className="animate-spin" />
              <span>{t("settings.librarySync.actions.syncNow")}</span>
            </Button>
          </div>
          <div
            role="progressbar"
            aria-label={t("settings.librarySync.statusCard.syncingTitle")}
            className="h-[3px] w-full bg-track overflow-hidden"
          >
            <div className="h-full bg-accent quill-indeterminate-bar" />
          </div>
        </div>
      );
    }

    // 07 · Pending confirmation (waiting copy + Retry, distinct from Sync now)
    if (status.state === "pending_confirmation") {
      return (
        <div
          role="status"
          data-testid="library-sync-pending-confirmation-card"
          className="bg-warning-tint border border-warning/30 rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
        >
          <div className="flex items-start gap-3.5 min-w-0 flex-1">
            <div className="size-10 rounded-[9px] bg-surface-solid/80 text-warning flex items-center justify-center shrink-0">
              <Clock size={18} />
            </div>
            <div className="min-w-0">
              <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                {t("settings.librarySync.statusCard.pendingConfirmationTitle")}
              </p>
              <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                {t("settings.librarySync.statusCard.pendingConfirmationBody")}
              </p>
            </div>
          </div>
          <Button
            variant="primary"
            size="sm"
            data-testid="library-sync-retry-btn"
            disabled={actionBusy}
            onClick={() => void handleRetrySync()}
          >
            <RefreshCw size={13.5} className={actionBusy ? "animate-spin" : ""} />
            <span>{t("settings.librarySync.actions.retry")}</span>
          </Button>
        </div>
      );
    }

    // 06 · Paused account mismatch (signed_out / account_changed / requiresFreshSetup)
    if (status.state === "paused_account_mismatch") {
      const info = status.pausedAccountInfo;
      const title = info?.requiresFreshSetup
        ? t("settings.librarySync.statusCard.unfinishedSetupTitle")
        : info?.reason === "signed_out"
          ? t("settings.librarySync.statusCard.signedOutTitle")
          : t("settings.librarySync.statusCard.accountChangedTitle");
      const body = info?.requiresFreshSetup
        ? t("settings.librarySync.attention.unfinishedSetup")
        : info?.reason === "signed_out"
          ? t("settings.librarySync.attention.signedOut")
          : t("settings.librarySync.attention.accountChanged");
      const pillLabel = info?.reason === "signed_out"
        ? t("settings.librarySync.status.pausedSignedOut")
        : t("settings.librarySync.status.paused");

      return (
        <div
          role="status"
          data-testid="library-sync-attention"
          className="bg-danger-tint/70 border border-danger/25 rounded-[10px] px-5 py-4 flex items-start justify-between gap-4 flex-wrap"
        >
          <div className="flex items-start gap-3.5 min-w-0 flex-1">
            <div className="size-10 rounded-[9px] bg-surface-solid/80 text-danger flex items-center justify-center shrink-0">
              {info?.requiresFreshSetup ? <AlertTriangle size={18} /> : <UserX size={18} />}
            </div>
            <div className="min-w-0 flex flex-col gap-1">
              <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                {title}
              </p>
              <p className="text-[12.5px] text-text-secondary leading-[1.5]">{body}</p>
            </div>
          </div>
          <StatusBadge tone="danger" label={pillLabel} />
        </div>
      );
    }

    // 07 · All other paused & error states
    const pausedMeta = (() => {
      switch (status.state) {
        case "paused_offline":
          return {
            containerClass: "bg-surface-solid border-border-default",
            iconTileClass: "bg-track text-text-secondary",
            icon: <WifiOff size={18} />,
            title: t("settings.librarySync.statusCard.offlineTitle"),
            body: t("settings.librarySync.attention.offline"),
            actionLabel: t("settings.librarySync.actions.retry"),
          };
        case "paused_low_space":
          return {
            containerClass: "bg-warning-tint border-warning/30",
            iconTileClass: "bg-surface-solid/80 text-warning",
            icon: <HardDrive size={18} />,
            title: t("settings.librarySync.statusCard.lowSpaceTitle"),
            body: t("settings.librarySync.attention.lowSpace"),
            actionLabel: t("settings.librarySync.actions.retry"),
          };
        case "paused_quota":
          return {
            containerClass: "bg-danger-tint/70 border-danger/25",
            iconTileClass: "bg-surface-solid/80 text-danger",
            icon: <CloudOff size={18} />,
            title: t("settings.librarySync.statusCard.quotaTitle"),
            body: t("settings.librarySync.attention.quota"),
            actionLabel: t("settings.librarySync.actions.retry"),
          };
        case "paused_siblings":
          return {
            containerClass: "bg-warning-tint border-warning/30",
            iconTileClass: "bg-surface-solid/80 text-warning",
            icon: <AlertTriangle size={18} />,
            title: t("settings.librarySync.statusCard.siblingsTitle"),
            body: t("settings.librarySync.attention.siblings"),
            actionLabel: t("settings.librarySync.actions.checkAgain"),
          };
        case "paused_unsupported":
          return {
            containerClass: "bg-danger-tint/70 border-danger/25",
            iconTileClass: "bg-surface-solid/80 text-danger",
            icon: <ArrowUpCircle size={18} />,
            title: t("settings.librarySync.statusCard.unsupportedTitle"),
            body: t("settings.librarySync.attention.unsupported"),
            actionLabel: t("settings.librarySync.actions.retry"),
          };
        case "paused_unavailable":
          return {
            containerClass: "bg-warning-tint border-warning/30",
            iconTileClass: "bg-surface-solid/80 text-warning",
            icon: <CloudOff size={18} />,
            title: t("settings.librarySync.statusCard.unavailableTitle"),
            body: t("settings.librarySync.attention.unavailable"),
            actionLabel: t("settings.librarySync.actions.retry"),
          };
        case "paused_verification":
          return {
            containerClass: "bg-danger-tint/70 border-danger/25",
            iconTileClass: "bg-surface-solid/80 text-danger",
            icon: <ShieldAlert size={18} />,
            title:
              status.errorCode === "remote_library_missing"
                ? t("settings.librarySync.statusCard.remoteMissingTitle")
                : t("settings.librarySync.statusCard.verificationTitle"),
            body:
              status.errorCode === "remote_library_missing"
                ? t("settings.librarySync.attention.remoteLibraryMissing")
                : t("settings.librarySync.attention.verification"),
            actionLabel: t("settings.librarySync.actions.retry"),
          };
        default:
          return {
            containerClass: "bg-danger-tint/70 border-danger/25",
            iconTileClass: "bg-surface-solid/80 text-danger",
            icon: <ShieldAlert size={18} />,
            title: t("settings.librarySync.statusCard.errorTitle"),
            body:
              status.errorCode === "cross_destination_history_blocked"
                ? t("settings.librarySync.error.cross_destination_history_blocked")
                : t("settings.librarySync.attention.generic"),
            actionLabel: t("settings.librarySync.actions.retry"),
          };
      }
    })();

    return (
      <div
        role="status"
        data-testid="library-sync-attention"
        className={`rounded-[10px] border px-5 py-4 flex items-start justify-between gap-4 flex-wrap ${pausedMeta.containerClass}`}
      >
        <div className="flex items-start gap-3.5 min-w-0 flex-1">
          <div
            className={`size-10 rounded-[9px] flex items-center justify-center shrink-0 ${pausedMeta.iconTileClass}`}
          >
            {pausedMeta.icon}
          </div>
          <div className="min-w-0 flex flex-col gap-1">
            <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
              {pausedMeta.title}
            </p>
            <p className="text-[12.5px] text-text-secondary leading-[1.5]">
              {pausedMeta.body}
            </p>
          </div>
        </div>
        <Button
          variant="secondary"
          size="sm"
          data-testid="library-sync-retry-btn"
          disabled={actionBusy}
          onClick={() => void handleRetrySync()}
        >
          <RefreshCw size={13.5} className={actionBusy ? "animate-spin" : ""} />
          <span>{pausedMeta.actionLabel}</span>
        </Button>
      </div>
    );
  };

  const renderFailedDownloadsSection = () => {
    if (!status?.connectedLibrary || status.connectedLibrary.failedDownloads.length === 0) {
      return null;
    }
    return (
      <section data-testid="library-sync-failed-books" className="flex flex-col gap-2.5">
        <SettingsOverline>{t("settings.librarySync.retryBooksOverline")}</SettingsOverline>
        <div className="flex flex-col gap-2">
          {status.connectedLibrary.failedDownloads.map((item) => {
            const reasonKey = `settings.librarySync.downloadError.${item.errorCode}`;
            const translated = t(reasonKey);
            const reasonLabel =
              translated !== reasonKey
                ? translated
                : t("settings.librarySync.downloadError.retry_required");
            return (
              <div
                key={item.bookId}
                className="bg-warning-tint border border-warning/30 rounded-[10px] px-4 py-3.5 flex items-center justify-between gap-4 flex-wrap"
              >
                <div className="flex items-start gap-3 min-w-0 flex-1">
                  <div className="size-9 rounded-[8px] bg-surface-solid/80 text-warning flex items-center justify-center shrink-0">
                    <AlertTriangle size={16} />
                  </div>
                  <div className="min-w-0">
                    <p className="text-[14px] font-semibold text-text-primary leading-snug">
                      {item.title}
                    </p>
                    <p className="text-[12.5px] text-text-secondary mt-0.5 leading-snug">
                      {reasonLabel}
                    </p>
                  </div>
                </div>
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
              </div>
            );
          })}
        </div>
      </section>
    );
  };

  const renderLegacyResetSection = () => {
    const lr = status?.legacyReset;
    if (!lr || lr.status === "verifying_upload") return null;
    const effectiveStatus = resetDeleting ? "deleting" : lr.status;
    const canOfferResetAction =
      status?.state === "up_to_date" ||
      status?.state === "syncing" ||
      status?.state === "paused_low_space";
    if (
      effectiveStatus !== "deleting" &&
      effectiveStatus !== "completed" &&
      !canOfferResetAction
    ) {
      return null;
    }
    const localBooks = status?.connectedLibrary?.totalBooks ?? lr.totalBooks;

    if (effectiveStatus === "deleting") {
      return (
        <section
          data-testid="library-sync-legacy-reset-section"
          className="flex flex-col gap-2.5"
        >
          <SettingsOverline>{t("settings.librarySync.legacyReset.overline")}</SettingsOverline>
          <div
            data-testid="library-sync-legacy-reset-deleting"
            className="dawn-inset rounded-[10px] px-5 py-4 flex items-center gap-3.5"
          >
            <div className="size-10 rounded-[9px] bg-accent-tint text-accent-on-tint flex items-center justify-center shrink-0">
              <RefreshCw size={18} className="animate-spin" />
            </div>
            <div className="min-w-0">
              <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                {t("settings.librarySync.legacyReset.deletingTitle")}
              </p>
              <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                {lr.remainingFiles > 0
                  ? t("settings.librarySync.legacyReset.deletingBody", {
                      count: lr.remainingFiles,
                    })
                  : t("settings.librarySync.legacyReset.deletingFoldersBody")}
              </p>
            </div>
          </div>
        </section>
      );
    }

    if (effectiveStatus === "completed") {
      return (
        <section
          data-testid="library-sync-legacy-reset-section"
          className="flex flex-col gap-2.5"
        >
          <SettingsOverline>{t("settings.librarySync.legacyReset.overline")}</SettingsOverline>
          <div
            data-testid="library-sync-legacy-reset-completed"
            className="dawn-inset rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
          >
            <div className="flex items-start gap-3.5 min-w-0 flex-1">
              <div className="size-10 rounded-[9px] bg-success-tint text-success flex items-center justify-center shrink-0">
                <CheckCircle2 size={18} />
              </div>
              <div className="min-w-0">
                <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                  {lr.deletedFiles > 0
                    ? t("settings.librarySync.legacyReset.completedTitle", {
                        count: lr.deletedFiles,
                      })
                    : t("settings.librarySync.legacyReset.completedTitleEmpty")}
                </p>
                <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                  {t("settings.librarySync.legacyReset.completedBody", {
                    count: localBooks,
                    localBooks,
                  })}
                </p>
              </div>
            </div>
            <Button
              variant="secondary"
              size="sm"
              data-testid="library-sync-reset-done-btn"
              disabled={actionBusy}
              onClick={() => void handleDismissLegacyReset()}
            >
              {t("settings.librarySync.actions.done")}
            </Button>
          </div>
        </section>
      );
    }

    if (effectiveStatus === "changed") {
      return (
        <section
          data-testid="library-sync-legacy-reset-section"
          className="flex flex-col gap-2.5"
        >
          <SettingsOverline>{t("settings.librarySync.legacyReset.overline")}</SettingsOverline>
          <div
            role="status"
            data-testid="library-sync-legacy-reset-changed"
            className="bg-warning-tint border border-warning/30 rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
          >
            <div className="flex items-start gap-3.5 min-w-0 flex-1">
              <div className="size-10 rounded-[9px] bg-surface-solid/80 text-warning flex items-center justify-center shrink-0">
                <AlertTriangle size={18} />
              </div>
              <div className="min-w-0">
                <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                  {t("settings.librarySync.legacyReset.changedTitle")}
                </p>
                <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                  {t("settings.librarySync.legacyReset.changedBody")}
                </p>
              </div>
            </div>
            <Button
              variant="secondary"
              size="sm"
              data-testid="library-sync-reset-check-again-btn"
              disabled={resetPreviewLoading || actionBusy}
              onClick={() => void handleOpenLegacyResetReview()}
            >
              {resetPreviewLoading ? (
                <Loader2 size={13.5} className="animate-spin" />
              ) : (
                <RefreshCw size={13.5} />
              )}
              <span>{t("settings.librarySync.actions.checkAgain")}</span>
            </Button>
          </div>
        </section>
      );
    }

    if (effectiveStatus === "incomplete") {
      return (
        <section
          data-testid="library-sync-legacy-reset-section"
          className="flex flex-col gap-2.5"
        >
          <SettingsOverline>{t("settings.librarySync.legacyReset.overline")}</SettingsOverline>
          <div
            role="status"
            data-testid="library-sync-legacy-reset-incomplete"
            className="bg-warning-tint border border-warning/30 rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
          >
            <div className="flex items-start gap-3.5 min-w-0 flex-1">
              <div className="size-10 rounded-[9px] bg-surface-solid/80 text-warning flex items-center justify-center shrink-0">
                <CloudOff size={18} />
              </div>
              <div className="min-w-0">
                <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                  {lr.remainingFiles > 0
                    ? t("settings.librarySync.legacyReset.incompleteTitle", {
                        count: lr.remainingFiles,
                        remaining: lr.remainingFiles,
                      })
                    : (lr.remainingDirectories ?? 0) > 0
                      ? t("settings.librarySync.legacyReset.incompleteFoldersTitle")
                      : t("settings.librarySync.legacyReset.incompleteVerifyTitle")}
                </p>
                <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                  {lr.remainingFiles > 0
                    ? t("settings.librarySync.legacyReset.incompleteBody", {
                        removed: lr.deletedFiles,
                        total: lr.totalFiles,
                      })
                    : (lr.remainingDirectories ?? 0) > 0
                      ? t("settings.librarySync.legacyReset.incompleteFoldersBody")
                      : t("settings.librarySync.legacyReset.incompleteVerifyBody")}
                </p>
              </div>
            </div>
            <Button
              variant="secondary"
              size="sm"
              data-testid="library-sync-review-reset-btn"
              disabled={resetPreviewLoading || actionBusy}
              onClick={() => void handleOpenLegacyResetReview()}
            >
              {resetPreviewLoading && <Loader2 size={13.5} className="animate-spin" />}
              <span>{t("settings.librarySync.actions.reviewReset")}</span>
            </Button>
          </div>
        </section>
      );
    }

    // Frame 06 · available
    return (
      <section
        data-testid="library-sync-legacy-reset-section"
        className="flex flex-col gap-2.5"
      >
        <SettingsOverline>{t("settings.librarySync.legacyReset.overline")}</SettingsOverline>
        <div
          data-testid="library-sync-legacy-reset-available"
          className="dawn-inset rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
        >
          <div className="flex items-start gap-3.5 min-w-0 flex-1">
            <div className="size-10 rounded-[9px] bg-surface-solid border border-border-default text-text-secondary flex items-center justify-center shrink-0">
              <Archive size={18} />
            </div>
            <div className="min-w-0">
              <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                {lr.totalFiles > 0
                  ? t("settings.librarySync.legacyReset.availableTitle", {
                      count: lr.totalFiles,
                    })
                  : t("settings.librarySync.legacyReset.availableTitleUnknown")}
              </p>
              <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                {t("settings.librarySync.legacyReset.availableBody")}
              </p>
            </div>
          </div>
          <Button
            variant="secondary"
            size="sm"
            data-testid="library-sync-review-reset-btn"
            disabled={resetPreviewLoading || actionBusy}
            onClick={() => void handleOpenLegacyResetReview()}
          >
            {resetPreviewLoading && <Loader2 size={13.5} className="animate-spin" />}
            <span>{t("settings.librarySync.actions.reviewReset")}</span>
          </Button>
        </div>
      </section>
    );
  };

  return (
    <div data-testid="library-sync-settings" className="flex flex-col gap-7">
      {/* Dynamic Section Header */}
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
          className="bg-danger-tint border border-danger/25 rounded-[8px] px-[18px] py-3.5 flex items-center justify-between gap-4"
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
          className="dawn-inset rounded-[10px] px-5 py-6 flex items-center justify-between gap-4 flex-wrap"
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

      {/* STAGE 2: MULTIPLE LIBRARIES BLOCKED (Fail-closed, no picker or codes) */}
      {stage.kind === "multiple_libraries" && (
        <section
          role="alert"
          data-testid="library-sync-multiple-libraries"
          className="bg-warning-tint border border-warning/30 rounded-[10px] p-5 flex flex-col gap-4"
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
                void handleCheckIcloud(stage.accountSwitchApproved ? "account_switch" : stage.checkMode)
              }
            >
              <RefreshCw size={13.5} />
              <span>{t("settings.librarySync.actions.checkAgain")}</span>
            </Button>
          </div>
        </section>
      )}

      {/* STAGE 3: UNIFIED PREVIEW & ONE-PANE LEGACY MODE (Frames 02, 03, 04) */}
      {stage.kind === "preview" && (
        <div data-testid="library-sync-preview" className="flex flex-col gap-5">
          {/* One-Pane Legacy Mode Selector (Frame 03) */}
          {stage.legacyChoice && (
            <div
              role="radiogroup"
              aria-label={t("settings.librarySync.chooseMode.title")}
              data-testid="library-sync-choose-mode"
              className="flex flex-col gap-2.5"
            >
              {([
                {
                  mode: "legacy_migrate_to_v2" as const,
                  testId: "library-sync-choose-migrate-btn",
                  title: t("settings.librarySync.chooseMode.syncTitle"),
                  desc: t("settings.librarySync.chooseMode.syncHint"),
                  recommended: true,
                },
                {
                  mode: "legacy_local_copy_back" as const,
                  testId: "library-sync-choose-copy-btn",
                  title: t("settings.librarySync.chooseMode.copyTitle"),
                  desc: t("settings.librarySync.chooseMode.copyHint"),
                  recommended: false,
                },
                ...(stage.legacyChoice.check.canStartFresh
                  ? [
                      {
                        mode: "fresh_start_from_mac" as const,
                        testId: "library-sync-choose-fresh-btn",
                        title: t("settings.librarySync.chooseMode.freshTitle"),
                        desc: t("settings.librarySync.chooseMode.freshHint"),
                        recommended: false,
                      },
                    ]
                  : []),
              ] as const).map((option) => {
                const selected = selectedLegacyMode === option.mode;
                const tabStop = selectedLegacyMode ?? "legacy_migrate_to_v2";
                const busy = stage.loadingPreview || submitting;
                return (
                  <button
                    key={option.mode}
                    ref={(el) => {
                      legacyRadioRefs.current[option.mode] = el;
                    }}
                    type="button"
                    role="radio"
                    aria-checked={selected}
                    aria-disabled={busy || undefined}
                    tabIndex={option.mode === tabStop ? 0 : -1}
                    data-testid={option.testId}
                    onMouseDown={(e) => {
                      if (busy) e.preventDefault();
                    }}
                    onClick={() => handleSwitchLegacyMode(option.mode)}
                    onKeyDown={(e) => handleLegacyRadioKeyDown(e, option.mode)}
                    className={`w-full text-left rounded-[10px] border px-4 py-3.5 flex items-start gap-3 transition-colors focus-visible:outline-none focus-visible:ring-[3px] focus-visible:ring-focus-ring ${
                      busy ? "opacity-70 cursor-wait" : "cursor-pointer"
                    } ${
                      selected
                        ? "bg-accent-tint/55 border-accent"
                        : "dawn-inset border-border-default hover:bg-surface-solid"
                    }`}
                  >
                    <span
                      className={`mt-0.5 size-[18px] rounded-full border-2 flex items-center justify-center shrink-0 transition-colors ${
                        selected ? "border-accent bg-accent" : "border-border-strong bg-transparent"
                      }`}
                    >
                      {selected && <span className="size-2 rounded-full bg-text-on-accent" />}
                    </span>
                    <span className="min-w-0 flex-1 flex flex-col gap-1">
                      <span className="flex flex-wrap items-center gap-2">
                        <span
                          className={`text-[14px] font-semibold leading-snug ${
                            selected ? "text-accent-on-tint" : "text-text-primary"
                          }`}
                        >
                          {option.title}
                        </span>
                        {option.recommended && (
                          <span className="inline-flex items-center px-2 py-0.5 rounded-full border border-accent/35 bg-surface-solid/80 text-[11px] font-semibold text-accent-on-tint leading-none">
                            {t("settings.librarySync.recommended")}
                          </span>
                        )}
                      </span>
                      <span className="text-[12.5px] text-text-secondary leading-[1.45]">
                        {option.desc}
                      </span>
                    </span>
                  </button>
                );
              })}
            </div>
          )}

          {/* Inline Legacy Preview Loading State */}
          {stage.loadingPreview && !stage.preview && (
            <div
              data-testid="library-sync-legacy-preview-loading"
              className="dawn-inset rounded-[10px] px-5 py-5 flex items-center gap-3"
            >
              <Loader2 size={18} className="text-accent animate-spin shrink-0" />
              <div className="min-w-0">
                <p className="text-[13.5px] font-medium text-text-primary">
                  {t("settings.librarySync.checking.previewLoading")}
                </p>
                <p className="text-[12px] text-text-tertiary mt-0.5">
                  {t("settings.librarySync.checking.subtitle")}
                </p>
              </div>
            </div>
          )}

          {/* Inline Legacy Preview Error State (keeps mode selector usable) */}
          {!stage.loadingPreview && !stage.preview && stage.previewError && selectedLegacyMode && (
            <div
              role="alert"
              data-testid="library-sync-legacy-preview-error"
              className="bg-danger-tint border border-danger/25 rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
            >
              <div className="flex items-start gap-3 min-w-0 flex-1">
                <ShieldAlert size={18} className="text-danger shrink-0 mt-0.5" />
                <div className="min-w-0">
                  <p className="text-[13.5px] font-semibold text-text-primary leading-snug">
                    {t("settings.librarySync.preview.modePreviewFailedTitle")}
                  </p>
                  <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.5] break-words">
                    {stage.previewError}
                  </p>
                </div>
              </div>
              <Button
                variant="secondary"
                size="sm"
                data-testid="library-sync-legacy-preview-retry-btn"
                disabled={submitting}
                onClick={() => handleSwitchLegacyMode(selectedLegacyMode)}
              >
                <RefreshCw size={13.5} />
                <span>{t("settings.librarySync.actions.retry")}</span>
              </Button>
            </div>
          )}

          {stage.preview && (
            <>
              {/* Stale / Changed During Preview Notice */}
              {stage.staleReason && (
                <div
                  role="alert"
                  data-testid="library-sync-stale-preview"
                  className="bg-warning-tint border border-warning/30 rounded-[8px] px-4 py-3.5 flex items-center justify-between gap-4 flex-wrap"
                >
                  <div className="flex items-start gap-2.5 min-w-0 flex-1">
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
                      if (stage.legacyChoice) {
                        void handleCheckIcloud(
                          stage.accountSwitchApproved ? "account_switch" : stage.checkMode,
                          {
                            preferredLegacyMode: stage.legacyChoice.selectedMode,
                            keepLegacyShell: stage.legacyChoice,
                          },
                        );
                      } else if (
                        stage.preview!.scenario === "empty_destination" ||
                        stage.preview!.scenario === "join_existing_v2"
                      ) {
                        void handleCheckIcloud(
                          stage.accountSwitchApproved ? "account_switch" : stage.checkMode,
                        );
                      } else {
                        void handleRequestPreview({
                          scenario: stage.preview!.scenario as SyncPreviewScenario,
                          accountSwitchApproved: stage.accountSwitchApproved,
                          checkMode: stage.checkMode,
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
                <div className="bg-accent-tint/60 border border-accent/25 rounded-[8px] px-4 py-3 text-[13px] text-text-primary leading-[1.5]">
                  {t("settings.librarySync.preview.accountSwitchNotice")}
                </div>
              )}

              {/* Subsequent Legacy Writes Warning */}
              {stage.preview.subsequentLegacyWritesCount > 0 && (
                <div className="bg-warning-tint border border-warning/25 rounded-[8px] px-4 py-3 flex items-start gap-2.5">
                  <AlertTriangle size={16} className="text-warning shrink-0 mt-0.5" />
                  <p className="text-[12.5px] text-text-secondary leading-[1.5]">
                    {t("settings.librarySync.preview.subsequentLegacyWrites", {
                      count: stage.preview.subsequentLegacyWritesCount,
                    })}
                  </p>
                </div>
              )}

              {/* Real Preview Counts (Frames 02 / 03 / #395 Fresh Start) */}
              {stage.preview.scenario === "fresh_start_from_mac" ? (
                stage.preview.canCommit ? (
                  <div
                    data-testid="library-sync-fresh-verified-card"
                    className="dawn-inset rounded-[10px] px-5 py-4 flex items-center justify-between gap-4"
                  >
                    <div className="flex items-start gap-3.5 min-w-0 flex-1">
                      <div className="size-10 rounded-[9px] bg-success-tint text-success flex items-center justify-center shrink-0">
                        <Laptop size={18} />
                      </div>
                      <div className="min-w-0">
                        <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                          {t("settings.librarySync.freshStart.verifiedTitle", {
                            books: t("settings.librarySync.freshStart.verifiedBooks", {
                              count: stage.preview.counts.readableLocalBooks,
                            }),
                            highlights: t("settings.librarySync.freshStart.verifiedHighlights", {
                              count: stage.preview.counts.localHighlights ?? 0,
                            }),
                            notes: t("settings.librarySync.freshStart.verifiedNotes", {
                              count: stage.preview.counts.localNotes ?? 0,
                            }),
                          })}
                        </p>
                        <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                          {t("settings.librarySync.freshStart.verifiedSub")}
                        </p>
                      </div>
                    </div>
                    <div
                      aria-hidden="true"
                      className="hidden sm:flex items-center gap-1.5 text-text-tertiary shrink-0"
                    >
                      <ArrowRight size={14} />
                      <Cloud size={17} />
                    </div>
                  </div>
                ) : null
              ) : (
              <section className="flex flex-col gap-2">
                {stage.preview.scenario === "empty_destination" ? (
                  <div className="dawn-inset rounded-[10px] px-5 py-4 grid grid-cols-2 gap-4">
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.toUpload}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricBooksToUpload")}
                      </p>
                    </div>
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.toDownload}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricToDownload")}
                      </p>
                    </div>
                  </div>
                ) : stage.preview.scenario === "join_existing_v2" &&
                  stage.preview.counts.localBooks === 0 ? (
                  <div className="dawn-inset rounded-[10px] px-5 py-4 grid grid-cols-3 gap-4">
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.remoteOrSourceBooks}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricInIcloud")}
                      </p>
                    </div>
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.localBooks}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricOnMac")}
                      </p>
                    </div>
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.toDownload}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricToDownload")}
                      </p>
                    </div>
                  </div>
                ) : stage.preview.scenario === "join_existing_v2" ? (
                  <div className="dawn-inset rounded-[10px] px-5 py-4 grid grid-cols-2 sm:grid-cols-4 gap-4">
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.totalBooksAfter}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricBooksAfterSync")}
                      </p>
                    </div>
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.toUpload}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricToUpload")}
                      </p>
                    </div>
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.toDownload}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricToDownload")}
                      </p>
                    </div>
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.inBoth}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricInBoth")}
                      </p>
                    </div>
                  </div>
                ) : (
                  <div className="dawn-inset rounded-[10px] px-5 py-4 grid grid-cols-2 sm:grid-cols-3 gap-4">
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.totalBooksAfter}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricTotalAfter")}
                      </p>
                    </div>
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.localBooks}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricOnMac")}
                      </p>
                    </div>
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.remoteOrSourceBooks}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricInIcloud")}
                      </p>
                    </div>
                    {stage.preview.scenario !== "legacy_local_copy_back" && (
                      <div>
                        <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                          {stage.preview.counts.toUpload}
                        </p>
                        <p className="text-[12px] text-text-tertiary mt-1">
                          {t("settings.librarySync.preview.metricToUpload")}
                        </p>
                      </div>
                    )}
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.toDownload}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricToDownload")}
                      </p>
                    </div>
                    <div>
                      <p className="text-[20px] font-semibold text-text-primary tabular-nums leading-tight">
                        {stage.preview.counts.inBoth}
                      </p>
                      <p className="text-[12px] text-text-tertiary mt-1">
                        {t("settings.librarySync.preview.metricInBoth")}
                      </p>
                    </div>
                  </div>
                )}

                {(stage.preview.counts.staleDeletedBooksSuppressed > 0 ||
                  stage.preview.counts.provenLocalUnpublishedEdits > 0 ||
                  stage.preview.alreadyMigratedRepeatJoin) && (
                  <div className="flex flex-col gap-1 text-[12.5px] text-text-tertiary leading-[1.45] pt-0.5">
                    {stage.preview.alreadyMigratedRepeatJoin && (
                      <p>{t("settings.librarySync.preview.repeatJoinNote")}</p>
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
              )}

              {/* Auto Keep-Both Reassurance Card (Frame 02, B0caF) */}
              {showAutoKeepBothReassurance && (
                <div
                  data-testid="library-sync-auto-keep-both-note"
                  className="bg-accent-tint/55 border border-accent/25 rounded-[10px] px-4 py-3.5 flex items-start gap-3"
                >
                  <GitBranch size={16} className="text-accent-on-tint shrink-0 mt-0.5" />
                  <div className="min-w-0 flex flex-col gap-1">
                    <p className="text-[13.5px] font-semibold text-accent-on-tint leading-snug">
                      {t("settings.librarySync.preview.autoKeepBothTitle")}
                    </p>
                    <p className="text-[12.5px] text-text-secondary leading-[1.5]">
                      {t("settings.librarySync.preview.autoKeepBothBody")}
                    </p>
                  </div>
                </div>
              )}

              {/* Missing / Waiting Originals (Frame 04 / #395 Frame 03) */}
              {stage.preview.missingOriginals.length > 0 && (
                <section
                  data-testid="library-sync-missing-originals"
                  className="flex flex-col gap-2.5"
                >
                  <SettingsOverline>
                    {stage.preview.scenario === "fresh_start_from_mac"
                      ? t("settings.librarySync.freshStart.verifiedCountOverline", {
                          verified: stage.preview.counts.readableLocalBooks,
                          total: stage.preview.counts.localBooks,
                        })
                      : t("settings.librarySync.originalsOverline")}
                  </SettingsOverline>
                  <SettingsGroup>
                    {stage.preview.missingOriginals.map((item, idx) => {
                      const isFreshStart = stage.preview!.scenario === "fresh_start_from_mac";
                      const isWaiting = !isFreshStart && item.status === "waiting";
                      const isFirstWaiting =
                        isWaiting &&
                        stage.preview!.missingOriginals.findIndex((m) => m.status === "waiting") ===
                          idx;
                      const statusTone = isFreshStart
                        ? "warning"
                        : isWaiting
                          ? "warning"
                          : "danger";
                      const statusKey = isFreshStart
                        ? item.status === "missing"
                          ? "settings.librarySync.freshStart.missingOnMacBadge"
                          : "settings.librarySync.freshStart.unavailableOnMacBadge"
                        : isWaiting
                          ? "settings.librarySync.originalStatus.waiting"
                          : item.status === "missing"
                            ? "settings.librarySync.originalStatus.missing"
                            : "settings.librarySync.originalStatus.unavailable";
                      const descKey = isFreshStart
                        ? item.status === "missing"
                          ? "settings.librarySync.freshStart.missingLocalDesc"
                          : "settings.librarySync.freshStart.unavailableLocalDesc"
                        : isWaiting
                          ? "settings.librarySync.preview.originalWaitingDesc"
                          : item.status === "missing"
                            ? "settings.librarySync.preview.originalMissingDesc"
                            : "settings.librarySync.preview.originalUnavailableDesc";
                      return (
                        <div
                          key={item.bookId}
                          className="px-4 py-3.5 flex items-center justify-between gap-4 flex-wrap"
                        >
                          <div className="flex items-start gap-3 min-w-0 flex-1">
                            <div
                              className={`size-9 rounded-[8px] flex items-center justify-center shrink-0 mt-0.5 ${
                                isWaiting || isFreshStart
                                  ? "bg-warning-tint text-warning"
                                  : "bg-danger-tint text-danger"
                              }`}
                            >
                              {isWaiting ? (
                                <CloudDownload size={16} />
                              ) : (
                                <AlertTriangle size={16} />
                              )}
                            </div>
                            <div className="min-w-0 flex-1">
                              <p className="text-[14px] font-semibold text-text-primary leading-snug">
                                {item.title}
                              </p>
                              <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                                {item.author ? `${item.author} · ` : ""}
                                {t(descKey)}
                              </p>
                            </div>
                          </div>
                          <div className="shrink-0 flex items-center gap-2">
                            {isFirstWaiting ? (
                              <Button
                                variant="secondary"
                                size="sm"
                                data-testid="library-sync-download-originals-btn"
                                onClick={() =>
                                  void handleRequestPreview({
                                    scenario: stage.preview!.scenario as SyncPreviewScenario,
                                    inspectionHandle: stage.inspectionHandle,
                                    accountSwitchApproved: stage.accountSwitchApproved,
                                    materializeEvicted: true,
                                    checkMode: stage.checkMode,
                                    legacyChoice: stage.legacyChoice,
                                    allowStaleFallback: true,
                                  })
                                }
                              >
                                <RefreshCw size={13.5} />
                                <span>{t("settings.librarySync.actions.downloadOriginals")}</span>
                              </Button>
                            ) : (
                              <StatusBadge tone={statusTone} label={t(statusKey)} />
                            )}
                          </div>
                        </div>
                      );
                    })}
                  </SettingsGroup>
                  <div className="flex items-center justify-between gap-3 flex-wrap pt-0.5">
                    <p className="text-[12.5px] text-text-tertiary flex items-center gap-1.5">
                      <ShieldCheck size={14} className="shrink-0" />
                      <span>
                        {stage.preview.scenario === "fresh_start_from_mac"
                          ? t("settings.librarySync.freshStart.blockedSafetyNote")
                          : t("settings.librarySync.preview.blockedSafeNote")}
                      </span>
                    </p>
                    {stage.preview.scenario !== "fresh_start_from_mac" &&
                      !stage.preview.missingOriginals.some((m) => m.status === "waiting") && (
                        <Button
                          variant="secondary"
                          size="sm"
                          data-testid="library-sync-recheck-originals-btn"
                          onClick={() =>
                            void handleRequestPreview({
                              scenario: stage.preview!.scenario as SyncPreviewScenario,
                              inspectionHandle: stage.inspectionHandle,
                              accountSwitchApproved: stage.accountSwitchApproved,
                              checkMode: stage.checkMode,
                              legacyChoice: stage.legacyChoice,
                              allowStaleFallback: true,
                            })
                          }
                        >
                          <RefreshCw size={13.5} />
                          <span>{t("settings.librarySync.actions.checkAgain")}</span>
                        </Button>
                      )}
                  </div>
                </section>
              )}

              {/* Blockers */}
              {(() => {
                const visibleBlockers =
                  stage.preview.scenario === "fresh_start_from_mac" &&
                  stage.preview.missingOriginals.length > 0
                    ? stage.preview.blockers.filter(
                        (b) => b.code !== "unresolved_book_originals",
                      )
                    : stage.preview.blockers;
                if (visibleBlockers.length === 0) return null;
                return (
                <section data-testid="library-sync-blockers" className="flex flex-col gap-2.5">
                  <SettingsOverline>{t("settings.librarySync.blockersOverline")}</SettingsOverline>
                  <div className="flex flex-col gap-2.5">
                    {visibleBlockers.map((blocker, idx) => {
                      const { titleKey, bodyKey } = blockerTranslationKeys(blocker.code);

                      return (
                        <div
                          key={`${blocker.code}-${idx}`}
                          className="bg-danger-tint/70 border border-danger/25 rounded-[8px] px-4 py-3.5 flex flex-col gap-2"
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
                                        scenario: stage.preview!.scenario as SyncPreviewScenario,
                                        inspectionHandle: stage.inspectionHandle,
                                        explicitBaselineId: cid,
                                        accountSwitchApproved: stage.accountSwitchApproved,
                                        checkMode: stage.checkMode,
                                        legacyChoice: stage.legacyChoice,
                                        allowStaleFallback: true,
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
                    visibleBlockers.some((b) => b.retryable)) &&
                    stage.preview.scenario !== "fresh_start_from_mac" &&
                    !stage.preview.missingOriginals.some((m) => m.status === "waiting") && (
                      <div className="flex justify-start">
                        <Button
                          variant="secondary"
                          size="sm"
                          data-testid="library-sync-check-again-btn"
                          onClick={() =>
                            void handleRequestPreview({
                              scenario: stage.preview!.scenario as SyncPreviewScenario,
                              inspectionHandle: stage.inspectionHandle,
                              accountSwitchApproved: stage.accountSwitchApproved,
                              materializeEvicted: stage.preview!.hasRetryableEvictedItems,
                              checkMode: stage.checkMode,
                              legacyChoice: stage.legacyChoice,
                              allowStaleFallback: true,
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
                );
              })()}

              {/* Explicit Inline Conflict Resolution (only for non-auto-kept required conflicts) */}
              {explicitConflicts.length > 0 && (
                <section
                  data-testid="library-sync-conflicts"
                  className="flex flex-col gap-2.5"
                >
                  <SettingsOverline>{t("settings.librarySync.conflictsOverline")}</SettingsOverline>
                  <p className="text-[13px] text-text-secondary">
                    {t("settings.librarySync.conflict.subtitle", {
                      count: explicitConflicts.length,
                    })}
                  </p>
                  <div className="flex flex-col gap-3">
                    {explicitConflicts.map((conflict) => {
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
                          className="dawn-inset rounded-[8px] p-4 flex flex-col gap-3 border border-border-subtle"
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
                            <p className="text-[12.5px] text-text-secondary mt-1 break-words">
                              {t("settings.librarySync.conflict.thisMacLabel", {
                                summary: localVal,
                              })}{" "}
                              ·{" "}
                              {t("settings.librarySync.conflict.icloudLabel", {
                                summary: remoteVal,
                              })}
                            </p>
                          </div>

                          <div
                            className="flex flex-col gap-2"
                            role="radiogroup"
                            aria-label={titleText}
                          >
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

              {/* Mandatory Managed-Storage Disclosure (W2FvM — NEVER shown for local-only copy-back or blocked fresh start) */}
              {stage.preview.requiresUploadConsent &&
                stage.preview.scenario !== "legacy_local_copy_back" &&
                (stage.preview.scenario !== "fresh_start_from_mac" ||
                  stage.preview.canCommit) && (
                  <section
                    data-testid="library-sync-disclosure"
                    className="dawn-inset rounded-[10px] p-4 flex flex-col gap-2.5"
                  >
                    <div className="flex items-center gap-2">
                      <ShieldCheck size={16} className="text-accent-on-tint shrink-0" />
                      <p className="text-[14px] font-semibold text-text-primary">
                        {t("settings.librarySync.preview.disclosureTitle")}
                      </p>
                    </div>
                    <div className="flex flex-col gap-1 text-[12px] text-text-secondary leading-[1.5]">
                      <p>{t("settings.librarySync.preview.disclosureScope")}</p>
                      <p>{t("settings.librarySync.preview.disclosureLocalOnly")}</p>
                      <p>{t("settings.librarySync.preview.disclosureDeleteWarning")}</p>
                    </div>
                    <p
                      data-testid="library-sync-disclosure-text"
                      className="text-[12px] text-text-secondary leading-[1.55] pt-2 border-t border-border-subtle"
                    >
                      {t("settings.librarySync.preview.disclosureText")}
                    </p>
                    <label
                      htmlFor="library-sync-disclosure-checkbox"
                      className="flex items-start gap-2.5 cursor-pointer pt-2 border-t border-border-subtle"
                    >
                      <input
                        id="library-sync-disclosure-checkbox"
                        type="checkbox"
                        checked={disclosureChecked}
                        onChange={(e) => setDisclosureChecked(e.target.checked)}
                        className="mt-0.5 accent-accent"
                      />
                      <span className="text-[12.5px] font-medium text-text-primary leading-[1.45]">
                        {t("settings.librarySync.preview.disclosureAckLabel")}
                      </span>
                    </label>
                  </section>
                )}

              {/* Legacy Backup & Pause-Old-Clients Safety Note (Frame 03) */}
              {(stage.preview.scenario === "legacy_local_copy_back" ||
                stage.preview.scenario === "legacy_migrate_to_v2") && (
                <div className="flex items-start gap-2 text-[12.5px] text-text-tertiary leading-[1.45]">
                  <ShieldCheck size={14} className="shrink-0 mt-0.5" />
                  <div className="flex flex-col gap-0.5">
                    <p>{t("settings.librarySync.preview.recoveryBackupNote")}</p>
                    <p>{t("settings.librarySync.preview.recoveryPauseOldClientsNote")}</p>
                  </div>
                </div>
              )}
            </>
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
            {stage.preview?.scenario === "fresh_start_from_mac" && !stage.preview.canCommit ? (
              <Button
                variant="secondary"
                size="sm"
                data-testid="library-sync-fresh-check-again-btn"
                disabled={submitting || stage.loadingPreview}
                onClick={() =>
                  void handleRequestPreview({
                    scenario: "fresh_start_from_mac",
                    inspectionHandle: stage.inspectionHandle,
                    accountSwitchApproved: stage.accountSwitchApproved,
                    checkMode: stage.checkMode,
                    legacyChoice: stage.legacyChoice,
                    allowStaleFallback: true,
                  })
                }
              >
                <RefreshCw size={13.5} />
                <span>{t("settings.librarySync.actions.checkAgain")}</span>
              </Button>
            ) : (stage.preview || selectedLegacyMode) && (
              <Button
                variant="primary"
                size="sm"
                data-testid="library-sync-confirm-btn"
                disabled={!canConfirmPreview}
                onClick={() => {
                  if (stage.preview?.scenario === "fresh_start_from_mac") {
                    setConfirmModal("fresh_start_upload");
                  } else {
                    void handleConfirmPreview();
                  }
                }}
              >
                {submitting && <Loader2 size={13.5} className="animate-spin" />}
                <span>{confirmButtonLabel}</span>
              </Button>
            )}
          </div>
        </div>
      )}

      {/* STAGE 0 (IDLE): OFF STATE OR CONNECTED / ATTENTION STATES */}
      {stage.kind === "idle" && status && (
        <>
          {/* Interrupted Recovery Card (Frame 07 — gated strictly by allowed flags) */}
          {status.recovery.incompleteRun && (
            <section
              data-testid="library-sync-incomplete-recovery"
              className="bg-warning-tint border border-warning/30 rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
            >
              <div className="flex items-start gap-3.5 min-w-0 flex-1">
                <div className="size-10 rounded-[9px] bg-surface-solid/80 text-warning flex items-center justify-center shrink-0">
                  <RotateCcw size={18} />
                </div>
                <div className="min-w-0">
                  <p className="text-[14px] font-semibold text-text-primary">
                    {t("settings.librarySync.recovery.launchResumeTitle")}
                  </p>
                  <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                    {t("settings.librarySync.recovery.launchResumeBody")}
                  </p>
                </div>
              </div>
              <div className="flex flex-wrap items-center gap-2 shrink-0">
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
                    <span>{t("settings.librarySync.actions.restore")}</span>
                  </Button>
                )}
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
              </div>
            </section>
          )}

          {/* Copy-Back Complete Card (Frame 07) */}
          {copyCompleteResult && (
            <section
              data-testid="library-sync-copy-complete"
              className="bg-success-tint border border-success/25 rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
            >
              <div className="flex items-start gap-3.5 min-w-0 flex-1">
                <div className="size-10 rounded-[9px] bg-surface-solid/80 text-success flex items-center justify-center shrink-0">
                  <CheckCircle2 size={18} />
                </div>
                <div className="min-w-0">
                  <p className="text-[14px] font-semibold text-text-primary">
                    {t("settings.librarySync.recovery.copyCompleteTitle")}
                  </p>
                  <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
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
              className="bg-warning-tint border border-warning/30 rounded-[8px] p-4 flex items-start gap-2.5"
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
            <div className="bg-success-tint border border-success/25 rounded-[8px] px-4 py-3 text-[13px] text-text-primary flex items-center gap-2">
              <CheckCircle2 size={15} className="text-success shrink-0" />
              <span>{recoveryNotice}</span>
            </div>
          )}

          {/* Persistent Recovery Re-entry Banner when Off + Missing Books / Legacy Evidence */}
          {!isConnectedOrPaused &&
            !status.recovery.incompleteRun &&
            status.recovery.needsAttention && (
              <section
                data-testid="library-sync-recovery-banner"
                className="bg-warning-tint border border-warning/25 rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
              >
                <div className="flex items-start gap-3 min-w-0 flex-1">
                  <AlertTriangle size={18} className="text-warning shrink-0 mt-0.5" />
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

          {/* 01 · SYNC IS OFF */}
          {!isConnectedOrPaused && (
            <section data-testid="library-sync-off" className="flex flex-col gap-5">
              {/* Provider Row Card */}
              <div className="dawn-inset rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap">
                <div className="flex items-center gap-3.5 min-w-0 flex-1">
                  <div className="size-10 rounded-[9px] bg-accent-tint text-accent-on-tint flex items-center justify-center shrink-0">
                    <Cloud size={19} />
                  </div>
                  <div className="min-w-0">
                    <p className="text-[14.5px] font-semibold text-text-primary leading-snug">
                      {t("settings.librarySync.icloudDriveRow")}
                    </p>
                    <p className="text-[13px] text-text-tertiary mt-0.5 leading-snug">
                      {t("settings.librarySync.icloudDriveOffMeta", {
                        count: status.recovery.totalLocalBooks,
                      })}
                    </p>
                  </div>
                </div>
                <Button
                  variant="primary"
                  size="sm"
                  data-testid="library-sync-check-btn"
                  onClick={() => void handleCheckIcloud("auto")}
                >
                  {t("settings.librarySync.actions.checkIcloud")}
                </Button>
              </div>

              {/* HOW IT WORKS Expectations Card */}
              <div
                data-testid="library-sync-how-it-works"
                className="flex flex-col gap-2.5"
              >
                <SettingsOverline>
                  {t("settings.librarySync.howItWorksOverline")}
                </SettingsOverline>
                <SettingsGroup>
                  <div className="px-5 py-3.5 flex items-start gap-3.5">
                    <BookOpen size={17} className="text-text-secondary shrink-0 mt-0.5" />
                    <div className="min-w-0">
                      <p className="text-[13.5px] font-semibold text-text-primary leading-snug">
                        {t("settings.librarySync.howItWorks.oneLibraryTitle")}
                      </p>
                      <p className="text-[12.5px] text-text-tertiary mt-0.5 leading-[1.45]">
                        {t("settings.librarySync.howItWorks.oneLibraryDesc")}
                      </p>
                    </div>
                  </div>
                  <div className="px-5 py-3.5 flex items-start gap-3.5">
                    <HardDrive size={17} className="text-text-secondary shrink-0 mt-0.5" />
                    <div className="min-w-0">
                      <p className="text-[13.5px] font-semibold text-text-primary leading-snug">
                        {t("settings.librarySync.howItWorks.offlineTitle")}
                      </p>
                      <p className="text-[12.5px] text-text-tertiary mt-0.5 leading-[1.45]">
                        {t("settings.librarySync.howItWorks.offlineDesc")}
                      </p>
                    </div>
                  </div>
                  <div className="px-5 py-3.5 flex items-start gap-3.5">
                    <Eye size={17} className="text-text-secondary shrink-0 mt-0.5" />
                    <div className="min-w-0">
                      <p className="text-[13.5px] font-semibold text-text-primary leading-snug">
                        {t("settings.librarySync.howItWorks.reviewTitle")}
                      </p>
                      <p className="text-[12.5px] text-text-tertiary mt-0.5 leading-[1.45]">
                        {t("settings.librarySync.howItWorks.reviewDesc")}
                      </p>
                    </div>
                  </div>
                </SettingsGroup>
              </div>

              <p className="text-[12.5px] text-text-tertiary leading-[1.5]">
                {t("settings.librarySync.offFootnote")}
              </p>

              {/* Show Restore Backup option if lastCompletedRecovery has verified backup and copyCompleteResult isn't already showing */}
              {!copyCompleteResult &&
                !status.recovery.incompleteRun &&
                status.recovery.lastCompletedRecovery?.hasVerifiedBackup && (
                  <div className="flex justify-start">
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
                  </div>
                )}
            </section>
          )}

          {/* 05 / 06 / 07 · CONNECTED & PAUSED STATES */}
          {isConnectedOrPaused && (
            <div data-testid="library-sync-connected" className="flex flex-col gap-6">
              {/* #395 Frame 05 · Uploading & verifying fresh start (never shows Review reset…) */}
              {status.state !== "paused_account_mismatch" &&
              status.state !== "paused_verification" &&
              status.state !== "paused_siblings" &&
              status.legacyReset?.status === "verifying_upload" ? (
                <>
                  <div
                    data-testid="library-sync-fresh-verifying-card"
                    className="dawn-inset rounded-[10px] px-5 py-4 flex items-center justify-between gap-4 flex-wrap"
                  >
                    <div className="flex items-start gap-3.5 min-w-0 flex-1">
                      <div className="size-10 rounded-[9px] bg-accent-tint text-accent-on-tint flex items-center justify-center shrink-0">
                        <CloudUpload size={18} />
                      </div>
                      <div className="min-w-0">
                        <p className="text-[15px] font-semibold text-text-primary leading-snug">
                          {t("settings.librarySync.freshStart.verifyingTitle")}
                        </p>
                        <p className="text-[12.5px] text-text-secondary mt-0.5 leading-[1.45]">
                          {t("settings.librarySync.freshStart.verifyingSubtitle")}
                        </p>
                      </div>
                    </div>
                    {status.state === "pending_confirmation" ||
                    status.state.startsWith("paused_") ||
                    status.state === "error" ? (
                      <Button
                        variant="secondary"
                        size="sm"
                        data-testid="library-sync-retry-btn"
                        disabled={actionBusy}
                        onClick={() => void handleRetrySync()}
                      >
                        <RefreshCw size={13.5} className={actionBusy ? "animate-spin" : ""} />
                        <span>{t("settings.librarySync.actions.retry")}</span>
                      </Button>
                    ) : (
                      <Button
                        variant="secondary"
                        size="sm"
                        data-testid="library-sync-recheck-verifying-btn"
                        disabled={actionBusy}
                        onClick={() => void handleSyncNow()}
                      >
                        <RefreshCw size={13.5} className={actionBusy ? "animate-spin" : ""} />
                        <span>{t("settings.librarySync.actions.checkAgain")}</span>
                      </Button>
                    )}
                  </div>

                  <section className="flex flex-col gap-2.5">
                    <SettingsOverline>
                      {t("settings.librarySync.freshStart.firstSyncOverline")}
                    </SettingsOverline>
                    <SettingsGroup>
                      <div className="px-5 py-3.5 flex items-start gap-3.5">
                        <div className="size-7 rounded-full bg-success-tint text-success flex items-center justify-center shrink-0 mt-0.5">
                          {status.legacyReset.uploadedBooks >= status.legacyReset.totalBooks &&
                          status.legacyReset.totalBooks > 0 ? (
                            <CheckCircle2 size={15} />
                          ) : (
                            <Loader2 size={15} className="animate-spin" />
                          )}
                        </div>
                        <div className="min-w-0">
                          <p className="text-[14px] font-semibold text-text-primary leading-snug">
                            {t("settings.librarySync.freshStart.uploadedCountTitle", {
                              uploaded: status.legacyReset.uploadedBooks,
                              total: status.legacyReset.totalBooks,
                            })}
                          </p>
                          <p className="text-[12.5px] text-text-tertiary mt-0.5 leading-snug">
                            {t("settings.librarySync.freshStart.uploadedCountHint", {
                              count: status.legacyReset.totalBooks,
                              total: status.legacyReset.totalBooks,
                            })}
                          </p>
                        </div>
                      </div>
                      <div className="px-5 py-3.5 flex items-start gap-3.5">
                        <div className="size-7 rounded-full bg-accent-tint text-accent-on-tint flex items-center justify-center shrink-0 mt-0.5">
                          <RefreshCw size={14} className="animate-spin" />
                        </div>
                        <div className="min-w-0">
                          <p className="text-[14px] font-semibold text-text-primary leading-snug">
                            {t("settings.librarySync.freshStart.checkingCopyTitle")}
                          </p>
                          <p className="text-[12.5px] text-text-tertiary mt-0.5 leading-snug">
                            {t("settings.librarySync.freshStart.checkingCopyHint")}
                          </p>
                        </div>
                      </div>
                    </SettingsGroup>
                    <p className="text-[12.5px] text-text-tertiary leading-[1.45]">
                      {t("settings.librarySync.freshStart.verifyingFootnote")}
                    </p>
                  </section>

                  <section className="flex flex-col gap-2.5">
                    <SettingsOverline>
                      {t("settings.librarySync.thisMacOverline")}
                    </SettingsOverline>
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
                          <span>{t("settings.librarySync.actions.disconnectOpen")}</span>
                        </Button>
                      </SettingsRow>
                    </SettingsGroup>
                  </section>
                </>
              ) : (
                <>
              {/* Top Status / Attention Card */}
              {renderConnectedStatusCard()}

              {/* Account Mismatch Protected Summary + Action Bar (Frame 06) */}
              {status.state === "paused_account_mismatch" ? (
                <>
                  {(() => {
                    const pendingUploads = Math.max(
                      status.pausedAccountInfo?.pendingUploadCount ?? 0,
                      status.connectedLibrary?.pendingUploads ?? 0,
                    );
                    const conn = status.connectedLibrary;
                    if (pendingUploads === 0 && !conn) return null;
                    return (
                      <section className="flex flex-col gap-2.5">
                        <SettingsOverline>
                          {t("settings.librarySync.protectedOverline")}
                        </SettingsOverline>
                        <SettingsGroup>
                          {pendingUploads > 0 && (
                            <SettingsRow
                              title={
                                <span data-testid="library-sync-pending-summary">
                                  {t("settings.librarySync.activity.pendingUploads", {
                                    count: pendingUploads,
                                  })}
                                </span>
                              }
                              hint={t("settings.librarySync.activity.protectedPendingHint")}
                            >
                              <span className="text-[12.5px] text-text-secondary">
                                {t("settings.librarySync.savedLocally")}
                              </span>
                            </SettingsRow>
                          )}
                          {conn && (
                            <SettingsRow
                              title={t("settings.librarySync.activity.onThisMac")}
                              hint={
                                <span>
                                  {t("settings.librarySync.activity.booksReady", {
                                    available: conn.availableOfflineBooks,
                                    total: conn.totalBooks,
                                  })}
                                  {" · "}
                                  <span data-testid="library-sync-last-verified">
                                    {lastVerifiedText}
                                  </span>
                                </span>
                              }
                            >
                              <span className="font-mono text-[13px] text-text-secondary tabular-nums">
                                {conn.availableOfflineBooks} / {conn.totalBooks}
                              </span>
                            </SettingsRow>
                          )}
                        </SettingsGroup>
                      </section>
                    );
                  })()}

                  {/* Paused Account Action Row */}
                  <div className="flex items-center justify-between gap-2.5 flex-wrap">
                    {status.pausedAccountInfo?.requiresFreshSetup ? (
                      <div className="ml-auto">
                        <Button
                          variant="primary"
                          size="sm"
                          data-testid="library-sync-reapproval-disconnect-btn"
                          disabled={actionBusy}
                          onClick={() => void handleOpenDisconnectModal()}
                        >
                          {t("settings.librarySync.actions.disconnectOpen")}
                        </Button>
                      </div>
                    ) : (
                      <>
                        <div className="flex flex-wrap items-center gap-2">
                          <Button
                            variant="secondary"
                            size="sm"
                            data-testid="library-sync-disconnect-open-btn"
                            disabled={actionBusy}
                            onClick={() => void handleOpenDisconnectModal()}
                          >
                            {t("settings.librarySync.actions.disconnectOpen")}
                          </Button>
                          <Button
                            variant="secondary"
                            size="sm"
                            disabled={actionBusy}
                            onClick={() => setConfirmModal("switch_account")}
                          >
                            {t("settings.librarySync.actions.switchAccount")}
                          </Button>
                        </div>
                        {sameAccountResumable ? (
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
                            {t("settings.librarySync.actions.checkIcloudAction")}
                          </Button>
                        )}
                      </>
                    )}
                  </div>

                  {renderFailedDownloadsSection()}

                  {/* Eligible Backup Restore under paused_account_mismatch */}
                  {!copyCompleteResult &&
                    !status.recovery.incompleteRun &&
                    status.recovery.lastCompletedRecovery?.hasVerifiedBackup && (
                      <section className="flex flex-col gap-2.5">
                        <SettingsOverline>
                          {t("settings.librarySync.thisMacOverline")}
                        </SettingsOverline>
                        <SettingsGroup>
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
                        </SettingsGroup>
                      </section>
                    )}
                </>
              ) : (
                <>
                  {/* ON THIS MAC Summary Card (Frame 05 / 07) */}
                  {status.connectedLibrary && (
                    <section className="flex flex-col gap-2.5">
                      <SettingsOverline>
                        {t("settings.librarySync.activityOverline")}
                      </SettingsOverline>
                      <SettingsGroup>
                        <SettingsRow
                          title={t("settings.librarySync.activity.booksReady", {
                            available: status.connectedLibrary.availableOfflineBooks,
                            total: status.connectedLibrary.totalBooks,
                          })}
                          hint={
                            <span data-testid="library-sync-pending-summary">
                              {pendingSummaryText}
                            </span>
                          }
                        >
                          <span className="font-mono text-[13px] text-text-secondary tabular-nums">
                            {status.connectedLibrary.availableOfflineBooks} /{" "}
                            {status.connectedLibrary.totalBooks}
                          </span>
                        </SettingsRow>
                        {status.state !== "up_to_date" && (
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
                        )}
                      </SettingsGroup>
                    </section>
                  )}

                  {renderFailedDownloadsSection()}

                  {/* #395 Frames 06 / 08 / 09 / 10 / 11 · Earlier Quill files in iCloud */}
                  {renderLegacyResetSection()}

                  {/* THIS MAC: Disconnect & Eligible Backup Restore */}
                  <section className="flex flex-col gap-2.5">
                    <SettingsOverline>
                      {t("settings.librarySync.thisMacOverline")}
                    </SettingsOverline>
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
            </div>
          )}
        </>
      )}

      {/* 08 · Short Confirmation Dialog: Disconnect */}
      <ConfirmModal
        open={confirmModal === "disconnect"}
        testId="library-sync-disconnect-dialog"
        icon={<Unplug size={17} />}
        iconClassName="bg-accent-tint text-accent-on-tint"
        title={t("settings.librarySync.disconnectDialog.title")}
        body={(() => {
          const pendingUploads = Math.max(
            status?.connectedLibrary?.pendingUploads ?? 0,
            status?.pausedAccountInfo?.pendingUploadCount ?? 0,
          );
          const pendingDownloads = status?.connectedLibrary?.pendingDownloads ?? 0;
          const availableBooks = status?.connectedLibrary?.availableOfflineBooks;
          if (pendingUploads > 0 && pendingDownloads > 0) {
            const remaining = t("settings.librarySync.disconnectDialog.remainingBooks", {
              count: pendingDownloads,
            });
            if (availableBooks !== undefined) {
              const downloaded = t("settings.librarySync.disconnectDialog.downloadedBooks", {
                count: availableBooks,
              });
              return t("settings.librarySync.disconnectDialog.bodyPendingWithAvailable", {
                count: pendingUploads,
                uploads: pendingUploads,
                downloaded,
                remaining,
              });
            }
            return t("settings.librarySync.disconnectDialog.bodyPending", {
              count: pendingUploads,
              uploads: pendingUploads,
              remaining,
            });
          }
          if (pendingUploads > 0) {
            return t("settings.librarySync.disconnectDialog.bodyPendingUploadsOnly", {
              count: pendingUploads,
              uploads: pendingUploads,
            });
          }
          if (pendingDownloads > 0) {
            return t("settings.librarySync.disconnectDialog.bodyPendingDownloadsOnly", {
              count: pendingDownloads,
              downloads: pendingDownloads,
            });
          }
          return t("settings.librarySync.disconnectDialog.bodyClean");
        })()}
        secondaryBody={t("settings.librarySync.disconnectDialog.secondaryNote")}
        cancelLabel={t("common.cancel")}
        confirmLabel={t("settings.librarySync.actions.disconnectConfirm")}
        busy={actionBusy}
        onCancel={() => setConfirmModal(null)}
        onConfirm={() => void handleDisconnectConfirm()}
      />

      {/* 08 · Short Confirmation Dialog: Switch Apple Account */}
      <ConfirmModal
        open={confirmModal === "switch_account"}
        testId="library-sync-switch-account-dialog"
        icon={<User size={17} />}
        iconClassName="bg-warning-tint text-warning"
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

      {/* #395 Frame 04 · Start Fresh Upload Confirmation Dialog (Cancel focused by default) */}
      <ConfirmModal
        open={
          confirmModal === "fresh_start_upload" &&
          stage.kind === "preview" &&
          stage.preview?.scenario === "fresh_start_from_mac"
        }
        testId="library-sync-fresh-upload-dialog"
        cancelTestId="library-sync-fresh-upload-cancel-btn"
        confirmTestId="library-sync-fresh-upload-confirm-btn"
        icon={<CloudUpload size={18} />}
        iconClassName="bg-accent-tint text-accent-on-tint"
        title={t("settings.librarySync.freshStart.uploadDialogTitle")}
        body={t("settings.librarySync.freshStart.uploadDialogBody", {
          count:
            stage.kind === "preview" && stage.preview
              ? stage.preview.counts.readableLocalBooks
              : 0,
        })}
        secondaryBody={t("settings.librarySync.freshStart.uploadDialogSecondary")}
        note={t("settings.librarySync.freshStart.uploadDialogNote")}
        cancelLabel={t("common.cancel")}
        confirmLabel={t("settings.librarySync.actions.uploadAndStartSyncing")}
        confirmVariant="primary"
        busy={submitting}
        onCancel={() => setConfirmModal(null)}
        onConfirm={() => void handleConfirmPreview()}
      />

      {/* #395 Frame 07 · Destructive Earlier Library Reset Confirmation Dialog (Cancel focused by default) */}
      <ConfirmModal
        open={confirmModal === "legacy_reset" && resetPreview !== null}
        testId="library-sync-legacy-reset-dialog"
        cancelTestId="library-sync-legacy-reset-cancel-btn"
        confirmTestId="library-sync-confirm-reset-btn"
        icon={<Trash2 size={18} />}
        iconClassName="bg-danger-tint text-danger"
        title={t("settings.librarySync.legacyReset.dialogTitle")}
        body={
          resetPreview
            ? resetPreview.totalFiles === 0
              ? t("settings.librarySync.legacyReset.dialogBodyFoldersOnly", {
                  count: Math.max(resetPreview.legacyDirCount, 1),
                })
              : resetPreview.unreadableFiles > 0
                ? t("settings.librarySync.legacyReset.dialogBodyWithUnreadable", {
                    count: resetPreview.unreadableFiles,
                    total: resetPreview.totalFiles,
                    unreadable: resetPreview.unreadableFiles,
                  })
                : t("settings.librarySync.legacyReset.dialogBodyPlain", {
                    count: resetPreview.totalFiles,
                    total: resetPreview.totalFiles,
                  })
            : ""
        }
        details={
          resetPreview ? (
            <div
              data-testid="library-sync-legacy-reset-breakdown"
              className="dawn-inset rounded-[8px] border border-border-subtle divide-y divide-border-subtle"
            >
              <div className="px-3.5 py-2.5 flex items-start gap-2.5">
                <Trash2 size={15} className="text-danger shrink-0 mt-0.5" />
                <div className="min-w-0">
                  <p className="text-[12.5px] font-semibold text-text-primary leading-snug">
                    {t("settings.librarySync.legacyReset.dialogDeleteLabel")}
                  </p>
                  <p className="text-[12px] text-text-secondary mt-0.5 leading-[1.45]">
                    {resetPreview.totalFiles === 0
                      ? t("settings.librarySync.legacyReset.dialogDeleteFoldersOnly", {
                          count: Math.max(resetPreview.legacyDirCount, 1),
                        })
                      : t("settings.librarySync.legacyReset.dialogDeleteBreakdown", {
                          books: t("settings.librarySync.legacyReset.breakdownBooks", {
                            count: resetPreview.bookFiles,
                          }),
                          covers: t("settings.librarySync.legacyReset.breakdownCovers", {
                            count: resetPreview.coverFiles,
                          }),
                          records: t("settings.librarySync.legacyReset.breakdownRecords", {
                            count: resetPreview.recordFiles,
                          }),
                        })}
                  </p>
                </div>
              </div>
              <div className="px-3.5 py-2.5 flex items-start gap-2.5">
                <ShieldCheck size={15} className="text-success shrink-0 mt-0.5" />
                <div className="min-w-0">
                  <p className="text-[12.5px] font-semibold text-text-primary leading-snug">
                    {t("settings.librarySync.legacyReset.dialogKeepLabel")}
                  </p>
                  <p className="text-[12px] text-text-secondary mt-0.5 leading-[1.45]">
                    {t("settings.librarySync.legacyReset.dialogKeepBody", {
                      count: resetPreview.localBooksCount,
                      localBooks: resetPreview.localBooksCount,
                    })}
                  </p>
                </div>
              </div>
            </div>
          ) : null
        }
        warning={t("settings.librarySync.legacyReset.dialogWarning")}
        warningTone="danger"
        cancelLabel={t("common.cancel")}
        confirmLabel={
          resetPreview && resetPreview.totalFiles === 0
            ? t("settings.librarySync.actions.removeEarlierFolders")
            : t("settings.librarySync.actions.deleteAllEarlierFiles", {
                count: resetPreview?.totalFiles ?? 0,
              })
        }
        confirmVariant="danger"
        busy={resetDeleting}
        onCancel={handleCancelLegacyReset}
        onConfirm={() => void handleConfirmLegacyReset()}
      />
    </div>
  );
}
