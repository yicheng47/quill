/** @vitest-environment jsdom */

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

import fs from "node:fs";
import path from "node:path";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../../i18n";
import {
  PROVIDER_MANAGED_DISCLOSURE_ID,
  type CheckIcloudResult,
  type LibrarySyncStatusSnapshot,
  type SyncPreviewView,
} from "../../platform/sync";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn<(cmd: string, args?: Record<string, unknown>) => Promise<unknown>>(),
  statusListeners: new Set<(e: { payload: unknown }) => void>(),
}));

vi.mock("../../platform", () => ({
  invoke: (cmd: string, args?: Record<string, unknown>) =>
    args !== undefined ? mocks.invoke(cmd, args) : mocks.invoke(cmd),
  listen: (event: string, cb: (e: { payload: unknown }) => void) => {
    if (event === "sync:status-changed") {
      mocks.statusListeners.add(cb);
      return Promise.resolve(() => {
        mocks.statusListeners.delete(cb);
      });
    }
    return Promise.resolve(() => {});
  },
}));

import LibrarySyncSettings from "./LibrarySyncSettings";

function baseStatus(overrides: Partial<LibrarySyncStatusSnapshot> = {}): LibrarySyncStatusSnapshot {
  return {
    platformSupported: true,
    controlsEnabled: true,
    disabledReason: null,
    state: "off",
    connectedLibrary: null,
    pausedAccountInfo: null,
    recovery: {
      needsAttention: false,
      missingBookCount: 0,
      invalidBookCount: 0,
      totalLocalBooks: 2,
      readableLocalBooks: 2,
      hasLegacyEvidence: false,
      incompleteRun: null,
      lastCompletedRecovery: null,
    },
    errorCode: null,
    disclosureId: PROVIDER_MANAGED_DISCLOSURE_ID,
    ...overrides,
  };
}

function basePreview(overrides: Partial<SyncPreviewView> = {}): SyncPreviewView {
  return {
    previewHandle: "prev-1",
    scenario: "join_existing_v2",
    requiresUploadConsent: true,
    disclosureId: PROVIDER_MANAGED_DISCLOSURE_ID,
    counts: {
      totalBooksAfter: 5,
      localBooks: 2,
      readableLocalBooks: 2,
      remoteOrSourceBooks: 4,
      toUpload: 1,
      toDownload: 3,
      inBoth: 1,
      missingLocalBooks: 0,
      unavailableOriginals: 0,
      conflictsRequiringDecision: 0,
      staleDeletedBooksSuppressed: 1,
      provenLocalUnpublishedEdits: 1,
    },
    canCommit: true,
    alreadyMigratedRepeatJoin: false,
    willPublishNewBaseline: false,
    missingOriginals: [],
    conflicts: [],
    blockers: [],
    subsequentLegacyWritesCount: 0,
    accountSwitchNotice: false,
    hasRetryableEvictedItems: false,
    ...overrides,
  };
}

describe("LibrarySyncSettings", () => {
  let container: HTMLDivElement;
  let root: Root;

  const flush = async () => {
    for (let i = 0; i < 4; i++) {
      await act(async () => {
        await Promise.resolve();
      });
    }
  };

  beforeEach(async () => {
    await i18n.changeLanguage("en");
    mocks.invoke.mockReset();
    mocks.statusListeners.clear();
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    container.remove();
  });

  it("makes zero iCloud calls on mount and supports checking + cancelling preview cleanly", async () => {
    const pending: { resolve: ((val: CheckIcloudResult) => void) | null } = { resolve: null };
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return baseStatus();
      if (cmd === "library_sync_check_icloud") {
        return new Promise<CheckIcloudResult>((resolve) => {
          pending.resolve = resolve;
        });
      }
      if (cmd === "library_sync_cancel_preview") return null;
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledTimes(1);
    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_get_status");
    expect(container.textContent).toContain("Off");
    expect(container.textContent).toContain("Check iCloud…");

    const checkBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-check-btn"]',
    )!;
    await act(async () => {
      checkBtn.click();
    });
    await flush();

    expect(container.querySelector('[data-testid="library-sync-checking"]')).not.toBeNull();
    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_check_icloud", {
      mode: "auto",
      materializeEvicted: false,
    });

    const cancelBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Cancel"),
    )!;
    await act(async () => {
      cancelBtn.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_cancel_preview", {
      previewHandle: null,
    });
    expect(container.querySelector('[data-testid="library-sync-off"]')).not.toBeNull();

    // Late check resolution after cancel must be ignored.
    pending.resolve?.({
      outcome: "preview_ready",
      inspectionHandle: "late",
      hasLegacyFiles: false,
      legacyBookCount: 0,
      missingLocalBookCount: 0,
      preview: basePreview(),
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-preview"]')).toBeNull();
  });

  it("requires exact managed-storage acknowledgement before upload and handles stale preview refresh", async () => {
    let previewSeq = 0;
    const status = baseStatus();
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return status;
      if (cmd === "library_sync_check_icloud") {
        previewSeq += 1;
        return {
          outcome: "preview_ready",
          inspectionHandle: `insp-${previewSeq}`,
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: basePreview({
            previewHandle: `prev-${previewSeq}`,
            scenario: previewSeq === 1 ? "empty_destination" : "join_existing_v2",
          }),
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_preview") {
        previewSeq += 1;
        return basePreview({ previewHandle: `prev-${previewSeq}` });
      }
      if (cmd === "library_sync_confirm") {
        if (previewSeq === 1) {
          throw "sync_error:stale_preview";
        }
        return {
          runId: "run-1",
          scenario: "join_existing_v2",
          phase: "publishing",
          booksCopiedLocally: 0,
          totalLocalBooks: 5,
          awaitingRemoteConfirmation: true,
          hasVerifiedBackup: true,
        };
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!
        .click();
    });
    await flush();

    // Exact verbatim disclosure text + full upload scope MUST be shown and checkbox starts unchecked.
    const disclosureBox = container.querySelector('[data-testid="library-sync-disclosure"]')!;
    expect(disclosureBox.textContent).toContain("books, covers, reading progress, highlights");
    expect(disclosureBox.textContent).toContain("API keys, login tokens, and app settings");
    expect(disclosureBox.textContent).toContain("Deleted files can continue consuming iCloud storage");
    const disclosureEl = container.querySelector('[data-testid="library-sync-disclosure-text"]');
    expect(disclosureEl?.textContent).toBe(
      "Quill does not encrypt your books, covers, notes, or chats before uploading them. Synced library objects are stored directly in your cloud storage provider under provider-managed storage, with no Quill-managed encryption key or end-to-end encryption claim.",
    );
    const checkbox = container.querySelector<HTMLInputElement>(
      "#library-sync-disclosure-checkbox",
    )!;
    expect(checkbox.checked).toBe(false);

    const confirmBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-confirm-btn"]',
    )!;
    expect(confirmBtn.disabled).toBe(true);

    // Check disclosure -> confirm enabled -> triggers stale_preview -> resets checkbox!
    await act(async () => {
      checkbox.click();
    });
    expect(confirmBtn.disabled).toBe(false);

    await act(async () => {
      confirmBtn.click();
    });
    await flush();

    expect(container.querySelector('[data-testid="library-sync-stale-preview"]')).not.toBeNull();
    expect(container.textContent).toContain("The library changed during preview");
    expect(checkbox.checked).toBe(false);

    // Refresh preview -> checkbox still unchecked -> check & confirm succeeds.
    const refreshBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Refresh preview"),
    )!;
    await act(async () => {
      refreshBtn.click();
    });
    await flush();

    const checkbox2 = container.querySelector<HTMLInputElement>(
      "#library-sync-disclosure-checkbox",
    )!;
    expect(checkbox2.checked).toBe(false);
    await act(async () => {
      checkbox2.click();
    });
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-btn"]')!
        .click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_confirm", {
      previewHandle: "prev-2",
      decisions: {},
      acknowledgedDisclosureId: PROVIDER_MANAGED_DISCLOSURE_ID,
      accountSwitchConfirmed: false,
    });
  });

  it("runs local copy-back without upload consent and blocks stale rollback cleanly", async () => {
    const onLibraryUpdated = vi.fn();
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") {
        return baseStatus({
          recovery: {
            needsAttention: true,
            missingBookCount: 2,
            invalidBookCount: 0,
            totalLocalBooks: 2,
            readableLocalBooks: 0,
            hasLegacyEvidence: true,
            incompleteRun: null,
            lastCompletedRecovery: null,
          },
        });
      }
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "choose_recovery_mode",
          inspectionHandle: "insp-legacy",
          hasLegacyFiles: true,
          legacyBookCount: 2,
          missingLocalBookCount: 2,
          preview: null,
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_preview") {
        return basePreview({
          previewHandle: "prev-copy",
          scenario: "legacy_local_copy_back",
          requiresUploadConsent: false,
          disclosureId: null,
          counts: {
            totalBooksAfter: 2,
            localBooks: 2,
            readableLocalBooks: 0,
            remoteOrSourceBooks: 2,
            toUpload: 0,
            toDownload: 2,
            inBoth: 0,
            missingLocalBooks: 2,
            unavailableOriginals: 0,
            conflictsRequiringDecision: 0,
            staleDeletedBooksSuppressed: 0,
            provenLocalUnpublishedEdits: 0,
          },
        });
      }
      if (cmd === "library_sync_confirm") {
        return {
          runId: "run-copy-1",
          scenario: "legacy_local_copy_back",
          phase: "completed",
          booksCopiedLocally: 2,
          totalLocalBooks: 2,
          awaitingRemoteConfirmation: false,
          hasVerifiedBackup: true,
        };
      }
      if (cmd === "library_sync_rollback_recovery") {
        throw "sync_error:rollback_rejected_stale";
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings onLibraryUpdated={onLibraryUpdated} />);
    });
    await flush();

    // Persistent recovery banner is visible when off with missing books.
    expect(container.querySelector('[data-testid="library-sync-recovery-banner"]')).not.toBeNull();

    const checkBtn = container
      .querySelector('[data-testid="library-sync-recovery-banner"]')!
      .querySelector("button")!;
    await act(async () => {
      checkBtn.click();
    });
    await flush();

    expect(container.querySelector('[data-testid="library-sync-choose-mode"]')).not.toBeNull();
    const previewCopyBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Preview copy…"),
    )!;
    await act(async () => {
      previewCopyBtn.click();
    });
    await flush();

    // NO upload disclosure shown on local copy-back!
    expect(container.querySelector('[data-testid="library-sync-disclosure"]')).toBeNull();
    const copyBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-confirm-btn"]',
    )!;
    expect(copyBtn.disabled).toBe(false);
    expect(copyBtn.textContent).toContain("Copy to this Mac");

    await act(async () => {
      copyBtn.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_confirm", {
      previewHandle: "prev-copy",
      decisions: {},
      acknowledgedDisclosureId: null,
      accountSwitchConfirmed: false,
    });
    expect(onLibraryUpdated).toHaveBeenCalledTimes(1);
    expect(container.querySelector('[data-testid="library-sync-copy-complete"]')).not.toBeNull();

    // Triggering Restore backup when newer local edits exist displays guarded warning.
    const restoreBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Restore backup"),
    )!;
    await act(async () => {
      restoreBtn.click();
    });
    await flush();

    expect(container.querySelector('[data-testid="library-sync-stale-rollback"]')).not.toBeNull();
    expect(container.textContent).toContain("Newer changes are on this Mac");
  });

  it("renders only engine-allowed conflict choices and blocks confirmation until resolved", async () => {
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return baseStatus();
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "preview_ready",
          inspectionHandle: "insp-conflict",
          hasLegacyFiles: true,
          legacyBookCount: 1,
          missingLocalBookCount: 0,
          preview: basePreview({
            previewHandle: "prev-conflict",
            scenario: "legacy_migrate_to_v2",
            counts: {
              ...basePreview().counts,
              conflictsRequiringDecision: 1,
            },
            conflicts: [
              {
                conflictId: "book:dune:reading_state",
                kind: "ambiguous_field_difference",
                domain: "reading_state",
                entityId: "dune",
                bookTitle: "Dune",
                bookAuthor: "Frank Herbert",
                itemLabel: null,
                field: "position",
                localSummary: "reading 65%",
                remoteSummary: "reading 80%",
                localValueKind: "reading_state",
                remoteValueKind: "reading_state",
                localStatus: "reading",
                remoteStatus: "reading",
                localProgress: 65,
                remoteProgress: 80,
                requiresDecision: true,
                allowedChoices: [
                  "keep_remote_or_baseline",
                  "keep_local_as_new_edit",
                  "keep_both_as_conflict",
                ],
              },
            ],
          }),
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_confirm") {
        return {
          runId: "run-mig",
          scenario: "legacy_migrate_to_v2",
          phase: "publishing",
          booksCopiedLocally: 0,
          totalLocalBooks: 1,
          awaitingRemoteConfirmation: true,
          hasVerifiedBackup: true,
        };
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!
        .click();
    });
    await flush();

    const conflictBox = container.querySelector('[data-testid="library-sync-conflicts"]')!;
    expect(conflictBox.textContent).toContain("Dune");
    expect(conflictBox.textContent).toContain("Frank Herbert");
    expect(conflictBox.textContent).toContain("Reading (65%)");
    expect(conflictBox.textContent).toContain("Reading (80%)");
    const radios = Array.from(conflictBox.querySelectorAll<HTMLInputElement>('input[type="radio"]'));
    expect(radios.map((r) => r.value)).toEqual([
      "keep_remote_or_baseline",
      "keep_local_as_new_edit",
      "keep_both_as_conflict",
    ]);

    // Checking disclosure alone is NOT enough while conflict is unresolved!
    await act(async () => {
      container.querySelector<HTMLInputElement>("#library-sync-disclosure-checkbox")!.click();
    });
    const confirmBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-confirm-btn"]',
    )!;
    expect(confirmBtn.disabled).toBe(true);

    // Selecting "Keep both" enables confirmation and submits the validated decision.
    await act(async () => {
      radios[2].click();
    });
    expect(confirmBtn.disabled).toBe(false);

    await act(async () => {
      confirmBtn.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_confirm", {
      previewHandle: "prev-conflict",
      decisions: { "book:dune:reading_state": "keep_both_as_conflict" },
      acknowledgedDisclosureId: PROVIDER_MANAGED_DISCLOSURE_ID,
      accountSwitchConfirmed: false,
    });
  });

  it("renders low-space retry, per-book retry, account switch dialog, disconnect dialog, and zh parity", async () => {
    let currentStatus = baseStatus({
      state: "paused_low_space",
      connectedLibrary: {
        lastVerifiedSyncAt: 1_735_000_000_000,
        pendingUploads: 1,
        pendingDownloads: 2,
        pendingCoverDownloads: 0,
        failedDownloads: [
          {
            bookId: "book-dune",
            title: "Dune",
            errorCode: "low_disk_space",
          },
        ],
        totalBooks: 5,
        availableOfflineBooks: 3,
      },
    });
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return currentStatus;
      if (cmd === "library_sync_retry_book") return currentStatus;
      if (cmd === "library_sync_disconnect") {
        currentStatus = baseStatus({ state: "off", connectedLibrary: null });
        return currentStatus;
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    expect(container.textContent).toContain("Downloads paused");
    expect(container.textContent).toContain("3 of 5 books available offline");
    expect(container.textContent).toContain("Dune");
    expect(container.textContent).toContain("Not enough disk space");

    // Per-book Retry button calls `library_sync_retry_book`.
    const failedSection = container.querySelector('[data-testid="library-sync-failed-books"]')!;
    await act(async () => {
      failedSection.querySelector("button")!.click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_retry_book", {
      bookId: "book-dune",
    });

    // Disconnect dialog warns about pending transfers, supports Escape cancel, then confirms disconnect.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-disconnect-open-btn"]')!
        .click();
    });
    await flush();
    const dialog = document.body.querySelector('[data-testid="library-sync-disconnect-dialog"]')!;
    expect(dialog.textContent).toContain("1 uploads waiting");
    expect(dialog.textContent).toContain("2 books still downloading");

    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    await flush();
    expect(document.body.querySelector('[data-testid="library-sync-disconnect-dialog"]')).toBeNull();

    // Reopen and confirm disconnect -> returns cleanly to Off state.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-disconnect-open-btn"]')!
        .click();
    });
    await flush();
    const confirmDisconnect = Array.from(
      document.body
        .querySelector('[data-testid="library-sync-disconnect-dialog"]')!
        .querySelectorAll("button"),
    ).find((b) => b.textContent === "Disconnect")!;
    await act(async () => {
      confirmDisconnect.click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_disconnect");
    expect(container.querySelector('[data-testid="library-sync-off"]')).not.toBeNull();

    // Chinese translation rendering & 100% EN/ZH key parity check!
    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    await flush();
    expect(container.textContent).toContain("书库同步");
    expect(container.textContent).toContain("检查 iCloud…");

    const enJson = JSON.parse(
      fs.readFileSync(path.resolve(__dirname, "../../i18n/en.json"), "utf8"),
    ) as Record<string, string>;
    const zhJson = JSON.parse(
      fs.readFileSync(path.resolve(__dirname, "../../i18n/zh.json"), "utf8"),
    ) as Record<string, string>;
    expect(Object.keys(zhJson).sort()).toEqual(Object.keys(enJson).sort());
  });

  it("blocks multiple_libraries without picker or codes, preserves accountSwitchApproved on recheck, resets checkbox on confirm error, and transitions on ambiguous_sibling_libraries", async () => {
    let checkCall = 0;
    let confirmCall = 0;
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") {
        return baseStatus({
          state: "paused_account_mismatch",
          pausedAccountInfo: {
            pendingUploadCount: 0,
            hasUnresolvedStage: false,
            reason: "account_changed",
            requiresFreshSetup: false,
          },
        });
      }
      if (cmd === "library_sync_check_icloud") {
        checkCall += 1;
        if (checkCall === 1) {
          return {
            outcome: "multiple_libraries",
            inspectionHandle: "",
            hasLegacyFiles: false,
            legacyBookCount: 0,
            missingLocalBookCount: 0,
            preview: null,
          } satisfies CheckIcloudResult;
        }
        return {
          outcome: "preview_ready",
          inspectionHandle: "insp-switch-resolved",
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: basePreview({
            previewHandle: `prev-switch-${checkCall}`,
            accountSwitchNotice: true,
            canCommit: true,
            hasRetryableEvictedItems: true,
            blockers: [
              {
                code: "evicted_metadata_waiting",
                affectedItems: [],
                candidateIds: [],
                retryable: true,
              },
            ],
          }),
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_confirm") {
        confirmCall += 1;
        if (confirmCall === 1) {
          throw "sync_error:offline";
        }
        throw "sync_error:ambiguous_sibling_libraries";
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    // Open Switch Apple Account dialog -> confirm -> lands on fail-closed multiple_libraries card (NO picker or codes)!
    const switchBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Switch Apple Account…"),
    )!;
    await act(async () => {
      switchBtn.click();
    });
    await flush();

    const confirmSwitchBtn = Array.from(
      document.body
        .querySelector('[data-testid="library-sync-switch-account-dialog"]')!
        .querySelectorAll("button"),
    ).find((b) => b.textContent?.includes("Check current account…"))!;
    await act(async () => {
      confirmSwitchBtn.click();
    });
    await flush();

    const multiCard = container.querySelector('[data-testid="library-sync-multiple-libraries"]')!;
    expect(multiCard).not.toBeNull();
    expect(multiCard.textContent).toContain("More than one library found in iCloud");
    expect(multiCard.textContent).not.toContain("Choose");
    expect(multiCard.textContent).not.toContain("Library ");

    // Clicking "Check again" preserves `mode: "account_switch"` and never sends `targetLibraryId`.
    const recheckBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-multiple-recheck-btn"]',
    )!;
    await act(async () => {
      recheckBtn.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenLastCalledWith("library_sync_check_icloud", {
      mode: "account_switch",
      materializeEvicted: false,
    });

    // Retryable evicted metadata blocker exposes Download & re-check button!
    const checkAgainBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-check-again-btn"]',
    )!;
    expect(checkAgainBtn).not.toBeNull();

    // Non-stale confirm failure (`offline`) MUST STILL reset disclosure checkbox & require refresh!
    const checkbox = container.querySelector<HTMLInputElement>(
      "#library-sync-disclosure-checkbox",
    )!;
    await act(async () => {
      checkbox.click();
    });
    expect(checkbox.checked).toBe(true);
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-btn"]')!
        .click();
    });
    await flush();

    expect(checkbox.checked).toBe(false);
    expect(container.querySelector('[data-testid="library-sync-stale-preview"]')).not.toBeNull();
    expect(container.querySelector('[data-testid="library-sync-error-banner"]')).not.toBeNull();
    expect(
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-btn"]')!
        .disabled,
    ).toBe(true);

    // Refreshing a stale join preview re-runs checkIcloudLibrary with `mode: "account_switch"`.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-refresh-preview-btn"]')!
        .click();
    });
    await flush();

    // If a duplicate appears before confirm (`ambiguous_sibling_libraries`), UI transitions to blocked multiple_libraries stage!
    await act(async () => {
      container.querySelector<HTMLInputElement>("#library-sync-disclosure-checkbox")!.click();
    });
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-btn"]')!
        .click();
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-multiple-libraries"]')).not.toBeNull();
  });

  it("never sends targetLibraryId on legacy migration retry, preserves literal 'None' titles, localizes highlight lifecycle conflicts, and excludes empty-choice anchors from choices", async () => {
    let previewCall = 0;
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return baseStatus();
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "choose_recovery_mode",
          inspectionHandle: "insp-legacy-mig",
          hasLegacyFiles: true,
          legacyBookCount: 2,
          missingLocalBookCount: 1,
          preview: null,
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_preview") {
        previewCall += 1;
        if (previewCall === 1) {
          return basePreview({
            previewHandle: "prev-mig-evicted",
            scenario: "legacy_migrate_to_v2",
            canCommit: false,
            hasRetryableEvictedItems: true,
            missingOriginals: [
              { bookId: "b-evicted", title: "Evicted Classic", author: "Author", status: "waiting" },
            ],
          });
        }
        return basePreview({
          previewHandle: "prev-mig-conflicts",
          scenario: "legacy_migrate_to_v2",
          canCommit: false,
          blockers: [
            {
              code: "anchor_conflicts",
              affectedItems: ["Dune"],
              candidateIds: [],
              retryable: false,
            },
          ],
          conflicts: [
            {
              conflictId: "book:b-lit:title",
              kind: "ambiguous_field_difference",
              domain: "books",
              entityId: "b-lit",
              bookTitle: "None",
              bookAuthor: "Author",
              itemLabel: null,
              field: "title",
              localSummary: "None",
              remoteSummary: "Some Title",
              localValueKind: "literal",
              remoteValueKind: "literal",
              localStatus: null,
              remoteStatus: null,
              localProgress: null,
              remoteProgress: null,
              requiresDecision: true,
              allowedChoices: ["keep_remote_or_baseline", "keep_local_as_new_edit"],
            },
            {
              conflictId: "highlight:hl-1:deleted_vs_local_edit",
              kind: "deleted_in_baseline_with_local_edit",
              domain: "highlights",
              entityId: "hl-1",
              bookTitle: "Dune",
              bookAuthor: "Frank Herbert",
              itemLabel: null,
              field: "lifecycle",
              localSummary: "",
              remoteSummary: "",
              localValueKind: "kept_with_local_edits",
              remoteValueKind: "deleted_in_icloud",
              localStatus: null,
              remoteStatus: null,
              localProgress: null,
              remoteProgress: null,
              requiresDecision: true,
              allowedChoices: ["keep_remote_or_baseline", "keep_local_as_new_edit"],
            },
            {
              conflictId: "highlight:hl-2:anchor",
              kind: "anchor_mismatch",
              domain: "highlights",
              entityId: "hl-2",
              bookTitle: "Dune",
              bookAuthor: "Frank Herbert",
              itemLabel: null,
              field: "anchor",
              localSummary: "",
              remoteSummary: "",
              localValueKind: "anchor_mismatch",
              remoteValueKind: "anchor_mismatch",
              localStatus: null,
              remoteStatus: null,
              localProgress: null,
              remoteProgress: null,
              requiresDecision: true,
              allowedChoices: [],
            },
          ],
        });
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    // Check iCloud -> choose_recovery_mode -> select migrate to v2!
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!
        .click();
    });
    await flush();

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-choose-migrate-btn"]')!
        .click();
    });
    await flush();

    // Retry evicted download -> MUST omit targetLibraryId (`null`) for fresh migration
    // while retaining `inspectionHandle: "insp-legacy-mig"`!
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-download-originals-btn"]')!
        .click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenLastCalledWith("library_sync_preview", {
      scenario: "legacy_migrate_to_v2",
      inspectionHandle: "insp-legacy-mig",
      explicitBaselineId: null,
      accountSwitchApproved: false,
      materializeEvicted: true,
    });

    // Actionable conflicts section shows ONLY the 2 actionable conflicts (NOT the empty-choice anchor!).
    const conflictsSection = container.querySelector('[data-testid="library-sync-conflicts"]')!;
    const fieldsets = conflictsSection.querySelectorAll("fieldset");
    expect(fieldsets.length).toBe(2);
    expect(conflictsSection.textContent).toContain("On this Mac: None");
    expect(conflictsSection.textContent).toContain("In iCloud: Some Title");
    expect(conflictsSection.textContent).toContain("Dune — Library item");
    expect(conflictsSection.textContent).toContain("Kept with local edits");
    expect(conflictsSection.textContent).toContain("Deleted in iCloud");
    expect(conflictsSection.textContent).not.toContain("hl-2");

    // Blocked anchor appears under blockers as localized affected item!
    const blockersSection = container.querySelector('[data-testid="library-sync-blockers"]')!;
    expect(blockersSection.textContent).toContain("Dune");
  });

  it("guides unfinished cancelled setup through confirmed Disconnect -> Check iCloud -> Confirm and refreshes cleared rolling_back on stale resume", async () => {
    let phase: "paused_unfinished" | "off" | "connected" = "paused_unfinished";
    let rollingBackCleared = false;
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") {
        if (phase === "paused_unfinished") {
          return baseStatus({
            state: "paused_account_mismatch",
            connectedLibrary: {
              lastVerifiedSyncAt: null,
              pendingUploads: 0,
              pendingDownloads: 0,
              pendingCoverDownloads: 0,
              failedDownloads: [],
              totalBooks: 2,
              availableOfflineBooks: 2,
            },
            pausedAccountInfo: {
              pendingUploadCount: 0,
              hasUnresolvedStage: false,
              reason: "signed_out",
              requiresFreshSetup: true,
            },
            recovery: {
              needsAttention: !rollingBackCleared,
              missingBookCount: 0,
              invalidBookCount: 0,
              totalLocalBooks: 2,
              readableLocalBooks: 2,
              hasLegacyEvidence: false,
              incompleteRun: rollingBackCleared
                ? null
                : {
                    runId: "rec-00000000-0000-0000-0000-000000000001",
                    scenario: "legacy_migrate_to_v2",
                    phase: "rolling_back",
                    canResume: true,
                    canRollback: true,
                    canCancel: false,
                  },
              lastCompletedRecovery: {
                runId: "rec-00000000-0000-0000-0000-000000000001",
                scenario: "legacy_migrate_to_v2",
                hasVerifiedBackup: true,
              },
            },
          });
        }
        if (phase === "off") {
          return baseStatus({ state: "off", connectedLibrary: null, pausedAccountInfo: null });
        }
        return baseStatus({
          state: "up_to_date",
          connectedLibrary: {
            lastVerifiedSyncAt: 1_735_000_000_000,
            pendingUploads: 0,
            pendingDownloads: 0,
            pendingCoverDownloads: 0,
            failedDownloads: [],
            totalBooks: 2,
            availableOfflineBooks: 2,
          },
          pausedAccountInfo: null,
        });
      }
      if (cmd === "library_sync_resume_recovery") {
        rollingBackCleared = true;
        throw "sync_error:rollback_rejected_stale";
      }
      if (cmd === "library_sync_disconnect") {
        phase = "off";
        return baseStatus({ state: "off", connectedLibrary: null, pausedAccountInfo: null });
      }
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "preview_ready",
          inspectionHandle: "insp-reapproved",
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: basePreview({
            previewHandle: "prev-reapproved",
          }),
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_confirm") {
        phase = "connected";
        return {
          runId: "rec-00000000-0000-0000-0000-000000000002",
          scenario: "empty_destination",
          phase: "publishing",
          booksCopiedLocally: 0,
          totalLocalBooks: 2,
          awaitingRemoteConfirmation: false,
          hasVerifiedBackup: true,
        };
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    // 1. Stale interrupted RollingBack Resume refreshes status (clearing stuck card) & shows warning!
    const incompleteCard = container.querySelector('[data-testid="library-sync-incomplete-recovery"]')!;
    const resumeBtn = Array.from(incompleteCard.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Resume"),
    )!;
    await act(async () => {
      resumeBtn.click();
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-incomplete-recovery"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-stale-rollback"]')).not.toBeNull();

    // 2. Unfinished setup guidance hides Switch Account & offers confirmed Disconnect + Restore backup!
    expect(container.textContent).toContain("stopped before finishing");
    expect(container.textContent).not.toContain("Switch Apple Account");
    expect(
      container.querySelector('[data-testid="library-sync-restore-backup-btn"]'),
    ).not.toBeNull();

    const disconnectHeaderBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-reapproval-disconnect-btn"]',
    )!;
    await act(async () => {
      disconnectHeaderBtn.click();
    });
    await flush();
    const confirmDisconnect = Array.from(
      document.body
        .querySelector('[data-testid="library-sync-disconnect-dialog"]')!
        .querySelectorAll("button"),
    ).find((b) => b.textContent === "Disconnect")!;
    await act(async () => {
      confirmDisconnect.click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_disconnect");
    expect(container.querySelector('[data-testid="library-sync-off"]')).not.toBeNull();

    // 3. Fresh Check iCloud -> Preview -> disclosure -> Confirm succeeds cleanly!
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!
        .click();
    });
    await flush();
    await act(async () => {
      container.querySelector<HTMLInputElement>("#library-sync-disclosure-checkbox")!.click();
    });
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-btn"]')!
        .click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_confirm", {
      previewHandle: "prev-reapproved",
      decisions: {},
      acknowledgedDisclosureId: PROVIDER_MANAGED_DISCLOSURE_ID,
      accountSwitchConfirmed: false,
    });
  });

  it("renders localized cross_destination_history_blocked blocker and restart error in EN and ZH", async () => {
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") {
        return baseStatus({
          state: "error",
          errorCode: "cross_destination_history_blocked",
          connectedLibrary: {
            lastVerifiedSyncAt: null,
            pendingUploads: 0,
            pendingDownloads: 0,
            pendingCoverDownloads: 0,
            failedDownloads: [],
            totalBooks: 1,
            availableOfflineBooks: 1,
          },
        });
      }
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "preview_ready",
          inspectionHandle: "insp-iso",
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: basePreview({
            previewHandle: "prev-iso",
            canCommit: false,
            blockers: [
              {
                code: "cross_destination_history_blocked",
                affectedItems: [],
                candidateIds: [],
                retryable: false,
              },
            ],
          }),
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_disconnect") {
        return baseStatus({ state: "off", connectedLibrary: null });
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    // Restart / status error state displays localized isolation guidance.
    expect(container.textContent).toContain("sync history from another library or Apple Account");

    // Disconnect -> Check iCloud -> blocked preview displays localized blocker card + disabled confirm.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-disconnect-open-btn"]')!
        .click();
    });
    await flush();
    const confirmDisconnect = Array.from(
      document.body
        .querySelector('[data-testid="library-sync-disconnect-dialog"]')!
        .querySelectorAll("button"),
    ).find((b) => b.textContent === "Disconnect")!;
    await act(async () => {
      confirmDisconnect.click();
    });
    await flush();

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!
        .click();
    });
    await flush();

    const blockers = container.querySelector('[data-testid="library-sync-blockers"]')!;
    expect(blockers.textContent).toContain("This Mac still holds sync history from another library");
    expect(blockers.textContent).not.toContain("OLD111");
    expect(
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-btn"]')!
        .disabled,
    ).toBe(true);

    // Chinese localization check!
    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    await flush();
    expect(blockers.textContent).toContain("此 Mac 仍保留另一个书库的同步历史");
    expect(blockers.textContent).toContain("重新登录原 Apple 账户");
  });

  it("shows honest paused_siblings card in EN and ZH without library IDs, codes, or a misleading incomplete recovery loop", async () => {
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") {
        return baseStatus({
          state: "paused_siblings",
          errorCode: "ambiguous_sibling_libraries",
          connectedLibrary: {
            lastVerifiedSyncAt: null,
            pendingUploads: 2,
            pendingDownloads: 0,
            pendingCoverDownloads: 0,
            failedDownloads: [],
            totalBooks: 3,
            availableOfflineBooks: 3,
          },
          recovery: {
            needsAttention: false,
            missingBookCount: 0,
            invalidBookCount: 0,
            totalLocalBooks: 3,
            readableLocalBooks: 3,
            hasLegacyEvidence: false,
            incompleteRun: null,
            lastCompletedRecovery: null,
          },
        });
      }
      return null;
    });

    await act(async () => {
      await i18n.changeLanguage("en");
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    expect(container.querySelector('[data-testid="library-sync-incomplete-recovery"]')).toBeNull();
    const attention = container.querySelector('[data-testid="library-sync-attention"]')!;
    expect(attention).not.toBeNull();
    expect(attention.textContent).toContain("Outbound syncing and cleanup are paused safely");
    expect(attention.textContent).toContain("left both libraries and your local changes untouched");
    expect(attention.textContent).not.toContain("Leave only one library");
    expect(attention.textContent).not.toContain("Keep only one");
    expect(container.textContent).not.toContain("Syncing your library with iCloud Drive");
    expect(container.textContent).not.toMatch(/Library [A-F0-9]{4,}|lib-/i);
    expect(container.textContent).not.toContain("BOUND001");
    expect(container.textContent).not.toContain("OTHER002");

    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-incomplete-recovery"]')).toBeNull();
    expect(attention.textContent).toContain("上传与清理已安全暂停");
    expect(attention.textContent).toContain("保持所有书库与本地修改原样未动");
    expect(attention.textContent).not.toContain("仅保留一个");
    expect(attention.textContent).toContain("重试");
  });

  it("renders Pencil-aligned first-sync, empty-Mac join, populated-Mac join, and remote_library_missing attention copy in EN and ZH without library IDs", async () => {
    let scenarioMode: "first" | "join_empty" | "join_populated" = "first";
    let statusMode: "off" | "missing" = "off";
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") {
        if (statusMode === "missing") {
          return baseStatus({
            state: "paused_verification",
            errorCode: "remote_library_missing",
            connectedLibrary: {
              lastVerifiedSyncAt: 1_735_000_000_000,
              pendingUploads: 1,
              pendingDownloads: 0,
              pendingCoverDownloads: 0,
              failedDownloads: [],
              totalBooks: 2,
              availableOfflineBooks: 2,
            },
          });
        }
        return baseStatus();
      }
      if (cmd === "library_sync_check_icloud") {
        if (scenarioMode === "first") {
          return {
            outcome: "preview_ready",
            inspectionHandle: "insp-first",
            hasLegacyFiles: false,
            legacyBookCount: 0,
            missingLocalBookCount: 0,
            preview: basePreview({
              previewHandle: "prev-first",
              scenario: "empty_destination",
              counts: {
                ...basePreview().counts,
                totalBooksAfter: 3,
                localBooks: 3,
                readableLocalBooks: 3,
                remoteOrSourceBooks: 0,
                toUpload: 3,
                toDownload: 0,
                inBoth: 0,
              },
            }),
          } satisfies CheckIcloudResult;
        }
        if (scenarioMode === "join_empty") {
          return {
            outcome: "preview_ready",
            inspectionHandle: "insp-join-empty",
            hasLegacyFiles: false,
            legacyBookCount: 0,
            missingLocalBookCount: 0,
            preview: basePreview({
              previewHandle: "prev-join-empty",
              scenario: "join_existing_v2",
              counts: {
                ...basePreview().counts,
                totalBooksAfter: 4,
                localBooks: 0,
                readableLocalBooks: 0,
                remoteOrSourceBooks: 4,
                toUpload: 0,
                toDownload: 4,
                inBoth: 0,
              },
            }),
          } satisfies CheckIcloudResult;
        }
        return {
          outcome: "preview_ready",
          inspectionHandle: "insp-join-pop",
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: basePreview({
            previewHandle: "prev-join-pop",
            scenario: "join_existing_v2",
          }),
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_cancel_preview") return null;
      return null;
    });

    await act(async () => {
      await i18n.changeLanguage("en");
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    // 1. First sync (empty iCloud)
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();
    expect(container.textContent).toContain("Sync your books with iCloud");
    expect(container.textContent).toContain("You have no Quill books in iCloud yet");
    expect(container.textContent).toContain("Books to upload");
    expect(container.querySelector('[data-testid="library-sync-confirm-btn"]')!.textContent).toContain(
      "Start syncing",
    );
    expect(container.textContent).not.toMatch(/Library [A-F0-9]{4,}|lib-/i);

    // Cancel and check second Mac with 0 local books
    await act(async () => {
      Array.from(container.querySelectorAll("button"))
        .find((b) => b.textContent?.includes("Cancel"))!
        .click();
    });
    await flush();
    scenarioMode = "join_empty";
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();
    expect(container.textContent).toContain("Sync this Mac with iCloud");
    expect(container.textContent).toContain("Quill found 4 books in iCloud");
    expect(container.textContent).toContain("In iCloud");
    expect(container.textContent).toContain("To download");

    // Cancel and check second Mac with local books & overlap
    await act(async () => {
      Array.from(container.querySelectorAll("button"))
        .find((b) => b.textContent?.includes("Cancel"))!
        .click();
    });
    await flush();
    scenarioMode = "join_populated";
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();
    expect(container.textContent).toContain("2 books on this Mac and 4 in iCloud. Quill found 1 in both places.");
    expect(container.textContent).toContain("Books after sync");
    expect(container.textContent).toContain("In both");

    // Verify remote_library_missing attention message in EN and ZH
    statusMode = "missing";
    await act(async () => {
      Array.from(container.querySelectorAll("button"))
        .find((b) => b.textContent?.includes("Cancel"))!
        .click();
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-attention"]')!.textContent).toContain(
      "previously connected Quill library could not be found",
    );
    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-attention"]')!.textContent).toContain(
      "无法在 iCloud 云盘中找到之前连接的 Quill 书库",
    );
  });

  it("refreshes stale parent-managed paused status on mount, focus, and before opening Disconnect dialog", async () => {
    const makePaused = (pendingUploads: number): LibrarySyncStatusSnapshot =>
      baseStatus({
        state: "paused_account_mismatch",
        errorCode: "account_mismatch",
        connectedLibrary: {
          lastVerifiedSyncAt: Date.now() - 60_000,
          pendingUploads,
          pendingDownloads: 0,
          pendingCoverDownloads: 0,
          failedDownloads: [],
          totalBooks: 2,
          availableOfflineBooks: 2,
        },
        pausedAccountInfo: {
          pendingUploadCount: pendingUploads,
          hasUnresolvedStage: false,
          reason: "account_changed",
          requiresFreshSetup: false,
        },
      });

    let livePending = 1;
    const onStatusChange = vi.fn();
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "library_sync_get_status") {
        return makePaused(livePending);
      }
      if (cmd === "library_sync_disconnect") {
        return baseStatus({ state: "off" });
      }
      return null;
    });

    // Mount with STALE parent-managed initialStatus (pendingUploads: 0) while SQLite already has 1 dirty edit.
    await act(async () => {
      await i18n.changeLanguage("en");
      root.render(
        <LibrarySyncSettings
          initialStatus={makePaused(0)}
          onStatusChange={onStatusChange}
        />,
      );
    });
    await flush();

    // Mount refresh updates Pending transfers and attention banner without needing a backend push event.
    expect(container.textContent).toContain("1 upload waiting");
    expect(onStatusChange).toHaveBeenCalledWith(
      expect.objectContaining({
        connectedLibrary: expect.objectContaining({ pendingUploads: 1 }),
      }),
    );

    // Another edit occurs while Settings remains mounted; window focus refreshes local counts.
    livePending = 2;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await flush();
    expect(container.textContent).toContain("2 uploads waiting");

    // Another edit occurs before clicking Disconnect…; awaiting local refresh before opening dialog shows fresh warning.
    livePending = 3;
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-disconnect-open-btn"]')!
        .click();
    });
    await flush();
    const dialog = document.body.querySelector('[data-testid="library-sync-disconnect-dialog"]')!;
    expect(dialog).not.toBeNull();
    expect(dialog.textContent).toContain("Uploads haven't finished yet (3 waiting)");

    // Close dialog, test the primary `requiresFreshSetup` Disconnect button with fresh pending work
    // and with a rejected local status read (must fail closed to error banner, never open dialog with stale counts).
    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    await flush();
    expect(document.body.querySelector('[data-testid="library-sync-disconnect-dialog"]')).toBeNull();

    const makeReapprovalPaused = (pendingUploads: number): LibrarySyncStatusSnapshot => {
      const base = makePaused(pendingUploads);
      return {
        ...base,
        pausedAccountInfo: {
          ...base.pausedAccountInfo!,
          requiresFreshSetup: true,
        },
      };
    };

    let reapprovalPending = 4;
    let rejectNextStatusRead = false;
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "library_sync_get_status") {
        if (rejectNextStatusRead) {
          throw new Error("sync_error:recovery_failed");
        }
        return makeReapprovalPaused(reapprovalPending);
      }
      return null;
    });

    await act(async () => {
      root.render(
        <LibrarySyncSettings
          initialStatus={makeReapprovalPaused(0)}
          onStatusChange={onStatusChange}
        />,
      );
    });
    await flush();

    // Primary reapproval Disconnect button refreshes before opening and reflects fresh pending work (5 waiting).
    reapprovalPending = 5;
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-reapproval-disconnect-btn"]')!
        .click();
    });
    await flush();
    const reapprovalDialog = document.body.querySelector(
      '[data-testid="library-sync-disconnect-dialog"]',
    )!;
    expect(reapprovalDialog).not.toBeNull();
    expect(reapprovalDialog.textContent).toContain("Uploads haven't finished yet (5 waiting)");

    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    await flush();

    // Rejected local status read must NOT open Disconnect modal with stale counts and must show error banner.
    rejectNextStatusRead = true;
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-reapproval-disconnect-btn"]')!
        .click();
    });
    await flush();
    expect(document.body.querySelector('[data-testid="library-sync-disconnect-dialog"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-error-banner"]')).not.toBeNull();
  });
});
