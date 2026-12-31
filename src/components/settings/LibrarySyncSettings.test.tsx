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
    expect(container.textContent).toContain("Off · 2 books on this Mac");
    expect(container.textContent).toContain("Check iCloud…");
    const howItWorks = container.querySelector('[data-testid="library-sync-how-it-works"]')!;
    expect(howItWorks).not.toBeNull();
    expect(howItWorks.textContent).toContain("One library across your devices");
    expect(howItWorks.textContent).toContain("Always readable offline");
    expect(howItWorks.textContent).toContain("Review before anything uploads");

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

    expect(mocks.invoke).not.toHaveBeenCalledWith("library_sync_preview", expect.anything());
    expect(container.querySelector('[data-testid="library-sync-choose-mode"]')).not.toBeNull();
    const copyRadio = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-choose-copy-btn"]',
    )!;
    await act(async () => {
      copyRadio.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_preview", {
      scenario: "legacy_local_copy_back",
      inspectionHandle: "insp-legacy",
      explicitBaselineId: null,
      accountSwitchApproved: false,
      materializeEvicted: false,
    });

    // NO upload disclosure shown on local copy-back!
    expect(container.querySelector('[data-testid="library-sync-disclosure"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-auto-keep-both-note"]')).toBeNull();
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

  it("auto-keeps reading-position and highlight-note conflicts on v2 sync while requiring explicit choices for metadata, color, and deleted-vs-edited exceptions", async () => {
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
              conflictsRequiringDecision: 4,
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
              {
                conflictId: "highlight:hl-note:note",
                kind: "concurrent_local_and_remote_edit",
                domain: "highlights",
                entityId: "hl-note",
                bookTitle: "Dune",
                bookAuthor: "Frank Herbert",
                itemLabel: "Fear is the mind-killer",
                field: "note",
                localSummary: "Local note",
                remoteSummary: "Remote note",
                localValueKind: "literal",
                remoteValueKind: "literal",
                localStatus: null,
                remoteStatus: null,
                localProgress: null,
                remoteProgress: null,
                requiresDecision: true,
                allowedChoices: [
                  "keep_remote_or_baseline",
                  "keep_local_as_new_edit",
                  "keep_both_as_conflict",
                ],
              },
              {
                conflictId: "highlight:hl-color:color",
                kind: "ambiguous_field_difference",
                domain: "highlights",
                entityId: "hl-color",
                bookTitle: "Dune",
                bookAuthor: "Frank Herbert",
                itemLabel: "Fear is the mind-killer",
                field: "color",
                localSummary: "yellow",
                remoteSummary: "blue",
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
                conflictId: "book:dune:title",
                kind: "ambiguous_field_difference",
                domain: "books",
                entityId: "dune",
                bookTitle: "Dune",
                bookAuthor: "Frank Herbert",
                itemLabel: null,
                field: "title",
                localSummary: "Dune (Local)",
                remoteSummary: "Dune (iCloud)",
                localValueKind: "literal",
                remoteValueKind: "literal",
                localStatus: null,
                remoteStatus: null,
                localProgress: null,
                remoteProgress: null,
                requiresDecision: true,
                allowedChoices: ["keep_remote_or_baseline", "keep_local_as_new_edit"],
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

    // Calm auto keep-both reassurance card is shown without claiming "nothing will be overwritten".
    const autoNote = container.querySelector('[data-testid="library-sync-auto-keep-both-note"]')!;
    expect(autoNote).not.toBeNull();
    expect(autoNote.textContent).toContain("Reading positions and notes keep both versions");
    expect(autoNote.textContent).not.toContain("nothing will be overwritten");

    // Inline conflict section renders ONLY the 2 exceptional conflicts (color + title), NOT reading position or note!
    const conflictBox = container.querySelector('[data-testid="library-sync-conflicts"]')!;
    const fieldsets = Array.from(conflictBox.querySelectorAll("fieldset"));
    expect(fieldsets.map((f) => f.getAttribute("data-conflict-id"))).toEqual([
      "highlight:hl-color:color",
      "book:dune:title",
    ]);

    // Checking disclosure alone is NOT enough while exceptional conflicts are unresolved!
    await act(async () => {
      container.querySelector<HTMLInputElement>("#library-sync-disclosure-checkbox")!.click();
    });
    const confirmBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-confirm-btn"]',
    )!;
    expect(confirmBtn.disabled).toBe(true);

    // Resolving both explicit conflicts enables confirmation and submits BOTH auto keep-both + explicit decisions!
    const colorRadios = fieldsets[0].querySelectorAll<HTMLInputElement>('input[type="radio"]');
    const titleRadios = fieldsets[1].querySelectorAll<HTMLInputElement>('input[type="radio"]');
    await act(async () => {
      colorRadios[1].click();
      titleRadios[0].click();
    });
    expect(confirmBtn.disabled).toBe(false);

    await act(async () => {
      confirmBtn.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_confirm", {
      previewHandle: "prev-conflict",
      decisions: {
        "book:dune:reading_state": "keep_both_as_conflict",
        "highlight:hl-note:note": "keep_both_as_conflict",
        "highlight:hl-color:color": "keep_local_as_new_edit",
        "book:dune:title": "keep_remote_or_baseline",
      },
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
    expect(dialog.textContent).toContain("3 downloaded books");
    expect(dialog.textContent).toContain("1 pending upload item");
    expect(dialog.textContent).toContain("remaining 2 books won't download");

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
    ).find((b) => b.textContent?.includes("Check current account"))!;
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
          legacyReset: {
            status: "verifying_upload",
            uploadedBooks: 3,
            totalBooks: 3,
            totalFiles: 7,
            bookFiles: 2,
            coverFiles: 1,
            recordFiles: 4,
            unreadableFiles: 6,
            deletedFiles: 0,
            remainingFiles: 7,
            remainingDirectories: 4,
            errorCode: "ambiguous_sibling_libraries",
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
    expect(container.querySelector('[data-testid="library-sync-fresh-verifying-card"]')).toBeNull();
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
    expect(attention.textContent).toContain("再次检查");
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
    expect(container.textContent).toContain("1 pending upload item");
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
    expect(container.textContent).toContain("2 pending upload items");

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
    expect(dialog.textContent).toContain("3 pending upload items will stay on this Mac");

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
    expect(reapprovalDialog.textContent).toContain("5 pending upload items will stay on this Mac");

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

  it("auto-submits keep_both_as_conflict on join_existing_v2 with zero manual conflict wizard when only reading-position and note diffs exist", async () => {
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return baseStatus();
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "preview_ready",
          inspectionHandle: "insp-join-auto",
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: basePreview({
            previewHandle: "prev-join-auto",
            scenario: "join_existing_v2",
            counts: {
              ...basePreview().counts,
              conflictsRequiringDecision: 2,
            },
            conflicts: [
              {
                conflictId: "book:b1:reading_state",
                kind: "ambiguous_field_difference",
                domain: "reading_state",
                entityId: "b1",
                bookTitle: "Dune",
                bookAuthor: "Frank Herbert",
                itemLabel: null,
                field: "position",
                localSummary: "reading 25%",
                remoteSummary: "reading 70%",
                localValueKind: "reading_state",
                remoteValueKind: "reading_state",
                localStatus: "reading",
                remoteStatus: "reading",
                localProgress: 25,
                remoteProgress: 70,
                requiresDecision: true,
                allowedChoices: [
                  "keep_remote_or_baseline",
                  "keep_local_as_new_edit",
                  "keep_both_as_conflict",
                ],
              },
              {
                conflictId: "highlight:h1:note",
                kind: "ambiguous_field_difference",
                domain: "highlights",
                entityId: "h1",
                bookTitle: "Dune",
                bookAuthor: "Frank Herbert",
                itemLabel: "Passage",
                field: "note",
                localSummary: "Note A",
                remoteSummary: "Note B",
                localValueKind: "literal",
                remoteValueKind: "literal",
                localStatus: null,
                remoteStatus: null,
                localProgress: null,
                remoteProgress: null,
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
          runId: "run-join-auto",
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
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();

    // No manual conflict wizard shown; calm reassurance card is visible.
    expect(container.querySelector('[data-testid="library-sync-conflicts"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-auto-keep-both-note"]')).not.toBeNull();

    // Disclosure checkbox alone enables confirm and submits auto keep_both_as_conflict decisions.
    const confirmBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-confirm-btn"]',
    )!;
    expect(confirmBtn.disabled).toBe(true);
    await act(async () => {
      container.querySelector<HTMLInputElement>("#library-sync-disclosure-checkbox")!.click();
    });
    expect(confirmBtn.disabled).toBe(false);
    await act(async () => {
      confirmBtn.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_confirm", {
      previewHandle: "prev-join-auto",
      decisions: {
        "book:b1:reading_state": "keep_both_as_conflict",
        "highlight:h1:note": "keep_both_as_conflict",
      },
      acknowledgedDisclosureId: PROVIDER_MANAGED_DISCLOSURE_ID,
      accountSwitchConfirmed: false,
    });
  });

  it("requires explicit choices for ALL conflicts on legacy_local_copy_back with zero upload disclosure, resets state on mode switch, and recovers from stale inspectionHandle", async () => {
    let checkSeq = 0;
    let expireNextSwitchPreview = true;
    const positionConflict = {
      conflictId: "book:b1:reading_state",
      kind: "ambiguous_field_difference",
      domain: "reading_state",
      entityId: "b1",
      bookTitle: "Dune",
      bookAuthor: "Frank Herbert",
      itemLabel: null,
      field: "position",
      localSummary: "reading 30%",
      remoteSummary: "reading 60%",
      localValueKind: "reading_state",
      remoteValueKind: "reading_state",
      localStatus: "reading",
      remoteStatus: "reading",
      localProgress: 30,
      remoteProgress: 60,
      requiresDecision: true,
      allowedChoices: [
        "keep_remote_or_baseline" as const,
        "keep_local_as_new_edit" as const,
        "keep_both_as_conflict" as const,
      ],
    };

    mocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "library_sync_get_status") return baseStatus();
      if (cmd === "library_sync_check_icloud") {
        checkSeq += 1;
        return {
          outcome: "choose_recovery_mode",
          inspectionHandle: `insp-leg-${checkSeq}`,
          hasLegacyFiles: true,
          legacyBookCount: 3,
          missingLocalBookCount: 1,
          preview: null,
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_preview") {
        const scenario = String(args?.scenario ?? "");
        const handle = String(args?.inspectionHandle ?? "");
        if (scenario === "legacy_local_copy_back" && handle === "insp-leg-1" && expireNextSwitchPreview) {
          expireNextSwitchPreview = false;
          throw "sync_error:stale_preview";
        }
        if (scenario === "legacy_local_copy_back") {
          return basePreview({
            previewHandle: `prev-copy-${checkSeq}`,
            scenario: "legacy_local_copy_back",
            requiresUploadConsent: false,
            disclosureId: null,
            counts: {
              ...basePreview().counts,
              toUpload: 0,
              conflictsRequiringDecision: 1,
            },
            conflicts: [
              {
                ...positionConflict,
                // Even if keep_both_as_conflict were present, local copy-back MUST require explicit choice!
                allowedChoices: ["keep_remote_or_baseline", "keep_local_as_new_edit"],
              },
            ],
          });
        }
        return basePreview({
          previewHandle: `prev-mig-${checkSeq}`,
          scenario: "legacy_migrate_to_v2",
          requiresUploadConsent: true,
          disclosureId: PROVIDER_MANAGED_DISCLOSURE_ID,
          counts: {
            ...basePreview().counts,
            conflictsRequiringDecision: 1,
          },
          conflicts: [positionConflict],
        });
      }
      if (cmd === "library_sync_confirm") {
        return {
          runId: "run-copy-explicit",
          scenario: "legacy_local_copy_back",
          phase: "completed",
          booksCopiedLocally: 3,
          totalLocalBooks: 3,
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

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();

    const migrateRadio = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-choose-migrate-btn"]',
    )!;
    const copyRadio = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-choose-copy-btn"]',
    )!;
    await act(async () => {
      migrateRadio.click();
    });
    await flush();
    expect(migrateRadio.getAttribute("aria-checked")).toBe("true");
    expect(copyRadio.getAttribute("aria-checked")).toBe("false");

    // In Merge mode: position diff is auto-kept and disclosure is shown unchecked.
    expect(container.querySelector('[data-testid="library-sync-conflicts"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-auto-keep-both-note"]')).not.toBeNull();
    const disclosureCheckbox = container.querySelector<HTMLInputElement>(
      "#library-sync-disclosure-checkbox",
    )!;
    await act(async () => {
      disclosureCheckbox.click();
    });
    expect(disclosureCheckbox.checked).toBe(true);

    // 2. Switch to Copy to this Mac only -> stale handle triggers fresh check fallback -> disclosure hidden + explicit choice required!
    await act(async () => {
      copyRadio.click();
    });
    await flush();

    expect(checkSeq).toBe(2);
    expect(copyRadio.getAttribute("aria-checked")).toBe("true");
    expect(container.querySelector('[data-testid="library-sync-disclosure"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-auto-keep-both-note"]')).toBeNull();

    const conflictBox = container.querySelector('[data-testid="library-sync-conflicts"]')!;
    expect(conflictBox).not.toBeNull();
    expect(conflictBox.textContent).toContain("Dune");

    const confirmBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-confirm-btn"]',
    )!;
    expect(confirmBtn.disabled).toBe(true);

    // Switch back to Merge -> disclosure MUST start unchecked again (prior consent cleared on switch)!
    await act(async () => {
      migrateRadio.click();
    });
    await flush();
    expect(
      container.querySelector<HTMLInputElement>("#library-sync-disclosure-checkbox")!.checked,
    ).toBe(false);

    // Switch back to Copy, choose local position, and confirm -> sends explicit decision + null disclosure!
    await act(async () => {
      copyRadio.click();
    });
    await flush();
    const copyRadios = container
      .querySelector('[data-testid="library-sync-conflicts"]')!
      .querySelectorAll<HTMLInputElement>('input[type="radio"]');
    await act(async () => {
      copyRadios[1].click();
    });
    const confirmCopyBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-confirm-btn"]',
    )!;
    expect(confirmCopyBtn.disabled).toBe(false);
    await act(async () => {
      confirmCopyBtn.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_confirm", {
      previewHandle: "prev-copy-2",
      decisions: { "book:b1:reading_state": "keep_local_as_new_edit" },
      acknowledgedDisclosureId: null,
      accountSwitchConfirmed: false,
    });
  });

  it("refreshes local status on any failed confirm and exits preview when a local incomplete recovery run was created", async () => {
    let confirmFailedWithLocalRun = false;
    let statusCalls = 0;
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") {
        statusCalls += 1;
        return baseStatus({
          recovery: {
            ...baseStatus().recovery,
            needsAttention: confirmFailedWithLocalRun,
            incompleteRun: confirmFailedWithLocalRun
              ? {
                  runId: "rec-interrupted-1",
                  scenario: "join_existing_v2",
                  phase: "publishing",
                  canResume: true,
                  canRollback: true,
                  canCancel: false,
                }
              : null,
          },
        });
      }
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "preview_ready",
          inspectionHandle: "insp-fail-refresh",
          hasLegacyFiles: false,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          preview: basePreview({ previewHandle: "prev-fail-refresh" }),
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_confirm") {
        confirmFailedWithLocalRun = true;
        throw "sync_error:offline";
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();
    await act(async () => {
      container.querySelector<HTMLInputElement>("#library-sync-disclosure-checkbox")!.click();
    });

    const callsBeforeConfirm = statusCalls;
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-btn"]')!
        .click();
    });
    await flush();

    // Failed confirm refreshed status and surfaced the newly created interrupted recovery card with gated buttons.
    expect(statusCalls).toBeGreaterThan(callsBeforeConfirm);
    const incompleteCard = container.querySelector('[data-testid="library-sync-incomplete-recovery"]')!;
    expect(incompleteCard).not.toBeNull();
    const btns = Array.from(incompleteCard.querySelectorAll("button")).map((b) => b.textContent);
    expect(btns).toContain("Resume");
    expect(btns).toContain("Restore");
    expect(btns).not.toContain("Cancel");
  });

  it("keeps healthy Up to date separate from failed downloads, distinguishes pending_confirmation Retry from Sync now, renders paused_unsupported, and disables Switch Account on unresolved staging", async () => {
    let current = baseStatus({
      state: "up_to_date",
      connectedLibrary: {
        lastVerifiedSyncAt: 1_735_000_000_000,
        pendingUploads: 0,
        pendingDownloads: 0,
        pendingCoverDownloads: 0,
        failedDownloads: [],
        totalBooks: 5,
        availableOfflineBooks: 5,
      },
    });
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return current;
      if (cmd === "library_sync_retry") return current;
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    // 1. Healthy Up to date card
    expect(container.querySelector('[data-testid="library-sync-up-to-date-card"]')).not.toBeNull();
    expect(container.textContent).toContain("Up to date");
    expect(container.textContent).toContain("5 of 5 books available offline");
    expect(container.textContent).toContain("No pending uploads");

    // 2. Up to date with failed book download must NOT show the green Up to date card
    current = baseStatus({
      state: "up_to_date",
      connectedLibrary: {
        lastVerifiedSyncAt: 1_735_000_000_000,
        pendingUploads: 0,
        pendingDownloads: 0,
        pendingCoverDownloads: 0,
        failedDownloads: [
          { bookId: "b-fail", title: "Far from the Madding Crowd", errorCode: "verification_failed" },
        ],
        totalBooks: 5,
        availableOfflineBooks: 4,
      },
    });
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-up-to-date-card"]')).toBeNull();
    expect(container.textContent).toContain("Some downloads need attention");
    expect(container.querySelector('[data-testid="library-sync-failed-books"]')!.textContent).toContain(
      "Far from the Madding Crowd",
    );

    // 3. pending_confirmation shows neutral waiting copy + Retry (distinct from Sync now),
    // including when download-only (zero pending uploads).
    current = baseStatus({
      state: "pending_confirmation",
      connectedLibrary: {
        lastVerifiedSyncAt: null,
        pendingUploads: 0,
        pendingDownloads: 2,
        pendingCoverDownloads: 0,
        failedDownloads: [],
        totalBooks: 5,
        availableOfflineBooks: 3,
      },
    });
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await flush();
    const pendingCard = container.querySelector('[data-testid="library-sync-pending-confirmation-card"]')!;
    expect(pendingCard).not.toBeNull();
    expect(pendingCard.textContent).toContain("Waiting for iCloud confirmation");
    expect(pendingCard.textContent).not.toContain("confirm the upload");
    expect(pendingCard.textContent).not.toContain("Sync now");
    expect(container.querySelector('[data-testid="library-sync-last-verified"]')!.textContent).toBe(
      "Not yet verified",
    );
    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    await flush();
    expect(pendingCard.textContent).toContain("等待 iCloud 确认同步");
    expect(pendingCard.textContent).not.toContain("确认上传");
    await act(async () => {
      await i18n.changeLanguage("en");
    });
    await flush();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-retry-btn"]')!.click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_retry");

    // 4. paused_unsupported renders separate Update required card
    current = baseStatus({
      state: "paused_unsupported",
      connectedLibrary: {
        lastVerifiedSyncAt: 1_735_000_000_000,
        pendingUploads: 0,
        pendingDownloads: 0,
        pendingCoverDownloads: 0,
        failedDownloads: [],
        totalBooks: 5,
        availableOfflineBooks: 5,
      },
    });
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-attention"]')!.textContent).toContain(
      "Update Quill to continue syncing",
    );

    // 5. Switch Apple Account disables confirmation when hasUnresolvedStage is true
    current = baseStatus({
      state: "paused_account_mismatch",
      pausedAccountInfo: {
        pendingUploadCount: 2,
        hasUnresolvedStage: true,
        reason: "signed_out",
        requiresFreshSetup: false,
      },
      connectedLibrary: {
        lastVerifiedSyncAt: 1_735_000_000_000,
        pendingUploads: 2,
        pendingDownloads: 0,
        pendingCoverDownloads: 0,
        failedDownloads: [],
        totalBooks: 5,
        availableOfflineBooks: 5,
      },
    });
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await flush();
    expect(container.textContent).toContain("Sync paused — signed out of iCloud");
    const switchBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Switch Apple Account…"),
    )!;
    await act(async () => {
      switchBtn.click();
    });
    await flush();
    const switchDialog = document.body.querySelector(
      '[data-testid="library-sync-switch-account-dialog"]',
    )!;
    expect(switchDialog.textContent).toContain("Check the current account to preview its library");
    expect(switchDialog.textContent).toContain("Unresolved staged work blocks switching");
    const confirmSwitch = Array.from(switchDialog.querySelectorAll<HTMLButtonElement>("button")).find(
      (b) => b.textContent?.includes("Check current account"),
    )!;
    expect(confirmSwitch.disabled).toBe(true);
  });

  it("keeps legacy mode selector usable when the Merge preview fails with remote_library_missing, supports Retry and Copy with null disclosure, and enforces account/cancel guards", async () => {
    let migrateAttempts = 0;
    let failCopyWithAccountMismatch = false;
    mocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "library_sync_get_status") return baseStatus();
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "choose_recovery_mode",
          inspectionHandle: "insp-missing-v2",
          hasLegacyFiles: true,
          legacyBookCount: 2,
          missingLocalBookCount: 1,
          preview: null,
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_preview") {
        if (args?.scenario === "legacy_migrate_to_v2") {
          migrateAttempts += 1;
          throw "sync_error:remote_library_missing";
        }
        if (args?.scenario === "legacy_local_copy_back") {
          if (failCopyWithAccountMismatch) {
            throw "sync_error:account_mismatch";
          }
          return basePreview({
            previewHandle: "prev-copy-fallback",
            scenario: "legacy_local_copy_back",
            requiresUploadConsent: false,
            disclosureId: null,
            counts: {
              ...basePreview().counts,
              toUpload: 0,
              toDownload: 2,
            },
          });
        }
      }
      if (cmd === "library_sync_confirm") {
        return {
          runId: "run-copy-after-missing-v2",
          scenario: "legacy_local_copy_back",
          phase: "completed",
          booksCopiedLocally: 2,
          totalLocalBooks: 2,
          awaitingRemoteConfirmation: false,
          hasVerifiedBackup: true,
        };
      }
      if (cmd === "library_sync_cancel_preview") return null;
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();

    expect(migrateAttempts).toBe(0);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-choose-migrate-btn"]')!.click();
    });
    await flush();
    expect(migrateAttempts).toBe(1);
    expect(container.querySelector('[data-testid="library-sync-choose-mode"]')).not.toBeNull();
    const previewErr = container.querySelector('[data-testid="library-sync-legacy-preview-error"]')!;
    expect(previewErr).not.toBeNull();
    expect(previewErr.textContent).toContain("previously connected Quill library could not be found");
    expect(container.querySelector('[data-testid="library-sync-disclosure"]')).toBeNull();
    expect(
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-btn"]')!
        .disabled,
    ).toBe(true);

    // 2. Retry re-runs Merge using the active inspectionHandle.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-legacy-preview-retry-btn"]')!
        .click();
    });
    await flush();
    expect(migrateAttempts).toBe(2);
    expect(container.querySelector('[data-testid="library-sync-choose-mode"]')).not.toBeNull();

    // 3. Selecting Copy succeeds with zero upload disclosure and confirms with null disclosure.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-choose-copy-btn"]')!
        .click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_preview", {
      scenario: "legacy_local_copy_back",
      inspectionHandle: "insp-missing-v2",
      explicitBaselineId: null,
      accountSwitchApproved: false,
      materializeEvicted: false,
    });
    expect(container.querySelector('[data-testid="library-sync-legacy-preview-error"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-disclosure"]')).toBeNull();
    const confirmBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-confirm-btn"]',
    )!;
    expect(confirmBtn.disabled).toBe(false);

    await act(async () => {
      confirmBtn.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_confirm", {
      previewHandle: "prev-copy-fallback",
      decisions: {},
      acknowledgedDisclosureId: null,
      accountSwitchConfirmed: false,
    });
    expect(container.querySelector('[data-testid="library-sync-copy-complete"]')).not.toBeNull();

    // 4. Account guard: account_mismatch during mode switch drops the legacy selector back to idle.
    failCopyWithAccountMismatch = true;
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-choose-mode"]')).not.toBeNull();

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-choose-copy-btn"]')!
        .click();
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-choose-mode"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-error-banner"]')!.textContent).toContain(
      "Apple Account changed",
    );

    // Cancel before selecting a mode.
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-choose-mode"]')).not.toBeNull();
    const cancelBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Cancel",
    )!;
    await act(async () => {
      cancelBtn.click();
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-choose-mode"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-off"]')).not.toBeNull();
    expect(migrateAttempts).toBe(2);
  });

  it("keeps keyboard focus on the newly checked legacy mode radio across deferred previews and guards repeated requests in both arrow directions", async () => {
    const pendingPreviews: Array<{
      scenario: string;
      resolve: (preview: SyncPreviewView) => void;
    }> = [];

    mocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "library_sync_get_status") return baseStatus();
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "choose_recovery_mode",
          inspectionHandle: "insp-kbd-legacy",
          hasLegacyFiles: true,
          legacyBookCount: 2,
          missingLocalBookCount: 0,
          preview: null,
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_preview") {
        const scenario = String(args?.scenario ?? "");
        return new Promise<SyncPreviewView>((resolve) => {
          pendingPreviews.push({ scenario, resolve });
        });
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();
    const migrateRadio = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-choose-migrate-btn"]',
    )!;
    const copyRadio = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-choose-copy-btn"]',
    )!;
    expect(migrateRadio.tabIndex).toBe(0);
    expect(copyRadio.tabIndex).toBe(-1);
    expect(migrateRadio.getAttribute("aria-checked")).toBe("false");
    expect(copyRadio.getAttribute("aria-checked")).toBe("false");
    migrateRadio.focus();
    expect(pendingPreviews).toHaveLength(0);
    expect(container.querySelector('[data-testid="library-sync-legacy-preview-loading"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-confirm-btn"]')).toBeNull();

    await act(async () => {
      migrateRadio.click();
    });
    expect(pendingPreviews).toHaveLength(1);
    expect(pendingPreviews[0].scenario).toBe("legacy_migrate_to_v2");
    expect(container.querySelector('[data-testid="library-sync-legacy-preview-loading"]')).not.toBeNull();

    await act(async () => {
      pendingPreviews[0].resolve(
        basePreview({
          previewHandle: "prev-kbd-mig-1",
          scenario: "legacy_migrate_to_v2",
        }),
      );
    });
    await flush();

    expect(document.activeElement).toBe(migrateRadio);

    await act(async () => {
      migrateRadio.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
    });
    await flush();

    expect(pendingPreviews).toHaveLength(2);
    expect(pendingPreviews[1].scenario).toBe("legacy_local_copy_back");
    expect(copyRadio.getAttribute("aria-checked")).toBe("true");
    expect(copyRadio.getAttribute("aria-disabled")).toBe("true");
    expect(copyRadio.disabled).toBe(false);
    expect(document.activeElement).toBe(copyRadio);

    // Pressing ArrowUp or clicking while Copy preview is still pending MUST NOT fire a repeated request or drop focus.
    await act(async () => {
      copyRadio.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true }));
      migrateRadio.click();
    });
    await flush();
    expect(pendingPreviews).toHaveLength(2);
    expect(document.activeElement).toBe(copyRadio);

    // Resolve deferred Copy preview -> Copy radio remains focused.
    await act(async () => {
      pendingPreviews[1].resolve(
        basePreview({
          previewHandle: "prev-kbd-copy-1",
          scenario: "legacy_local_copy_back",
          requiresUploadConsent: false,
          disclosureId: null,
        }),
      );
    });
    await flush();
    expect(document.activeElement).toBe(copyRadio);
    expect(copyRadio.getAttribute("aria-checked")).toBe("true");

    // Press ArrowUp on focused Copy radio -> moves focus back to Merge and starts deferred Merge preview.
    await act(async () => {
      copyRadio.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true }));
    });
    await flush();

    expect(pendingPreviews).toHaveLength(3);
    expect(pendingPreviews[2].scenario).toBe("legacy_migrate_to_v2");
    expect(migrateRadio.getAttribute("aria-checked")).toBe("true");
    expect(migrateRadio.disabled).toBe(false);
    expect(document.activeElement).toBe(migrateRadio);

    // Repeated ArrowDown during pending Merge preview is guarded and keeps focus on Merge.
    await act(async () => {
      migrateRadio.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
    });
    await flush();
    expect(pendingPreviews).toHaveLength(3);
    expect(document.activeElement).toBe(migrateRadio);

    // Resolve deferred Merge preview -> focus stays on Merge radio.
    await act(async () => {
      pendingPreviews[2].resolve(
        basePreview({
          previewHandle: "prev-kbd-mig-2",
          scenario: "legacy_migrate_to_v2",
        }),
      );
    });
    await flush();
    expect(document.activeElement).toBe(migrateRadio);
    expect(migrateRadio.getAttribute("aria-checked")).toBe("true");
  });

  it("uses neutral interrupted recovery copy and hides Restore when canRollback is false", async () => {
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") {
        return baseStatus({
          recovery: {
            needsAttention: true,
            missingBookCount: 0,
            invalidBookCount: 0,
            totalLocalBooks: 2,
            readableLocalBooks: 2,
            hasLegacyEvidence: true,
            incompleteRun: {
              runId: "rec-staging-1",
              scenario: "legacy_local_copy_back",
              phase: "staging",
              canResume: true,
              canRollback: false,
              canCancel: true,
            },
            lastCompletedRecovery: null,
          },
        });
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    const card = container.querySelector('[data-testid="library-sync-incomplete-recovery"]')!;
    expect(card).not.toBeNull();
    expect(card.textContent).not.toContain("Backup verified");
    expect(card.textContent).not.toContain("restore, or cancel");
    const btns = Array.from(card.querySelectorAll("button")).map((b) => b.textContent);
    expect(btns).toContain("Resume");
    expect(btns).toContain("Cancel");
    expect(btns).not.toContain("Restore");

    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    await flush();
    expect(card.textContent).not.toContain("备份已校验");
    expect(card.textContent).not.toContain("继续、还原或取消");
  });

  it("#395: offers Start fresh as a 3rd radio alongside blocked Merge, validates disclosure, and opens Cancel-focused upload confirmation modal", async () => {
    const onInnerDialogChange = vi.fn();
    const confirmPayloads: Array<Record<string, unknown>> = [];

    mocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "library_sync_get_status") {
        return baseStatus({
          recovery: {
            needsAttention: false,
            missingBookCount: 0,
            invalidBookCount: 0,
            totalLocalBooks: 4,
            readableLocalBooks: 4,
            hasLegacyEvidence: false,
            incompleteRun: null,
            lastCompletedRecovery: null,
          },
        });
      }
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "choose_recovery_mode",
          inspectionHandle: "insp-395-1",
          hasLegacyFiles: true,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          canStartFresh: true,
          preview: null,
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_preview") {
        const scenario = String(args?.scenario ?? "");
        if (scenario === "legacy_migrate_to_v2") {
          return basePreview({
            previewHandle: "prev-merge-blocked",
            scenario: "legacy_migrate_to_v2",
            canCommit: false,
            blockers: [
              {
                code: "unresolved_legacy_metadata",
                affectedItems: [],
                candidateIds: [],
                retryable: true,
              },
            ],
          });
        }
        if (scenario === "legacy_local_copy_back") {
          return basePreview({
            previewHandle: "prev-copy-1",
            scenario: "legacy_local_copy_back",
            requiresUploadConsent: false,
            disclosureId: null,
            canCommit: false,
            blockers: [
              {
                code: "unresolved_legacy_metadata",
                affectedItems: [],
                candidateIds: [],
                retryable: true,
              },
            ],
          });
        }
        return basePreview({
          previewHandle: "prev-fresh-1",
          scenario: "fresh_start_from_mac",
          requiresUploadConsent: true,
          disclosureId: PROVIDER_MANAGED_DISCLOSURE_ID,
          canCommit: true,
          counts: {
            totalBooksAfter: 4,
            localBooks: 4,
            readableLocalBooks: 4,
            remoteOrSourceBooks: 0,
            toUpload: 4,
            toDownload: 0,
            inBoth: 0,
            missingLocalBooks: 0,
            unavailableOriginals: 0,
            conflictsRequiringDecision: 0,
            staleDeletedBooksSuppressed: 0,
            provenLocalUnpublishedEdits: 4,
            localHighlights: 12,
            localNotes: 3,
          },
        });
      }
      if (cmd === "library_sync_confirm") {
        confirmPayloads.push((args ?? {}) as Record<string, unknown>);
        return {
          runId: "run-fresh-1",
          scenario: "fresh_start_from_mac",
          phase: "publishing",
          booksCopiedLocally: 0,
          totalLocalBooks: 4,
          awaitingRemoteConfirmation: true,
          hasVerifiedBackup: true,
        };
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings onInnerDialogChange={onInnerDialogChange} />);
    });
    await flush();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();

    const migrateRadio = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-choose-migrate-btn"]',
    )!;
    const copyRadio = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-choose-copy-btn"]',
    )!;
    const freshRadio = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-choose-fresh-btn"]',
    )!;
    for (const radio of [migrateRadio, copyRadio, freshRadio]) {
      expect(radio.getAttribute("aria-checked")).toBe("false");
      expect(radio.hasAttribute("aria-disabled")).toBe(false);
    }
    expect(mocks.invoke).not.toHaveBeenCalledWith("library_sync_preview", expect.anything());

    // ArrowUp from Merge wraps to Start fresh from this Mac!
    await act(async () => {
      migrateRadio.focus();
      migrateRadio.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true }));
    });
    await flush();

    expect(mocks.invoke.mock.calls.filter(([cmd]) => cmd === "library_sync_preview")).toEqual([
      ["library_sync_preview", expect.objectContaining({
        scenario: "fresh_start_from_mac",
        inspectionHandle: "insp-395-1",
      })],
    ]);
    expect(freshRadio.getAttribute("aria-checked")).toBe("true");
    const verifiedCard = container.querySelector('[data-testid="library-sync-fresh-verified-card"]')!;
    expect(verifiedCard).not.toBeNull();
    expect(verifiedCard.textContent).toContain("4 books verified on this Mac · 12 highlights · 3 notes");

    // Disclosure starts unchecked and Review upload… stays disabled until acknowledged.
    const checkbox = container.querySelector<HTMLInputElement>("#library-sync-disclosure-checkbox")!;
    const reviewUploadBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-confirm-btn"]',
    )!;
    expect(checkbox.checked).toBe(false);
    expect(reviewUploadBtn.disabled).toBe(true);
    expect(reviewUploadBtn.textContent).toContain("Review upload…");

    await act(async () => {
      checkbox.click();
    });
    await flush();
    expect(reviewUploadBtn.disabled).toBe(false);

    // Clicking Review upload… opens Frame 04 modal with default focus on Cancel (no confirm IPC yet).
    await act(async () => {
      reviewUploadBtn.click();
    });
    await flush();

    const uploadDialog = document.querySelector('[data-testid="library-sync-fresh-upload-dialog"]')!;
    expect(uploadDialog).not.toBeNull();
    expect(onInnerDialogChange).toHaveBeenLastCalledWith(true);
    expect(confirmPayloads).toHaveLength(0);
    const cancelBtn = document.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-fresh-upload-cancel-btn"]',
    )!;
    expect(document.activeElement).toBe(cancelBtn);

    // Confirming inside Frame 04 sends library_sync_confirm with disclosure ID.
    await act(async () => {
      document
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-fresh-upload-confirm-btn"]')!
        .click();
    });
    await flush();

    expect(confirmPayloads).toHaveLength(1);
    expect(confirmPayloads[0]).toEqual({
      previewHandle: "prev-fresh-1",
      decisions: {},
      acknowledgedDisclosureId: PROVIDER_MANAGED_DISCLOSURE_ID,
      accountSwitchConfirmed: false,
    });
    expect(onInnerDialogChange).toHaveBeenLastCalledWith(false);
  });

  it("#395: renders Frame 03 blocked Start Fresh for missing local originals, hides disclosure, and supports Check again", async () => {
    let previewCalls = 0;
    mocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "library_sync_get_status") return baseStatus();
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "choose_recovery_mode",
          inspectionHandle: "insp-395-blocked",
          hasLegacyFiles: true,
          legacyBookCount: 0,
          missingLocalBookCount: 1,
          canStartFresh: true,
          preview: null,
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_preview") {
        if (args?.scenario === "fresh_start_from_mac") {
          previewCalls += 1;
          return basePreview({
            previewHandle: `prev-fresh-blocked-${previewCalls}`,
            scenario: "fresh_start_from_mac",
            canCommit: false,
            counts: {
              totalBooksAfter: 3,
              localBooks: 3,
              readableLocalBooks: 2,
              remoteOrSourceBooks: 0,
              toUpload: 2,
              toDownload: 0,
              inBoth: 0,
              missingLocalBooks: 1,
              unavailableOriginals: 1,
              conflictsRequiringDecision: 0,
              staleDeletedBooksSuppressed: 0,
              provenLocalUnpublishedEdits: 0,
            },
            missingOriginals: [
              {
                bookId: "b-miss",
                title: "Dune",
                author: "Frank Herbert",
                status: "missing",
              },
            ],
            blockers: [
              {
                code: "unresolved_book_originals",
                affectedItems: ["Dune"],
                candidateIds: [],
                retryable: true,
              },
            ],
          });
        }
        return basePreview({
          previewHandle: "prev-mig-1",
          scenario: "legacy_migrate_to_v2",
          canCommit: false,
        });
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings />);
    });
    await flush();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-choose-fresh-btn"]')!
        .click();
    });
    await flush();

    const missingSection = container.querySelector('[data-testid="library-sync-missing-originals"]')!;
    expect(missingSection).not.toBeNull();
    expect(missingSection.textContent).toContain("2 of 3 books verified on this Mac");
    expect(missingSection.textContent).toContain("Dune");
    expect(missingSection.textContent).toContain("Missing on Mac");
    expect(missingSection.textContent).toContain("Nothing has been uploaded or deleted");
    // Disclosure and Review upload… are hidden while blocked; Check again is offered.
    expect(container.querySelector('[data-testid="library-sync-disclosure"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-confirm-btn"]')).toBeNull();
    const checkAgainBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-fresh-check-again-btn"]',
    )!;
    expect(checkAgainBtn).not.toBeNull();
    await act(async () => {
      checkAgainBtn.click();
    });
    await flush();
    expect(previewCalls).toBe(2);
  });

  it("#395: renders Frame 05 verifying state without reset button, then Frames 06-11 lifecycle with default Cancel focus and ZH localization", async () => {
    const onInnerDialogChange = vi.fn();
    let currentStatus: LibrarySyncStatusSnapshot = baseStatus({
      state: "pending_confirmation",
      connectedLibrary: {
        lastVerifiedSyncAt: null,
        pendingUploads: 2,
        pendingDownloads: 0,
        pendingCoverDownloads: 0,
        failedDownloads: [],
        totalBooks: 5,
        availableOfflineBooks: 5,
      },
      legacyReset: {
        status: "verifying_upload",
        uploadedBooks: 3,
        totalBooks: 5,
        totalFiles: 0,
        bookFiles: 0,
        coverFiles: 0,
        recordFiles: 0,
        unreadableFiles: 0,
        deletedFiles: 0,
        remainingFiles: 0,
        errorCode: null,
      },
    });

    let resolveConfirmReset: ((value: unknown) => void) | null = null;

    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return currentStatus;
      if (cmd === "library_sync_preview_legacy_reset") {
        return {
          resetHandle: "reset-handle-1",
          totalFiles: 9,
          bookFiles: 3,
          coverFiles: 2,
          recordFiles: 4,
          unreadableFiles: 5,
          legacyDirCount: 4,
          localBooksCount: 5,
          alreadyEmpty: false,
        };
      }
      if (cmd === "library_sync_cancel_legacy_reset") return null;
      if (cmd === "library_sync_confirm_legacy_reset") {
        return new Promise((resolve) => {
          resolveConfirmReset = resolve;
        });
      }
      if (cmd === "library_sync_dismiss_legacy_reset") {
        currentStatus = baseStatus({
          state: "up_to_date",
          connectedLibrary: {
            lastVerifiedSyncAt: 1700000000000,
            pendingUploads: 0,
            pendingDownloads: 0,
            pendingCoverDownloads: 0,
            failedDownloads: [],
            totalBooks: 5,
            availableOfflineBooks: 5,
          },
          legacyReset: null,
        });
        return currentStatus;
      }
      return null;
    });

    await act(async () => {
      root.render(
        <LibrarySyncSettings
          initialStatus={currentStatus}
          onInnerDialogChange={onInnerDialogChange}
        />,
      );
    });
    await flush();

    // Frame 05: verifying upload -> shows uploaded counts, checking copy, NEVER Review reset…
    const verifyingCard = container.querySelector('[data-testid="library-sync-fresh-verifying-card"]')!;
    expect(verifyingCard).not.toBeNull();
    expect(container.textContent).toContain("3 of 5 books uploaded");
    expect(container.textContent).toContain("Checking the iCloud copy");
    expect(container.querySelector('[data-testid="library-sync-review-reset-btn"]')).toBeNull();

    // Transition to Frame 06 (available)
    currentStatus = baseStatus({
      state: "up_to_date",
      connectedLibrary: {
        lastVerifiedSyncAt: 1700000000000,
        pendingUploads: 0,
        pendingDownloads: 0,
        pendingCoverDownloads: 0,
        failedDownloads: [],
        totalBooks: 5,
        availableOfflineBooks: 5,
      },
      legacyReset: {
        status: "available",
        uploadedBooks: 5,
        totalBooks: 5,
        totalFiles: 9,
        bookFiles: 3,
        coverFiles: 2,
        recordFiles: 4,
        unreadableFiles: 5,
        deletedFiles: 0,
        remainingFiles: 9,
        errorCode: null,
      },
    });
    await act(async () => {
      root.render(
        <LibrarySyncSettings
          initialStatus={currentStatus}
          onInnerDialogChange={onInnerDialogChange}
        />,
      );
    });
    await flush();

    expect(container.querySelector('[data-testid="library-sync-legacy-reset-available"]')).not.toBeNull();
    expect(container.textContent).toContain("9 files in the earlier library");

    // Click Review reset… -> Frame 07 dialog opens with default focus on Cancel!
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-review-reset-btn"]')!
        .click();
    });
    await flush();

    const resetDialog = document.querySelector('[data-testid="library-sync-legacy-reset-dialog"]')!;
    expect(resetDialog).not.toBeNull();
    expect(resetDialog.textContent).toContain("Delete the entire earlier library?");
    expect(resetDialog.textContent).toContain("including 5 files Quill couldn't read");
    expect(resetDialog.textContent).toContain("3 book files, 2 covers, and 4 library records");
    expect(resetDialog.textContent).toContain("Delete all 9 files");
    const resetCancelBtn = document.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-legacy-reset-cancel-btn"]',
    )!;
    expect(document.activeElement).toBe(resetCancelBtn);

    // Cancel releases preview handle without deleting.
    await act(async () => {
      resetCancelBtn.click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_cancel_legacy_reset", {
      resetHandle: "reset-handle-1",
    });
    expect(document.querySelector('[data-testid="library-sync-legacy-reset-dialog"]')).toBeNull();

    // Open Frame 07 again and confirm -> Frame 10 deleting state renders with NO reset button!
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-review-reset-btn"]')!
        .click();
    });
    await flush();
    await act(async () => {
      document
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-reset-btn"]')!
        .click();
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-legacy-reset-deleting"]')).not.toBeNull();
    expect(container.querySelector('[data-testid="library-sync-review-reset-btn"]')).toBeNull();

    // Resolve deletion as Frame 11 (incomplete), then Frame 09 (changed), then Frame 08 (completed) + Done!
    currentStatus = {
      ...currentStatus,
      legacyReset: {
        ...currentStatus.legacyReset!,
        status: "incomplete",
        deletedFiles: 4,
        remainingFiles: 5,
        totalFiles: 9,
      },
    };
    await act(async () => {
      resolveConfirmReset?.({
        status: "incomplete",
        totalFiles: 9,
        deletedFiles: 4,
        remainingFiles: 5,
        localBooksCount: 5,
        errorCode: "offline",
      });
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-legacy-reset-incomplete"]')).not.toBeNull();
    expect(container.textContent).toContain("Reset incomplete · 5 files remain");
    expect(container.textContent).toContain("iCloud removed 4 of 9 files");

    // Frame 09 (changed)
    currentStatus = {
      ...currentStatus,
      legacyReset: {
        ...currentStatus.legacyReset!,
        status: "changed",
      },
    };
    await act(async () => {
      root.render(
        <LibrarySyncSettings
          initialStatus={currentStatus}
          onInnerDialogChange={onInnerDialogChange}
        />,
      );
    });
    await flush();
    expect(container.querySelector('[data-testid="library-sync-legacy-reset-changed"]')).not.toBeNull();
    expect(container.querySelector('[data-testid="library-sync-reset-check-again-btn"]')).not.toBeNull();

    // Frame 08 (completed) in ZH, then click Done -> legacy reset section disappears cleanly!
    currentStatus = {
      ...currentStatus,
      legacyReset: {
        ...currentStatus.legacyReset!,
        status: "completed",
        deletedFiles: 9,
        remainingFiles: 0,
        totalFiles: 9,
      },
    };
    await act(async () => {
      await i18n.changeLanguage("zh");
      root.render(
        <LibrarySyncSettings
          initialStatus={currentStatus}
          onInnerDialogChange={onInnerDialogChange}
        />,
      );
    });
    await flush();
    const completedCard = container.querySelector('[data-testid="library-sync-legacy-reset-completed"]')!;
    expect(completedCard).not.toBeNull();
    expect(completedCard.textContent).toContain("已删除全部 9 个旧版文件");

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-reset-done-btn"]')!
        .click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_dismiss_legacy_reset");
    expect(container.querySelector('[data-testid="library-sync-legacy-reset-section"]')).toBeNull();
  });

  it("#395: Frame 05 exposes Check again when up_to_date and directory-only reset remainders never fabricate 0 or 1 files", async () => {
    await act(async () => {
      await i18n.changeLanguage("en");
    });

    // 1. Frame 05 with state === "up_to_date" exposes `Check again` -> invokes `library_sync_sync_now`.
    let currentStatus: LibrarySyncStatusSnapshot = baseStatus({
      state: "up_to_date",
      connectedLibrary: {
        lastVerifiedSyncAt: 1_700_000_000_000,
        pendingUploads: 0,
        pendingDownloads: 0,
        pendingCoverDownloads: 0,
        failedDownloads: [],
        totalBooks: 4,
        availableOfflineBooks: 4,
      },
      legacyReset: {
        status: "verifying_upload",
        uploadedBooks: 4,
        totalBooks: 4,
        totalFiles: 0,
        bookFiles: 0,
        coverFiles: 0,
        recordFiles: 0,
        unreadableFiles: 0,
        deletedFiles: 0,
        remainingFiles: 0,
        remainingDirectories: 0,
        errorCode: null,
      },
    });
    let resolveConfirm: ((value: unknown) => void) | null = null;
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return currentStatus;
      if (cmd === "library_sync_sync_now") return currentStatus;
      if (cmd === "library_sync_preview_legacy_reset") {
        return {
          resetHandle: "reset-folders-only",
          totalFiles: 0,
          bookFiles: 0,
          coverFiles: 0,
          recordFiles: 0,
          unreadableFiles: 0,
          legacyDirCount: 2,
          localBooksCount: 4,
          alreadyEmpty: false,
        };
      }
      if (cmd === "library_sync_confirm_legacy_reset") {
        return new Promise((resolve) => {
          resolveConfirm = resolve;
        });
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings initialStatus={currentStatus} />);
    });
    await flush();

    const recheckBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="library-sync-recheck-verifying-btn"]',
    )!;
    expect(recheckBtn).not.toBeNull();
    await act(async () => {
      recheckBtn.click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("library_sync_sync_now");

    // 2. Directory-only incomplete remainder (`remainingFiles === 0 && remainingDirectories === 2`):
    //    Frame 11 -> Frame 07 -> Frame 10 never show "Delete all 0 files" or fabricate "1 file"!
    currentStatus = {
      ...currentStatus,
      legacyReset: {
        ...currentStatus.legacyReset!,
        status: "incomplete",
        totalFiles: 5,
        deletedFiles: 5,
        remainingFiles: 0,
        remainingDirectories: 2,
      },
    };
    await act(async () => {
      root.render(<LibrarySyncSettings initialStatus={currentStatus} />);
    });
    await flush();

    const incCard = container.querySelector('[data-testid="library-sync-legacy-reset-incomplete"]')!;
    expect(incCard.textContent).toContain("empty folders remain");
    expect(incCard.textContent).not.toContain("0 files remain");

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-review-reset-btn"]')!
        .click();
    });
    await flush();

    const dlg = document.querySelector('[data-testid="library-sync-legacy-reset-dialog"]')!;
    expect(dlg.textContent).toContain("2 empty earlier folders");
    expect(dlg.textContent).toContain("Remove earlier folders");
    expect(dlg.textContent).not.toContain("Delete all 0 files");

    await act(async () => {
      document
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-reset-btn"]')!
        .click();
    });
    await flush();

    const delCard = container.querySelector('[data-testid="library-sync-legacy-reset-deleting"]')!;
    expect(delCard.textContent).toContain("Quill is removing the remaining earlier folders");
    expect(delCard.textContent).not.toContain("removing 1 earlier file");
    expect(delCard.textContent).not.toContain("removing 0 earlier");
    expect(delCard.textContent).not.toContain("removing 5 earlier");

    await act(async () => {
      resolveConfirm?.({
        status: "completed",
        totalFiles: 5,
        deletedFiles: 5,
        remainingFiles: 0,
        localBooksCount: 4,
        errorCode: null,
      });
    });
    await flush();

    // 3. Zero files AND zero directories incomplete state (e.g. post-delete verification failed)
    //    uses neutral recheck copy instead of claiming empty folders remain.
    const unverifiedIncomplete = baseStatus({
      state: "up_to_date",
      connectedLibrary: {
        lastVerifiedSyncAt: 1_700_000_000_000,
        pendingUploads: 0,
        pendingDownloads: 0,
        pendingCoverDownloads: 0,
        failedDownloads: [],
        totalBooks: 4,
        availableOfflineBooks: 4,
      },
      legacyReset: {
        status: "incomplete",
        uploadedBooks: 4,
        totalBooks: 4,
        totalFiles: 5,
        bookFiles: 0,
        coverFiles: 0,
        recordFiles: 0,
        unreadableFiles: 0,
        deletedFiles: 5,
        remainingFiles: 0,
        remainingDirectories: 0,
        errorCode: "offline",
      },
    });
    await act(async () => {
      root.render(<LibrarySyncSettings initialStatus={unverifiedIncomplete} />);
    });
    await flush();
    const verifyCard = container.querySelector('[data-testid="library-sync-legacy-reset-incomplete"]')!;
    expect(verifyCard.textContent).toContain("check iCloud again");
    expect(verifyCard.textContent).not.toContain("empty folders remain");
  });

  it("#395: hides ready reset UI when verification is lost (paused_verification / remote_library_missing) and uses proper singular English copy in Frames 02 & 07", async () => {
    await act(async () => {
      await i18n.changeLanguage("en");
    });

    // 1. SYN-09 reset gate: when confirm fails with `remote_library_missing` and status
    //    transitions to `paused_verification`, the ready reset section disappears and no
    //    misleading "still verifying" error banner is shown!
    let currentStatus: LibrarySyncStatusSnapshot = baseStatus({
      state: "up_to_date",
      connectedLibrary: {
        lastVerifiedSyncAt: 1_700_000_000_000,
        pendingUploads: 0,
        pendingDownloads: 0,
        pendingCoverDownloads: 0,
        failedDownloads: [],
        totalBooks: 2,
        availableOfflineBooks: 2,
      },
      legacyReset: {
        status: "available",
        uploadedBooks: 2,
        totalBooks: 2,
        totalFiles: 7,
        bookFiles: 2,
        coverFiles: 1,
        recordFiles: 4,
        unreadableFiles: 6,
        deletedFiles: 0,
        remainingFiles: 7,
        remainingDirectories: 4,
        errorCode: null,
      },
    });
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return currentStatus;
      if (cmd === "library_sync_preview_legacy_reset") {
        return {
          resetHandle: "reset-syn09",
          totalFiles: 7,
          bookFiles: 2,
          coverFiles: 1,
          recordFiles: 4,
          unreadableFiles: 6,
          legacyDirCount: 4,
          localBooksCount: 2,
          alreadyEmpty: false,
        };
      }
      if (cmd === "library_sync_confirm_legacy_reset") {
        currentStatus = baseStatus({
          state: "paused_verification",
          errorCode: "remote_library_missing",
          connectedLibrary: currentStatus.connectedLibrary,
          // Even if a stale snapshot still carried legacyReset, defensive UI guard hides it!
          legacyReset: currentStatus.legacyReset,
        });
        throw "sync_error:remote_library_missing";
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings initialStatus={currentStatus} />);
    });
    await flush();

    // Open Frame 07 -> check singular "1 cover" copy!
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-review-reset-btn"]')!
        .click();
    });
    await flush();
    const dlg = document.querySelector('[data-testid="library-sync-legacy-reset-dialog"]')!;
    expect(dlg.textContent).toContain("2 book files, 1 cover, and 4 library records");
    expect(dlg.textContent).not.toContain("1 covers");

    // Click Delete -> backend rejects with remote_library_missing & status becomes paused_verification!
    await act(async () => {
      document
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-confirm-reset-btn"]')!
        .click();
    });
    await flush();

    expect(container.querySelector('[data-testid="library-sync-legacy-reset-section"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-review-reset-btn"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-error-banner"]')).toBeNull();
    expect(container.textContent).not.toContain("still verifying");
    expect(container.textContent).toContain("iCloud library not found");

    // 2. Frame 02 singular highlights/notes copy ("2 books verified on this Mac · 1 highlight · 1 note")
    mocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "library_sync_get_status") return baseStatus();
      if (cmd === "library_sync_check_icloud") {
        return {
          outcome: "choose_recovery_mode",
          inspectionHandle: "insp-sing",
          hasLegacyFiles: true,
          legacyBookCount: 0,
          missingLocalBookCount: 0,
          canStartFresh: true,
          preview: null,
        } satisfies CheckIcloudResult;
      }
      if (cmd === "library_sync_preview" && args?.scenario === "fresh_start_from_mac") {
        return basePreview({
          previewHandle: "prev-sing",
          scenario: "fresh_start_from_mac",
          canCommit: true,
          counts: {
            totalBooksAfter: 2,
            localBooks: 2,
            readableLocalBooks: 2,
            remoteOrSourceBooks: 0,
            toUpload: 2,
            toDownload: 0,
            inBoth: 0,
            missingLocalBooks: 0,
            unavailableOriginals: 0,
            conflictsRequiringDecision: 0,
            staleDeletedBooksSuppressed: 0,
            provenLocalUnpublishedEdits: 0,
            localHighlights: 1,
            localNotes: 1,
          },
        });
      }
      return basePreview({ scenario: "legacy_migrate_to_v2", canCommit: false });
    });

    await act(async () => {
      root.render(<LibrarySyncSettings initialStatus={baseStatus()} />);
    });
    await flush();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="library-sync-check-btn"]')!.click();
    });
    await flush();
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-choose-fresh-btn"]')!
        .click();
    });
    await flush();

    const verifiedCard = container.querySelector('[data-testid="library-sync-fresh-verified-card"]')!;
    expect(verifiedCard.textContent).toContain(
      "2 books verified on this Mac · 1 highlight · 1 note",
    );
    expect(verifiedCard.textContent).not.toContain("1 highlights");
    expect(verifiedCard.textContent).not.toContain("1 notes");

    // 3. Stale `up_to_date` + `upload_not_verified` (e.g. missing originating writer while
    //    default v2 folder still exists) demotes from Frame 06 ready card to Frame 05
    //    `verifying_upload` with Check again and NO enabled Review reset button!
    let writerMissingStatus: LibrarySyncStatusSnapshot = baseStatus({
      state: "up_to_date",
      connectedLibrary: {
        lastVerifiedSyncAt: 1_700_000_000_000,
        pendingUploads: 0,
        pendingDownloads: 0,
        pendingCoverDownloads: 0,
        failedDownloads: [],
        totalBooks: 2,
        availableOfflineBooks: 2,
      },
      legacyReset: {
        status: "available",
        uploadedBooks: 2,
        totalBooks: 2,
        totalFiles: 7,
        bookFiles: 2,
        coverFiles: 1,
        recordFiles: 4,
        unreadableFiles: 6,
        deletedFiles: 0,
        remainingFiles: 7,
        remainingDirectories: 4,
        errorCode: null,
      },
    });
    mocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "library_sync_get_status") return writerMissingStatus;
      if (cmd === "library_sync_preview_legacy_reset") {
        writerMissingStatus = {
          ...writerMissingStatus,
          legacyReset: {
            ...writerMissingStatus.legacyReset!,
            status: "verifying_upload",
            errorCode: "upload_not_verified",
          },
        };
        throw "sync_error:upload_not_verified";
      }
      return null;
    });

    await act(async () => {
      root.render(<LibrarySyncSettings key="writer-missing" initialStatus={writerMissingStatus} />);
    });
    await flush();
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-review-reset-btn"]')!
        .click();
    });
    await flush();

    expect(container.querySelector('[data-testid="library-sync-legacy-reset-available"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-review-reset-btn"]')).toBeNull();
    expect(container.querySelector('[data-testid="library-sync-fresh-verifying-card"]')).not.toBeNull();
    expect(container.querySelector('[data-testid="library-sync-recheck-verifying-btn"]')).not.toBeNull();
  });
});
