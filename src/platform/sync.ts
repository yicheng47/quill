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
  | "legacy_migrate_to_v2"
  | "fresh_start_from_mac";

export type LegacyResetStatus =
  | "verifying_upload"
  | "available"
  | "changed"
  | "deleting"
  | "incomplete"
  | "completed";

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

export interface ConnectedLibrarySummary {
  lastVerifiedSyncAt: number | null;
  pendingUploads: number;
  pendingDownloads: number;
  pendingCoverDownloads: number;
  failedDownloads: FailedBookDownloadItem[];
  totalBooks: number;
  availableOfflineBooks: number;
}

export interface PausedAccountSummary {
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

export interface LegacyResetSummary {
  status: LegacyResetStatus | string;
  uploadedBooks: number;
  totalBooks: number;
  totalFiles: number;
  bookFiles: number;
  coverFiles: number;
  recordFiles: number;
  unreadableFiles: number;
  deletedFiles: number;
  remainingFiles: number;
  remainingDirectories?: number;
  errorCode: string | null;
}

export interface LegacyResetPreviewView {
  resetHandle: string;
  totalFiles: number;
  bookFiles: number;
  coverFiles: number;
  recordFiles: number;
  unreadableFiles: number;
  legacyDirCount: number;
  localBooksCount: number;
  alreadyEmpty: boolean;
}

export interface LegacyResetConfirmResult {
  status: "completed" | "changed" | "incomplete" | string;
  totalFiles: number;
  deletedFiles: number;
  remainingFiles: number;
  localBooksCount: number;
  errorCode: string | null;
}

export interface LibrarySyncStatusSnapshot {
  platformSupported: boolean;
  controlsEnabled: boolean;
  disabledReason: string | null;
  state: LibrarySyncState | string;
  connectedLibrary: ConnectedLibrarySummary | null;
  pausedAccountInfo: PausedAccountSummary | null;
  recovery: LocalRecoverySummary;
  legacyReset?: LegacyResetSummary | null;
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
  localHighlights?: number;
  localNotes?: number;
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
  accountSwitchNotice: boolean;
  hasRetryableEvictedItems: boolean;
}

export interface CheckIcloudResult {
  outcome: CheckIcloudOutcome | string;
  inspectionHandle: string;
  hasLegacyFiles: boolean;
  legacyBookCount: number;
  missingLocalBookCount: number;
  canStartFresh?: boolean;
  preview: SyncPreviewView | null;
}

export interface ConfirmSyncResult {
  runId: string;
  scenario: string;
  phase: string;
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
  materializeEvicted?: boolean;
}): Promise<CheckIcloudResult> {
  return invoke<CheckIcloudResult>("library_sync_check_icloud", {
    mode: params?.mode ?? null,
    materializeEvicted: params?.materializeEvicted ?? false,
  });
}

export function previewLibrarySync(params: {
  scenario: SyncPreviewScenario;
  inspectionHandle?: string;
  explicitBaselineId?: string;
  accountSwitchApproved?: boolean;
  materializeEvicted?: boolean;
}): Promise<SyncPreviewView> {
  return invoke<SyncPreviewView>("library_sync_preview", {
    scenario: params.scenario,
    inspectionHandle: params.inspectionHandle ?? null,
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

export function previewLegacyLibraryReset(): Promise<LegacyResetPreviewView> {
  return invoke<LegacyResetPreviewView>("library_sync_preview_legacy_reset");
}

export function cancelLegacyLibraryResetPreview(resetHandle?: string): Promise<void> {
  return invoke<void>("library_sync_cancel_legacy_reset", {
    resetHandle: resetHandle ?? null,
  });
}

export function confirmLegacyLibraryReset(
  resetHandle: string,
): Promise<LegacyResetConfirmResult> {
  return invoke<LegacyResetConfirmResult>("library_sync_confirm_legacy_reset", {
    resetHandle,
  });
}

export function dismissLegacyLibraryReset(): Promise<LibrarySyncStatusSnapshot> {
  return invoke<LibrarySyncStatusSnapshot>("library_sync_dismiss_legacy_reset");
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

// -----------------------------------------------------------------------------
// Reader positions, conflicting edits, survival & availability (#370 M5c)
// -----------------------------------------------------------------------------

export type BookAvailability =
  | "ready"
  | "downloading"
  | "failed"
  | "offline"
  | "low_space"
  | "disconnected"
  | "missing_local";

export type CoverAvailability = "ready" | "downloading" | "failed" | "missing" | "none";

export type SurvivalEntityKind =
  | "book"
  | "highlight"
  | "bookmark"
  | "vocab_word"
  | "collection"
  | "chat";

export type VariantOrigin = "this_device" | "other_device" | "unknown";

export interface ReadingPositionView {
  status: "unread" | "reading" | "finished";
  progress: number;
  locator: string | null;
}

export interface ReadingPositionOptionView {
  status: "unread" | "reading" | "finished";
  progress: number;
  locator: string | null;
  versionTokens: string[];
  isProjected: boolean;
  isCurrentSession: boolean;
  origin: VariantOrigin | string;
}

export interface ReadingPositionsStateView {
  bookId: string;
  stateToken: string;
  hasConflict: boolean;
  allVersionTokens: string[];
  options: ReadingPositionOptionView[];
}

export interface ResolveReadingPositionResult {
  status: "resolved" | "stale" | "not_found" | string;
  position: ReadingPositionView | null;
  positions: ReadingPositionsStateView | null;
}

export interface NoteVariantView {
  value: string | null;
  versionTokens: string[];
  origin: VariantOrigin | string;
}

export interface SurvivalCauseView {
  kind:
    | "concurrent_keep"
    | "concurrent_field_edit"
    | "concurrent_review"
    | "surviving_descendant"
    | string;
  field: string | null;
  descendantKind: string | null;
  descendantId: string | null;
  reviewCount: number | null;
}

export interface EntitySurvivalView {
  entityKind: SurvivalEntityKind | string;
  entityId: string;
  bookId: string | null;
  stateToken: string;
  deletionVersionTokens: string[];
  causes: SurvivalCauseView[];
  highlightCount: number;
  bookmarkCount: number;
  vocabCount: number;
  chatCount: number;
  collectionMembershipCount: number;
}

export interface EntitySurvivalActionResult {
  status: "kept" | "deleted" | "stale" | "not_found" | string;
  survival: EntitySurvivalView | null;
}

export interface HighlightSyncStateView {
  highlightId: string;
  bookId: string;
  noteStateToken: string;
  deleteStateToken?: string;
  hasNoteConflict: boolean;
  noteVariants: NoteVariantView[];
  allNoteVersionTokens: string[];
  color: string | null;
  survival: EntitySurvivalView | null;
}

export interface ResolveHighlightNoteResult {
  status: "resolved" | "stale" | "not_found" | string;
  note: string | null;
  highlightState: HighlightSyncStateView | null;
}

export interface BookSyncStateView {
  bookId: string;
  bookAvailability: BookAvailability | string;
  coverAvailability: CoverAvailability | string;
  errorCode: string | null;
  positionVariantCount: number;
  hasPositionConflict: boolean;
  survival: EntitySurvivalView | null;
}

export interface BookDeleteStateView {
  bookId: string;
  deleteStateToken: string;
  survival: EntitySurvivalView | null;
}

export interface OpenReadingSessionResult {
  opened: boolean;
  sessionId: string | null;
  bookAvailability: BookAvailability | string;
  coverAvailability: CoverAvailability | string;
  errorCode: string | null;
  position: ReadingPositionView | null;
  positions: ReadingPositionsStateView | null;
  survival: EntitySurvivalView | null;
}

export function getBookSyncStates(bookIds: string[]): Promise<BookSyncStateView[]> {
  if (bookIds.length === 0) return Promise.resolve([]);
  return invoke<BookSyncStateView[]>("sync_get_book_states", { bookIds });
}

export function getBookDeleteState(bookId: string): Promise<BookDeleteStateView | null> {
  return invoke<BookDeleteStateView | null>("sync_get_book_delete_state", { bookId });
}

export function openReadingSession(bookId: string): Promise<OpenReadingSessionResult> {
  return invoke<OpenReadingSessionResult>("sync_open_reading_session", { bookId });
}

export function closeReadingSession(sessionId: string): Promise<void> {
  return invoke<void>("sync_close_reading_session", { sessionId });
}

export function getReadingPositions(
  bookId: string,
  sessionId?: string | null,
): Promise<ReadingPositionsStateView> {
  return invoke<ReadingPositionsStateView>("sync_get_reading_positions", {
    bookId,
    sessionId: sessionId ?? null,
  });
}

export function resolveReadingPosition(params: {
  bookId: string;
  sessionId?: string | null;
  status: "unread" | "reading" | "finished";
  progress: number;
  locator?: string | null;
  shownVersionTokens: string[];
  expectedStateToken: string;
}): Promise<ResolveReadingPositionResult> {
  return invoke<ResolveReadingPositionResult>("sync_resolve_reading_position", {
    bookId: params.bookId,
    sessionId: params.sessionId ?? null,
    status: params.status,
    progress: params.progress,
    locator: params.locator ?? null,
    shownVersionTokens: params.shownVersionTokens,
    expectedStateToken: params.expectedStateToken,
  });
}

export function getHighlightSyncStates(highlightIds: string[]): Promise<HighlightSyncStateView[]> {
  if (highlightIds.length === 0) return Promise.resolve([]);
  return invoke<HighlightSyncStateView[]>("sync_get_highlight_states", { highlightIds });
}

export function resolveHighlightNote(params: {
  highlightId: string;
  note: string | null;
  shownVersionTokens: string[];
  expectedStateToken: string;
}): Promise<ResolveHighlightNoteResult> {
  return invoke<ResolveHighlightNoteResult>("sync_resolve_highlight_note", {
    highlightId: params.highlightId,
    note: params.note,
    shownVersionTokens: params.shownVersionTokens,
    expectedStateToken: params.expectedStateToken,
  });
}

export function getEntitySurvivals(
  entityKind: SurvivalEntityKind,
  entityIds: string[],
): Promise<EntitySurvivalView[]> {
  if (entityIds.length === 0) return Promise.resolve([]);
  return invoke<EntitySurvivalView[]>("sync_get_entity_survivals", { entityKind, entityIds });
}

export function keepSurvivedEntity(params: {
  entityKind: SurvivalEntityKind;
  entityId: string;
  shownDeletionTokens: string[];
  expectedStateToken: string;
}): Promise<EntitySurvivalActionResult> {
  return invoke<EntitySurvivalActionResult>("sync_keep_entity", {
    entityKind: params.entityKind,
    entityId: params.entityId,
    shownDeletionTokens: params.shownDeletionTokens,
    expectedStateToken: params.expectedStateToken,
  });
}

export function deleteSurvivedEntity(params: {
  entityKind: SurvivalEntityKind;
  entityId: string;
  expectedStateToken: string;
}): Promise<EntitySurvivalActionResult> {
  return invoke<EntitySurvivalActionResult>("sync_delete_survived_entity", {
    entityKind: params.entityKind,
    entityId: params.entityId,
    expectedStateToken: params.expectedStateToken,
  });
}
