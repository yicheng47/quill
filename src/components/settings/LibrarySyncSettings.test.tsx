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
    libraryId: "lib-a1b2c3d4",
    libraryDisplayCode: "B2C3D4",
    targetLibraryIsNew: false,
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
    siblingLibraries: [],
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
      targetLibraryId: null,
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
      libraries: [],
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
          libraries: [],
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: basePreview({ previewHandle: `prev-${previewSeq}` }),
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
          libraryId: "lib-a1b2c3d4",
          libraryDisplayCode: "B2C3D4",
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
          libraries: [],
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
          libraryId: null,
          libraryDisplayCode: null,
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
          libraryId: null,
          libraryDisplayCode: null,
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
          libraries: [],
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
          libraryId: "lib-a1b2c3d4",
          libraryDisplayCode: "B2C3D4",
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
        libraryId: "lib-998877",
        displayCode: "998877",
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
        siblingLibraries: [],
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

  it("preserves accountSwitchApproved through choose_library picker, resets checkbox on any confirm error, and exposes Check again for evicted metadata", async () => {
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") {
        return baseStatus({
          state: "paused_account_mismatch",
          pausedAccountInfo: {
            libraryId: "lib-old111",
            displayCode: "OLD111",
            pendingUploadCount: 0,
            hasUnresolvedStage: false,
            reason: "account_changed",
            requiresFreshSetup: false,
          },
        });
      }
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "multiple_libraries",
          inspectionHandle: "insp-switch-multi",
          libraries: [
            { libraryId: "lib-new111", displayCode: "NEW111", isConnected: false, hasPlaceholders: false },
            { libraryId: "lib-new222", displayCode: "NEW222", isConnected: false, hasPlaceholders: false },
          ],
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: null,
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_preview") {
        return basePreview({
          previewHandle: "prev-switch-1",
          libraryId: "lib-new111",
          libraryDisplayCode: "NEW111",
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
        });
      }
      if (cmd === "library_sync_confirm") {
        throw "sync_error:offline";
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    // Open Switch Apple Account dialog -> confirm -> lands on choose_library -> choose first library!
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

    expect(container.querySelector('[data-testid="library-sync-choose-library"]')).not.toBeNull();
    const firstPreviewBtn = container
      .querySelector('[data-testid="library-sync-choose-library"]')!
      .querySelector("button")!;
    await act(async () => {
      firstPreviewBtn.click();
    });
    await flush();

    // `accountSwitchApproved: true` MUST be preserved through the picker!
    expect(mocks.invoke).toHaveBeenCalledWith(
      "library_sync_preview",
      expect.objectContaining({
        scenario: "join_existing_v2",
        inspectionHandle: "insp-switch-multi",
        targetLibraryId: "lib-new111",
        accountSwitchApproved: true,
      }),
    );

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
  });

  it("omits targetLibraryId on fresh legacy migration retry, preserves literal 'None' titles, localizes highlight lifecycle conflicts, and excludes empty-choice anchors from choices", async () => {
    let previewCall = 0;
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return baseStatus();
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "choose_recovery_mode",
          inspectionHandle: "insp-legacy-mig",
          libraries: [],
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
            libraryId: "lib-minted999",
            libraryDisplayCode: "TED999",
            targetLibraryIsNew: true,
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
          libraryId: "lib-minted999",
          libraryDisplayCode: "TED999",
          targetLibraryIsNew: true,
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

    expect(mocks.invoke).toHaveBeenLastCalledWith(
      "library_sync_preview",
      expect.objectContaining({
        scenario: "legacy_migrate_to_v2",
        inspectionHandle: "insp-legacy-mig",
        targetLibraryId: null,
        materializeEvicted: true,
      }),
    );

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
              libraryId: "lib-unfin1",
              displayCode: "UNFIN1",
              lastVerifiedSyncAt: null,
              pendingUploads: 0,
              pendingDownloads: 0,
              pendingCoverDownloads: 0,
              failedDownloads: [],
              totalBooks: 2,
              availableOfflineBooks: 2,
              siblingLibraries: [],
            },
            pausedAccountInfo: {
              libraryId: "lib-unfin1",
              displayCode: "UNFIN1",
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
            libraryId: "lib-fresh1",
            displayCode: "FRESH1",
            lastVerifiedSyncAt: 1_735_000_000_000,
            pendingUploads: 0,
            pendingDownloads: 0,
            pendingCoverDownloads: 0,
            failedDownloads: [],
            totalBooks: 2,
            availableOfflineBooks: 2,
            siblingLibraries: [],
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
          libraries: [],
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: basePreview({
            previewHandle: "prev-reapproved",
            libraryId: "lib-fresh1",
            libraryDisplayCode: "FRESH1",
          }),
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_confirm") {
        phase = "connected";
        return {
          runId: "rec-00000000-0000-0000-0000-000000000002",
          scenario: "empty_destination",
          phase: "publishing",
          libraryId: "lib-fresh1",
          libraryDisplayCode: "FRESH1",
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
            libraryId: "lib-new999",
            displayCode: "NEW999",
            lastVerifiedSyncAt: null,
            pendingUploads: 0,
            pendingDownloads: 0,
            pendingCoverDownloads: 0,
            failedDownloads: [],
            totalBooks: 1,
            availableOfflineBooks: 1,
            siblingLibraries: [],
          },
        });
      }
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "preview_ready",
          inspectionHandle: "insp-iso",
          libraries: [],
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: basePreview({
            previewHandle: "prev-iso",
            canCommit: false,
            blockers: [
              {
                code: "cross_destination_history_blocked",
                affectedItems: ["OLD111"],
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
    expect(blockers.textContent).toContain("OLD111");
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

  it("shows honest paused_siblings card in EN and ZH without a misleading incomplete recovery loop", async () => {
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") {
        return baseStatus({
          state: "paused_siblings",
          errorCode: "ambiguous_sibling_libraries",
          connectedLibrary: {
            libraryId: "lib-bound001",
            displayCode: "BOUND001",
            lastVerifiedSyncAt: null,
            pendingUploads: 2,
            pendingDownloads: 0,
            pendingCoverDownloads: 0,
            failedDownloads: [],
            totalBooks: 3,
            availableOfflineBooks: 3,
            siblingLibraries: [
              {
                libraryId: "lib-bound001",
                displayCode: "BOUND001",
                isConnected: true,
                hasPlaceholders: false,
              },
              {
                libraryId: "lib-other002",
                displayCode: "OTHER002",
                isConnected: false,
                hasPlaceholders: false,
              },
            ],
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
    expect(attention.textContent).toContain("Once iCloud Drive has only your connected library");
    expect(attention.textContent).not.toContain("Leave only one library");
    expect(attention.textContent).toContain("BOUND001");
    expect(attention.textContent).toContain("OTHER002");

    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-incomplete-recovery"]')).toBeNull();
    expect(attention.textContent).toContain("上传与清理已安全暂停");
    expect(attention.textContent).toContain("仅保留当前已连接的书库");
    expect(attention.textContent).toContain("重试");
  });

  it("refreshes stale parent-managed paused status on mount, focus, and before opening Disconnect dialog", async () => {
    const makePaused = (pendingUploads: number): LibrarySyncStatusSnapshot =>
      baseStatus({
        state: "paused_account_mismatch",
        errorCode: "account_mismatch",
        connectedLibrary: {
          libraryId: "lib-a41c451f56ed",
          displayCode: "1F56ED",
          lastVerifiedSyncAt: Date.now() - 60_000,
          pendingUploads,
          pendingDownloads: 0,
          pendingCoverDownloads: 0,
          failedDownloads: [],
          totalBooks: 2,
          availableOfflineBooks: 2,
          siblingLibraries: [],
        },
        pausedAccountInfo: {
          libraryId: "lib-a41c451f56ed",
          displayCode: "1F56ED",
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
