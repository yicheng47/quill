/** @vitest-environment jsdom */

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../i18n";
import type { LocalRecoverySummary } from "../platform/sync";
import LibrarySyncRecoveryDialog from "./LibrarySyncRecoveryDialog";

describe("LibrarySyncRecoveryDialog", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(async () => {
    await i18n.changeLanguage("en");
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

  it("shows missing books prompt, dismisses on Later or Escape, and emits check_recovery on Check iCloud", async () => {
    const onLater = vi.fn();
    const onPrimaryAction = vi.fn();
    const recovery: LocalRecoverySummary = {
      needsAttention: true,
      missingBookCount: 2,
      invalidBookCount: 0,
      totalLocalBooks: 3,
      readableLocalBooks: 1,
      hasLegacyEvidence: true,
      incompleteRun: null,
      lastCompletedRecovery: null,
    };

    const trigger = document.createElement("button");
    document.body.appendChild(trigger);
    trigger.focus();

    await act(async () => {
      root.render(
        <LibrarySyncRecoveryDialog
          open
          recovery={recovery}
          onLater={onLater}
          onPrimaryAction={onPrimaryAction}
        />,
      );
    });

    const dialog = document.body.querySelector('[data-testid="library-sync-recovery-dialog"]')!;
    expect(dialog.textContent).toContain("Looking for your books?");
    expect(dialog.textContent).toContain("2 of 3 books");
    expect(dialog.textContent).toContain("Settings → Library Sync");

    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onLater).toHaveBeenCalledTimes(1);

    const laterBtn = Array.from(dialog.querySelectorAll("button")).find(
      (b) => b.textContent === "Later",
    )!;
    await act(async () => {
      laterBtn.click();
    });
    expect(onLater).toHaveBeenCalledTimes(2);

    const checkBtn = Array.from(dialog.querySelectorAll("button")).find(
      (b) => b.textContent === "Check iCloud…",
    )!;
    await act(async () => {
      checkBtn.click();
    });
    expect(onPrimaryAction).toHaveBeenCalledWith("check_recovery");

    // Closing restores focus back to the previous element.
    await act(async () => {
      root.render(
        <LibrarySyncRecoveryDialog
          open={false}
          recovery={recovery}
          onLater={onLater}
          onPrimaryAction={onPrimaryAction}
        />,
      );
    });
    expect(document.activeElement).toBe(trigger);
    trigger.remove();
  });

  it("shows resume recovery prompt when an interrupted recovery run is present", async () => {
    const onLater = vi.fn();
    const onPrimaryAction = vi.fn();
    const recovery: LocalRecoverySummary = {
      needsAttention: true,
      missingBookCount: 0,
      invalidBookCount: 0,
      totalLocalBooks: 2,
      readableLocalBooks: 2,
      hasLegacyEvidence: true,
      incompleteRun: {
        runId: "run-int-1",
        scenario: "legacy_local_copy_back",
        phase: "applying_files",
        canResume: true,
        canRollback: true,
        canCancel: true,
      },
      lastCompletedRecovery: null,
    };

    await act(async () => {
      root.render(
        <LibrarySyncRecoveryDialog
          open
          recovery={recovery}
          onLater={onLater}
          onPrimaryAction={onPrimaryAction}
        />,
      );
    });

    const dialog = document.body.querySelector('[data-testid="library-sync-recovery-dialog"]')!;
    expect(dialog.textContent).toContain("Continue your recovery");
    expect(dialog.textContent).not.toContain("Backup verified");
    const resumeBtn = Array.from(dialog.querySelectorAll("button")).find(
      (b) => b.textContent === "Resume",
    )!;
    await act(async () => {
      resumeBtn.click();
    });
    expect(onPrimaryAction).toHaveBeenCalledWith("resume_recovery");
  });

  it("uses neutral interrupted recovery copy without unsupported backup or action claims when canRollback is false", async () => {
    const recovery: LocalRecoverySummary = {
      needsAttention: true,
      missingBookCount: 0,
      invalidBookCount: 0,
      totalLocalBooks: 2,
      readableLocalBooks: 2,
      hasLegacyEvidence: true,
      incompleteRun: {
        runId: "run-stage-no-backup",
        scenario: "legacy_migrate_to_v2",
        phase: "staging",
        canResume: true,
        canRollback: false,
        canCancel: false,
      },
      lastCompletedRecovery: null,
    };

    await act(async () => {
      root.render(
        <LibrarySyncRecoveryDialog
          open
          recovery={recovery}
          onLater={vi.fn()}
          onPrimaryAction={vi.fn()}
        />,
      );
    });

    const dialog = document.body.querySelector('[data-testid="library-sync-recovery-dialog"]')!;
    expect(dialog.textContent).toContain("stopped before finishing");
    expect(dialog.textContent).not.toContain("Backup verified");
    expect(dialog.textContent).not.toContain("restore, or cancel");

    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    expect(dialog.textContent).toContain("完成前中断");
    expect(dialog.textContent).not.toContain("备份已校验");
    expect(dialog.textContent).not.toContain("继续、还原或取消");
  });
});
