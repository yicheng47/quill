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
    expect(dialog.textContent).toContain("Some books are missing from this Mac");
    expect(dialog.textContent).toContain("2 of 3 books");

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
    expect(dialog.textContent).toContain("Finish recovering your library");
    const resumeBtn = Array.from(dialog.querySelectorAll("button")).find(
      (b) => b.textContent === "Resume recovery",
    )!;
    await act(async () => {
      resumeBtn.click();
    });
    expect(onPrimaryAction).toHaveBeenCalledWith("resume_recovery");
  });
});
