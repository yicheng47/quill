import { invoke, listen } from "./index";
import type { UnlistenFn } from "./types";

export const PROVIDER_MANAGED_DISCLOSURE_ID = "quill.sync.provider_managed.no_quill_e2ee.v1";

export type LibrarySyncState =
  | "disabled"
  | "off"
  | "up_to_date"
  | "syncing"
  | "pending_confirmation"
  | "paused_low_space"
  | "paused_quota"
  | "paused_offline"
  | "paused_unavailable"
  | "paused_account_mismatch"
  | "paused_unsupported"
  | "paused_verification"
  | "paused_siblings"
  | "error";

export type SyncPreviewScenario =
  | "empty_destination"
  | "join_existing_v2"
  | "legacy_local_copy_back"
  | "legacy_migrate_to_v2";

export type ConflictChoice =
  | "keep_remote_or_baseline"
  | "keep_local_as_new_edit"
  | "keep_both_as_conflict";

export type CheckIcloudOutcome =
  | "preview_ready"
  | "choose_recovery_mode"
  | "multiple_libraries"
  | "same_account_resumable"
  | "reapproval_required"
  | "account_switch_confirmation_needed";

export interface FailedBookDownloadItem {
  bookId: string;
  title: string;
  errorCode: string;
}

export interface SiblingLibrarySummary {
  libraryId: string;
  displayCode: string;
  isConnected: boolean;
  hasPlaceholders: boolean;
}

export interface ConnectedLibrarySummary {
  libraryId: string;
  displayCode: string;
  lastVerifiedSyncAt: number | null;
  pendingUploads: number;
  pendingDownloads: number;
  pendingCoverDownloads: number;
  failedDownloads: FailedBookDownloadItem[];
  totalBooks: number;
  availableOfflineBooks: number;
  siblingLibraries: SiblingLibrarySummary[];
}

export interface PausedAccountSummary {
  libraryId: string;
  displayCode: string;
  pendingUploadCount: number;
  hasUnresolvedStage: boolean;
  reason: "signed_out" | "account_changed" | string;
  requiresFreshSetup: boolean;
}

export interface IncompleteRecoveryRunSummary {
  runId: string;
  scenario: string;
  phase: string;
  canResume: boolean;
  canRollback: boolean;
  canCancel: boolean;
}

export interface CompletedRecoverySummary {
  runId: string;
  scenario: string;
  hasVerifiedBackup: boolean;
}

export interface LocalRecoverySummary {
  needsAttention: boolean;
  missingBookCount: number;
  invalidBookCount: number;
  totalLocalBooks: number;
  readableLocalBooks: number;
  hasLegacyEvidence: boolean;
  incompleteRun: IncompleteRecoveryRunSummary | null;
  lastCompletedRecovery: CompletedRecoverySummary | null;
}

export interface LibrarySyncStatusSnapshot {
  platformSupported: boolean;
  controlsEnabled: boolean;
  disabledReason: string | null;
  state: LibrarySyncState | string;
  connectedLibrary: ConnectedLibrarySummary | null;
  pausedAccountInfo: PausedAccountSummary | null;
  recovery: LocalRecoverySummary;
  errorCode: string | null;
  disclosureId: string;
}

export interface PreviewCountsView {
  totalBooksAfter: number;
  localBooks: number;
  readableLocalBooks: number;
  remoteOrSourceBooks: number;
  toUpload: number;
  toDownload: number;
  inBoth: number;
  missingLocalBooks: number;
  unavailableOriginals: number;
  conflictsRequiringDecision: number;
  staleDeletedBooksSuppressed: number;
  provenLocalUnpublishedEdits: number;
}

export interface MissingOriginalItem {
  bookId: string;
  title: string;
  author: string | null;
  status: "waiting" | "missing" | "unavailable" | string;
}

export interface PreviewConflictItem {
  conflictId: string;
  kind: string;
  domain: string;
  entityId: string;
  bookTitle: string | null;
  bookAuthor: string | null;
  itemLabel: string | null;
  field: string | null;
  localSummary: string;
  remoteSummary: string;
  localValueKind: string | null;
  remoteValueKind: string | null;
  localStatus: string | null;
  remoteStatus: string | null;
  localProgress: number | null;
  remoteProgress: number | null;
  requiresDecision: boolean;
  allowedChoices: ConflictChoice[];
}

export interface PreviewBlockerItem {
  code: string;
  affectedItems: string[];
  candidateIds: string[];
  retryable: boolean;
}

export interface SyncPreviewView {
  previewHandle: string;
  scenario: SyncPreviewScenario | string;
  libraryId: string | null;
  libraryDisplayCode: string | null;
  targetLibraryIsNew: boolean;
  requiresUploadConsent: boolean;
  disclosureId: string | null;
  counts: PreviewCountsView;
  canCommit: boolean;
  alreadyMigratedRepeatJoin: boolean;
  willPublishNewBaseline: boolean;
  missingOriginals: MissingOriginalItem[];
  conflicts: PreviewConflictItem[];
  blockers: PreviewBlockerItem[];
  subsequentLegacyWritesCount: number;
  siblingLibraries: SiblingLibrarySummary[];
  accountSwitchNotice: boolean;
  hasRetryableEvictedItems: boolean;
}

export interface CheckIcloudResult {
  outcome: CheckIcloudOutcome | string;
  inspectionHandle: string;
  libraries: SiblingLibrarySummary[];
  hasLegacyFiles: boolean;
  legacyBookCount: number;
  missingLocalBookCount: number;
  preview: SyncPreviewView | null;
}

export interface ConfirmSyncResult {
  runId: string;
  scenario: string;
  phase: string;
  libraryId: string | null;
  libraryDisplayCode: string | null;
  booksCopiedLocally: number;
  totalLocalBooks: number;
  awaitingRemoteConfirmation: boolean;
  hasVerifiedBackup: boolean;
}

export interface RecoveryActionResult {
  runId: string;
  previousPhase: string | null;
  finalPhase: string;
  restoredFromRollback: boolean;
  restoredFileCount: number;
  removedNewFileCount: number;
  totalLocalBooks: number;
}

export interface SyncLibraryUpdatedPayload {
  bookIds?: string[];
  highlightIds?: string[];
  bookmarkIds?: string[];
  vocabIds?: string[];
  collectionIds?: string[];
  chatIds?: string[];
  coverBookIds?: string[];
  bookFileIds?: string[];
}

export function extractSyncErrorCode(err: unknown): string | null {
  const raw =
    typeof err === "string"
      ? err
      : err instanceof Error
        ? err.message
        : typeof err === "object" && err !== null && "message" in err
          ? String((err as { message: unknown }).message)
          : "";
  const match = raw.match(/sync_error:([a-z0-9_]+)/);
  return match ? match[1] : null;
}

export function getLibrarySyncStatus(): Promise<LibrarySyncStatusSnapshot> {
  return invoke<LibrarySyncStatusSnapshot>("library_sync_get_status");
}

export function checkIcloudLibrary(params?: {
  mode?: "auto" | "recovery_only" | "account_switch";
  targetLibraryId?: string;
  materializeEvicted?: boolean;
}): Promise<CheckIcloudResult> {
  return invoke<CheckIcloudResult>("library_sync_check_icloud", {
    mode: params?.mode ?? null,
    targetLibraryId: params?.targetLibraryId ?? null,
    materializeEvicted: params?.materializeEvicted ?? false,
  });
}

export function previewLibrarySync(params: {
  scenario: SyncPreviewScenario;
  inspectionHandle?: string;
  targetLibraryId?: string;
  explicitBaselineId?: string;
  accountSwitchApproved?: boolean;
  materializeEvicted?: boolean;
}): Promise<SyncPreviewView> {
  return invoke<SyncPreviewView>("library_sync_preview", {
    scenario: params.scenario,
    inspectionHandle: params.inspectionHandle ?? null,
    targetLibraryId: params.targetLibraryId ?? null,
    explicitBaselineId: params.explicitBaselineId ?? null,
    accountSwitchApproved: params.accountSwitchApproved ?? false,
    materializeEvicted: params.materializeEvicted ?? false,
  });
}

export function cancelLibrarySyncPreview(previewHandle?: string): Promise<void> {
  return invoke<void>("library_sync_cancel_preview", {
    previewHandle: previewHandle ?? null,
  });
}

export function confirmLibrarySync(params: {
  previewHandle: string;
  decisions?: Record<string, ConflictChoice>;
  acknowledgedDisclosureId?: string | null;
  accountSwitchConfirmed?: boolean;
}): Promise<ConfirmSyncResult> {
  return invoke<ConfirmSyncResult>("library_sync_confirm", {
    previewHandle: params.previewHandle,
    decisions: params.decisions ?? {},
    acknowledgedDisclosureId: params.acknowledgedDisclosureId ?? null,
    accountSwitchConfirmed: params.accountSwitchConfirmed ?? false,
  });
}

export function syncLibraryNow(): Promise<LibrarySyncStatusSnapshot> {
  return invoke<LibrarySyncStatusSnapshot>("library_sync_sync_now");
}

export function retryLibrarySync(): Promise<LibrarySyncStatusSnapshot> {
  return invoke<LibrarySyncStatusSnapshot>("library_sync_retry");
}

export function retryLibrarySyncBook(bookId: string): Promise<LibrarySyncStatusSnapshot> {
  return invoke<LibrarySyncStatusSnapshot>("library_sync_retry_book", { bookId });
}

export function resumeLibrarySyncSameAccount(): Promise<LibrarySyncStatusSnapshot> {
  return invoke<LibrarySyncStatusSnapshot>("library_sync_resume_same_account");
}

export function disconnectLibrarySync(): Promise<LibrarySyncStatusSnapshot> {
  return invoke<LibrarySyncStatusSnapshot>("library_sync_disconnect");
}

export function resumeLibrarySyncRecovery(runId: string): Promise<RecoveryActionResult> {
  return invoke<RecoveryActionResult>("library_sync_resume_recovery", { runId });
}

export function rollbackLibrarySyncRecovery(runId: string): Promise<RecoveryActionResult> {
  return invoke<RecoveryActionResult>("library_sync_rollback_recovery", { runId });
}

export function cancelLibrarySyncRecovery(runId: string): Promise<RecoveryActionResult> {
  return invoke<RecoveryActionResult>("library_sync_cancel_recovery", { runId });
}

export function onLibrarySyncStatusChanged(
  handler: (payload: unknown) => void,
): Promise<UnlistenFn> {
  return listen<unknown>("sync:status-changed", (event) => handler(event.payload));
}

export function onLibrarySyncLibraryUpdated(
  handler: (payload: SyncLibraryUpdatedPayload) => void,
): Promise<UnlistenFn> {
  return listen<SyncLibraryUpdatedPayload>("sync:library-updated", (event) =>
    handler(event.payload),
  );
}
