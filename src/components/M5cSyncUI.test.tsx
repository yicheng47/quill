/** @vitest-environment jsdom */

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

import fs from "node:fs";
import path from "node:path";
import { act, createRef } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../i18n";
import type { Book } from "../hooks/useBooks";
import type {
  BookSyncStateView,
  EntitySurvivalView,
  HighlightSyncStateView,
  ReadingPositionsStateView,
} from "../platform/sync";
import BookGrid from "./BookGrid";
import BookList from "./BookList";
import { BookActionsOverlay } from "./BookViewSupport";
import BookWaitingView from "./BookWaitingView";
import DeleteBookModal from "./DeleteBookModal";
import HighlightNoteConflictEditor from "./HighlightNoteConflictEditor";
import HighlightsView from "./HighlightsView";
import HomeView from "./HomeView";
import ReaderBottomPills from "./ReaderBottomPills";
import ReadingPositionPicker from "./ReadingPositionPicker";
import { BookSurvivalReviewModal, EntitySurvivalBanner } from "./SurvivalReview";
import BookCover from "./ui/BookCover";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn().mockResolvedValue(() => {}),
  openReaderWindow: vi.fn(),
}));

vi.mock("../platform", () => ({
  invoke: (cmd: string, args?: unknown) => mocks.invoke(cmd, args),
  listen: (event: string, handler: unknown) => mocks.listen(event, handler),
  convertFileSrc: (filePath: string) => `quill-file://local/file?path=${encodeURIComponent(filePath)}`,
}));

vi.mock("../utils/openReaderWindow", () => ({
  openReaderWindow: (...args: unknown[]) => mocks.openReaderWindow(...args),
}));

const flush = async () => {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
};

function makeBook(overrides: Partial<Book> = {}): Book {
  return {
    id: "book-1",
    title: "The Left Hand of Darkness",
    author: "Ursula K. Le Guin",
    description: "A winter journey across Gethen.",
    genre: null,
    cover_path: null,
    cover_data: null,
    file_path: "/tmp/book-1.epub",
    format: "epub",
    status: "reading",
    progress: 42,
    current_cfi: "epubcfi(/6/8!/4/2/1:0)",
    pages: 304,
    available: true,
    created_at: 1_700_000_000,
    updated_at: 1_700_000_100,
    ...overrides,
  };
}

function makeSurvival(overrides: Partial<EntitySurvivalView> = {}): EntitySurvivalView {
  return {
    entityKind: "book",
    entityId: "book-1",
    bookId: "book-1",
    stateToken: "st1.initial",
    deletionVersionTokens: ["v1.del"],
    causes: [
      {
        kind: "surviving_descendant",
        field: null,
        descendantKind: "highlight",
        descendantId: "hl-1",
        reviewCount: null,
      },
    ],
    highlightCount: 2,
    bookmarkCount: 1,
    vocabCount: 0,
    chatCount: 0,
    collectionMembershipCount: 0,
    ...overrides,
  };
}

describe("M5c sync reader and library UI", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(async () => {
    mocks.invoke.mockReset();
    mocks.invoke.mockResolvedValue([]);
    mocks.listen.mockClear();
    mocks.openReaderWindow.mockReset();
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

  it("renders ReadingPositionPicker Option A with equal-% distinct locators, keyboard arrows, Later, confirm, stale notice, and ZH localization", async () => {
    const positions: ReadingPositionsStateView = {
      bookId: "book-1",
      stateToken: "st1.pos1",
      hasConflict: true,
      allVersionTokens: ["v1.a", "v1.b", "v1.c"],
      options: [
        {
          status: "reading",
          progress: 42,
          locator: "epubcfi(/6/8!/4/2/1:0)",
          versionTokens: ["v1.a"],
          isProjected: true,
          isCurrentSession: true,
          origin: "this_device",
        },
        {
          status: "reading",
          progress: 42,
          locator: "epubcfi(/6/8!/4/8/2:14)",
          versionTokens: ["v1.b"],
          isProjected: false,
          isCurrentSession: false,
          origin: "other_device",
        },
        {
          status: "finished",
          progress: 100,
          locator: "epubcfi(/6/20!/4/2/1:0)",
          versionTokens: ["v1.c"],
          isProjected: false,
          isCurrentSession: false,
          origin: "unknown",
        },
      ],
    };

    const triggerRef = createRef<HTMLButtonElement>();
    const onClose = vi.fn();
    const onConfirm = vi.fn().mockResolvedValue(undefined);
    const onToggle = vi.fn();

    await act(async () => {
      root.render(
        <div className="relative h-[400px]">
          <ReaderBottomPills
            bookFormat="epub"
            isDarkPaper={false}
            canGoBack={false}
            jumpBackPage={null}
            onGoBack={vi.fn()}
            progress={42}
            progressPillLabel="Chapter 4"
            timeLeftLabel={null}
            zoom="fit"
            fitPercent={100}
            onZoom={vi.fn()}
            onResetPdfZoom={vi.fn()}
            onPrev={vi.fn()}
            onNext={vi.fn()}
            readingPositions={positions}
            positionPickerOpen={true}
            onTogglePositionPicker={onToggle}
            positionTriggerRef={triggerRef}
            positionPickerElement={
              <ReadingPositionPicker
                open={true}
                positions={positions}
                bookFormat="epub"
                isDarkPaper={false}
                staleNotice={true}
                saving={false}
                triggerRef={triggerRef}
                onClose={onClose}
                onConfirm={onConfirm}
              />
            }
          />
        </div>,
      );
    });

    const trigger = container.querySelector<HTMLButtonElement>(
      '[data-testid="reader-positions-trigger"]',
    );
    expect(trigger?.textContent).toContain("3 positions");

    const radios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    expect(radios).toHaveLength(3);
    expect(radios[0].getAttribute("aria-checked")).toBe("true");
    expect(radios[0].textContent).toContain("42% through");
    expect(radios[0].textContent).toContain("Saved location 1");
    expect(radios[1].textContent).toContain("Saved location 2");
    expect(radios[2].textContent).toContain("Finished (100%)");
    expect(radios[2].textContent).toContain("Another saved position");
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("updated");

    // Equal percentages in the SAME chapter keep both chapter label AND distinct Saved location 1/2
    await act(async () => {
      root.render(
        <ReadingPositionPicker
          open={true}
          positions={{
            bookId: "b-epub",
            stateToken: "st1.same-ch",
            hasConflict: true,
            allVersionTokens: ["v1.a", "v1.b"],
            options: [
              {
                status: "reading",
                progress: 6,
                locator: "epubcfi(/6/16!/4/2/2/1:0)",
                versionTokens: ["v1.a"],
                isProjected: true,
                isCurrentSession: true,
                origin: "this_device",
              },
              {
                status: "reading",
                progress: 6,
                locator: "epubcfi(/6/16!/4/2/10/1:0)",
                versionTokens: ["v1.b"],
                isProjected: false,
                isCurrentSession: false,
                origin: "other_device",
              },
            ],
          }}
          bookFormat="epub"
          isDarkPaper={false}
          staleNotice={false}
          saving={false}
          triggerRef={triggerRef}
          resolveOptionLocation={() => "Letter I"}
          onClose={onClose}
          onConfirm={onConfirm}
        />,
      );
    });
    const sameChRadios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    expect(sameChRadios[0].textContent).toContain("Letter I · 6%");
    expect(sameChRadios[0].textContent).toContain("Saved location 1");
    expect(sameChRadios[1].textContent).toContain("Letter I · 6%");
    expect(sameChRadios[1].textContent).toContain("Saved location 2");

    // Equal percentages in DIFFERENT chapters show each chapter label without redundant Saved location 1/2
    await act(async () => {
      root.render(
        <ReadingPositionPicker
          open={true}
          positions={{
            bookId: "b-epub",
            stateToken: "st1.diff-ch",
            hasConflict: true,
            allVersionTokens: ["v1.a", "v1.b"],
            options: [
              {
                status: "reading",
                progress: 6,
                locator: "epubcfi(/6/16!/4/2/2/1:0)",
                versionTokens: ["v1.a"],
                isProjected: true,
                isCurrentSession: true,
                origin: "this_device",
              },
              {
                status: "reading",
                progress: 6,
                locator: "epubcfi(/6/18!/4/2/2/1:0)",
                versionTokens: ["v1.b"],
                isProjected: false,
                isCurrentSession: false,
                origin: "other_device",
              },
            ],
          }}
          bookFormat="epub"
          isDarkPaper={false}
          staleNotice={false}
          saving={false}
          triggerRef={triggerRef}
          resolveOptionLocation={(opt) =>
            opt.locator?.includes("/6/16") ? "Letter I" : "Letter II"
          }
          onClose={onClose}
          onConfirm={onConfirm}
        />,
      );
    });
    const diffChRadios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    expect(diffChRadios[0].textContent).toContain("Letter I · 6%");
    expect(diffChRadios[0].textContent).not.toContain("Saved location");
    expect(diffChRadios[1].textContent).toContain("Letter II · 6%");
    expect(diffChRadios[1].textContent).not.toContain("Saved location");

    // Unread with preserved locator shows both Unread status and known chapter
    await act(async () => {
      root.render(
        <ReadingPositionPicker
          open={true}
          positions={{
            bookId: "b-epub",
            stateToken: "st1.unread-ch",
            hasConflict: true,
            allVersionTokens: ["v1.u", "v1.r"],
            options: [
              {
                status: "unread",
                progress: 6,
                locator: "epubcfi(/6/16!/4/2/2/1:0)",
                versionTokens: ["v1.u"],
                isProjected: true,
                isCurrentSession: true,
                origin: "this_device",
              },
              {
                status: "reading",
                progress: 24,
                locator: "epubcfi(/6/20!/4/2/2/1:0)",
                versionTokens: ["v1.r"],
                isProjected: false,
                isCurrentSession: false,
                origin: "other_device",
              },
            ],
          }}
          bookFormat="epub"
          isDarkPaper={false}
          staleNotice={false}
          saving={false}
          triggerRef={triggerRef}
          resolveOptionLocation={(opt) =>
            opt.locator?.includes("/6/16") ? "Letter I" : "Chapter 4"
          }
          onClose={onClose}
          onConfirm={onConfirm}
        />,
      );
    });
    const unreadRadios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    expect(unreadRadios[0].textContent).toContain("Marked unread (6%) · Letter I");
    expect(unreadRadios[1].textContent).toContain("Chapter 4 · 24%");

    // Single Finished option alongside a Reading option still displays its known chapter/page label,
    // and updating labels/onClose while option 2 is focused does not steal keyboard focus back to option 1.
    const finishedVsReadingPositions: ReadingPositionsStateView = {
      bookId: "b-epub",
      stateToken: "st1.finished-reading",
      hasConflict: true,
      allVersionTokens: ["v1.r", "v1.f"],
      options: [
        {
          status: "reading",
          progress: 42,
          locator: "epubcfi(/6/20!/4/2/2/1:0)",
          versionTokens: ["v1.r"],
          isProjected: true,
          isCurrentSession: true,
          origin: "this_device",
        },
        {
          status: "finished",
          progress: 100,
          locator: "epubcfi(/6/40!/4/2/2/1:0)",
          versionTokens: ["v1.f"],
          isProjected: false,
          isCurrentSession: false,
          origin: "other_device",
        },
      ],
    };
    await act(async () => {
      root.render(
        <ReadingPositionPicker
          open={true}
          positions={finishedVsReadingPositions}
          bookFormat="epub"
          isDarkPaper={false}
          staleNotice={false}
          saving={false}
          triggerRef={triggerRef}
          resolveOptionLocation={() => null}
          onClose={() => onClose()}
          onConfirm={onConfirm}
        />,
      );
    });
    await new Promise((r) => window.requestAnimationFrame(() => r(undefined)));
    const pendingRadios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    await act(async () => {
      pendingRadios[0].focus();
      pendingRadios[0].dispatchEvent(
        new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }),
      );
    });
    expect(document.activeElement).toBe(pendingRadios[1]);
    expect(pendingRadios[1].getAttribute("aria-checked")).toBe("true");

    await act(async () => {
      root.render(
        <ReadingPositionPicker
          open={true}
          positions={finishedVsReadingPositions}
          bookFormat="epub"
          isDarkPaper={false}
          staleNotice={false}
          saving={false}
          triggerRef={triggerRef}
          resolveOptionLocation={(opt) =>
            opt.status === "finished" ? "Chapter XXIV" : "Chapter IV"
          }
          onClose={() => onClose()}
          onConfirm={onConfirm}
        />,
      );
    });
    await new Promise((r) => window.requestAnimationFrame(() => r(undefined)));
    const resolvedFinishedRadios = Array.from(
      container.querySelectorAll<HTMLButtonElement>('[role="radio"]'),
    );
    expect(resolvedFinishedRadios[0].textContent).toContain("Chapter IV · 42%");
    expect(resolvedFinishedRadios[1].textContent).toContain("Finished (100%) · Chapter XXIV");
    expect(document.activeElement).toBe(resolvedFinishedRadios[1]);
    expect(resolvedFinishedRadios[1].getAttribute("aria-checked")).toBe("true");

    // Re-render original 3-option positions for keyboard & confirm assertions below
    await act(async () => {
      root.render(
        <ReadingPositionPicker
          open={true}
          positions={positions}
          bookFormat="epub"
          isDarkPaper={false}
          staleNotice={true}
          saving={false}
          triggerRef={triggerRef}
          onClose={onClose}
          onConfirm={onConfirm}
        />,
      );
    });
    const resetRadios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    radios.splice(0, radios.length, ...resetRadios);

    // Keyboard navigation selects option 2, then confirm sends that option
    await act(async () => {
      radios[0].dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
    });
    expect(radios[1].getAttribute("aria-checked")).toBe("true");

    const confirmBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Use this position"),
    );
    await act(async () => {
      confirmBtn!.click();
    });
    expect(onConfirm).toHaveBeenCalledWith(positions.options[1]);

    // Later dismisses without calling onConfirm again
    const laterBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Later"),
    );
    await act(async () => {
      laterBtn!.click();
    });
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(onConfirm).toHaveBeenCalledTimes(1);

    // Switch to Chinese + dark paper
    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    await act(async () => {
      root.render(
        <ReadingPositionPicker
          open={true}
          positions={positions}
          bookFormat="pdf"
          isDarkPaper={true}
          staleNotice={false}
          saving={false}
          triggerRef={triggerRef}
          onClose={onClose}
          onConfirm={onConfirm}
        />,
      );
    });
    expect(container.textContent).toContain("有 3 个已保存位置");
    expect(container.textContent).toContain("使用此位置");
  });

  it("omits ReadingPositionPicker trigger when there is no position conflict", async () => {
    await act(async () => {
      root.render(
        <ReaderBottomPills
          bookFormat="epub"
          isDarkPaper={false}
          canGoBack={false}
          jumpBackPage={null}
          onGoBack={vi.fn()}
          progress={50}
          progressPillLabel="Chapter 5"
          timeLeftLabel={null}
          zoom="fit"
          fitPercent={100}
          onZoom={vi.fn()}
          onResetPdfZoom={vi.fn()}
          onPrev={vi.fn()}
          onNext={vi.fn()}
          readingPositions={{
            bookId: "book-1",
            stateToken: "st1.single",
            hasConflict: false,
            allVersionTokens: ["v1.a"],
            options: [
              {
                status: "reading",
                progress: 50,
                locator: "epubcfi(/6/10!/4/2/1:0)",
                versionTokens: ["v1.a"],
                isProjected: true,
                isCurrentSession: true,
                origin: "this_device",
              },
            ],
          }}
        />,
      );
    });
    expect(container.querySelector('[data-testid="reader-positions-trigger"]')).toBeNull();
  });

  it("preserves user draft in HighlightNoteConflictEditor when a newer remote edit arrives and handles cleared note variants", async () => {
    const initialSyncState: HighlightSyncStateView = {
      highlightId: "hl-1",
      bookId: "book-1",
      noteStateToken: "st1.note-v1",
      hasNoteConflict: true,
      noteVariants: [
        { value: "Note from Mac A", versionTokens: ["v1.a"], origin: "this_device" },
        { value: null, versionTokens: ["v1.b"], origin: "other_device" },
      ],
      allNoteVersionTokens: ["v1.a", "v1.b"],
      color: "yellow",
      survival: null,
    };

    const updatedSyncState: HighlightSyncStateView = {
      ...initialSyncState,
      noteStateToken: "st1.note-v2",
      noteVariants: [
        ...initialSyncState.noteVariants,
        { value: "Note from Mac C", versionTokens: ["v1.c"], origin: "other_device" },
      ],
      allNoteVersionTokens: ["v1.a", "v1.b", "v1.c"],
    };

    const onExpand = vi.fn();
    const onCancel = vi.fn();
    const onResolved = vi.fn();

    // Collapsed view shows version count and Review button
    await act(async () => {
      root.render(
        <HighlightNoteConflictEditor
          syncState={initialSyncState}
          expanded={false}
          onExpand={onExpand}
          onCancel={onCancel}
          onResolved={onResolved}
        />,
      );
    });
    expect(container.textContent).toContain("2 note versions");
    const reviewBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Review"),
    );
    await act(async () => {
      reviewBtn!.click();
    });
    expect(onExpand).toHaveBeenCalledTimes(1);

    // Expanded view shows both the text variant and cleared variant
    await act(async () => {
      root.render(
        <HighlightNoteConflictEditor
          syncState={initialSyncState}
          expanded={true}
          onExpand={onExpand}
          onCancel={onCancel}
          onResolved={onResolved}
        />,
      );
    });
    expect(container.textContent).toContain("Note from Mac A");
    expect(container.textContent).toContain("Note cleared");
    expect(container.textContent).not.toContain("Note cleared on another device");

    const textarea = container.querySelector<HTMLTextAreaElement>("textarea")!;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set;
      setter?.call(textarea, "My combined draft note");
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(textarea.value).toBe("My combined draft note");

    // Newer remote edit arrives mid-draft: draft MUST stay intact and banner must appear
    await act(async () => {
      root.render(
        <HighlightNoteConflictEditor
          syncState={updatedSyncState}
          expanded={true}
          onExpand={onExpand}
          onCancel={onCancel}
          onResolved={onResolved}
        />,
      );
    });
    expect(container.querySelector('[data-testid="note-conflict-stale-banner"]')).not.toBeNull();
    expect(textarea.value).toBe("My combined draft note");

    // Save button is disabled until user reviews the newer change
    const saveBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find((b) =>
      b.textContent?.includes("Save Note"),
    );
    expect(saveBtn?.disabled).toBe(true);

    // Clicking "Review changes" reveals Mac C's note while keeping the user's draft intact
    const reviewChangesBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Review changes"),
    );
    await act(async () => {
      reviewChangesBtn!.click();
    });
    expect(container.textContent).toContain("Note from Mac C");
    expect(textarea.value).toBe("My combined draft note");
    expect(saveBtn?.disabled).toBe(false);

    mocks.invoke.mockResolvedValueOnce({
      status: "resolved",
      note: "My combined draft note",
      highlightState: null,
    });
    await act(async () => {
      saveBtn!.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("sync_resolve_highlight_note", {
      highlightId: "hl-1",
      note: "My combined draft note",
      shownVersionTokens: ["v1.a", "v1.b", "v1.c"],
      expectedStateToken: "st1.note-v2",
    });
    expect(onResolved).toHaveBeenCalledWith("My combined draft note");

    // Locally cleared and unknown-origin cleared variants use neutral cleared copy (no false "another device" claim) in EN and ZH.
    const localAndUnknownClearedState: HighlightSyncStateView = {
      highlightId: "hl-2",
      bookId: "book-1",
      noteStateToken: "st1.note-cleared",
      hasNoteConflict: true,
      noteVariants: [
        { value: null, versionTokens: ["v1.local-clear"], origin: "this_device" },
        { value: null, versionTokens: ["v1.unk-clear"], origin: "unknown" },
        { value: "Remote note text", versionTokens: ["v1.rem"], origin: "other_device" },
      ],
      allNoteVersionTokens: ["v1.local-clear", "v1.unk-clear", "v1.rem"],
      color: "yellow",
      survival: null,
    };
    await act(async () => {
      root.render(
        <HighlightNoteConflictEditor
          key="hl-2"
          syncState={localAndUnknownClearedState}
          expanded={true}
          onExpand={onExpand}
          onCancel={onCancel}
          onResolved={onResolved}
        />,
      );
    });
    const variantRows = Array.from(
      container.querySelectorAll('[data-testid="highlight-note-conflict-editor"] .divide-y > div'),
    );
    expect(variantRows).toHaveLength(3);
    expect(variantRows[0].textContent).toContain("Saved on this Mac");
    expect(variantRows[0].textContent).toContain("Note cleared");
    expect(variantRows[0].textContent).not.toContain("another device");
    expect(variantRows[1].textContent).toContain("Version 2");
    expect(variantRows[1].textContent).toContain("Note cleared");
    expect(variantRows[1].textContent).not.toContain("another device");

    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    expect(variantRows[0].textContent).toContain("保存于此 Mac");
    expect(variantRows[0].textContent).toContain("笔记已清空");
    expect(variantRows[0].textContent).not.toContain("其他设备");
    expect(variantRows[1].textContent).toContain("版本 2");
    expect(variantRows[1].textContent).toContain("笔记已清空");
    expect(variantRows[1].textContent).not.toContain("其他设备");
  });

  it("handles Keep, two-step Delete with descendant consequences, and stale rejection in SurvivalReview", async () => {
    const survival = makeSurvival();
    const book = makeBook();
    const onClose = vi.fn();
    const onResolved = vi.fn();

    await act(async () => {
      root.render(
        <BookSurvivalReviewModal
          open={true}
          book={book}
          survival={survival}
          onClose={onClose}
          onResolved={onResolved}
        />,
      );
    });

    expect(container.textContent).toContain("Kept after edit");
    expect(container.textContent).toContain("highlight was added or edited");

    // Step 1: click Delete… -> enters confirmation showing descendant consequences
    const deleteStep1 = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Delete…"),
    );
    await act(async () => {
      deleteStep1!.click();
    });
    expect(container.textContent).toContain("Delete this book?");
    expect(container.textContent).toContain("2 highlights, 1 bookmark");

    // Stale response keeps modal open and refreshes survival without calling onResolved
    const refreshedSurvival = makeSurvival({
      stateToken: "st1.updated",
      highlightCount: 3,
    });
    mocks.invoke.mockResolvedValueOnce({
      status: "stale",
      survival: refreshedSurvival,
    });
    const confirmDelete = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Delete book"),
    );
    await act(async () => {
      confirmDelete!.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("sync_delete_survived_entity", {
      entityKind: "book",
      entityId: "book-1",
      expectedStateToken: "st1.initial",
    });
    expect(onResolved).not.toHaveBeenCalled();
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("changed");

    // Now Keep book succeeds with the refreshed state token
    mocks.invoke.mockResolvedValueOnce({ status: "kept", survival: null });
    const keepBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Keep book"),
    );
    await act(async () => {
      keepBtn!.click();
    });
    await flush();

    expect(mocks.invoke).toHaveBeenCalledWith("sync_keep_entity", {
      entityKind: "book",
      entityId: "book-1",
      shownDeletionTokens: ["v1.del"],
      expectedStateToken: "st1.updated",
    });
    expect(onResolved).toHaveBeenCalledTimes(1);

    // Inline EntitySurvivalBanner for a highlight
    const hlSurvival = makeSurvival({
      entityKind: "highlight",
      entityId: "hl-9",
      causes: [
        {
          kind: "concurrent_field_edit",
          field: "note",
          descendantKind: null,
          descendantId: null,
          reviewCount: null,
        },
      ],
      highlightCount: 0,
      bookmarkCount: 0,
    });
    const onUpdated = vi.fn();
    await act(async () => {
      root.render(
        <EntitySurvivalBanner
          survival={hlSurvival}
          itemLabel="Winter passage"
          onUpdated={onUpdated}
        />,
      );
    });
    expect(container.textContent).toContain("note was edited");
    mocks.invoke.mockResolvedValueOnce({ status: "kept", survival: null });
    const keepHlBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Keep highlight"),
    );
    await act(async () => {
      keepHlBtn!.click();
    });
    await flush();
    expect(onUpdated).toHaveBeenCalledTimes(1);

    // Membership-only book survival surfaces collection link consequences in Step 1 and Step 2 (EN & ZH).
    const membershipBookSurvival = makeSurvival({
      entityKind: "book",
      entityId: "book-mem",
      bookId: "book-mem",
      causes: [
        {
          kind: "surviving_descendant",
          field: null,
          descendantKind: "collection_membership",
          descendantId: "col-1:book-mem",
          reviewCount: null,
        },
      ],
      highlightCount: 0,
      bookmarkCount: 0,
      vocabCount: 0,
      chatCount: 0,
      collectionMembershipCount: 1,
    });
    await act(async () => {
      root.render(
        <BookSurvivalReviewModal
          open={true}
          book={makeBook({ id: "book-mem", title: "Collected Book" })}
          survival={membershipBookSurvival}
          onClose={onClose}
          onResolved={onResolved}
        />,
      );
    });
    expect(container.textContent).toContain("Affects 1 collection link");
    const bookMemDeleteStep1 = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Delete…"),
    )!;
    await act(async () => {
      bookMemDeleteStep1.click();
    });
    expect(container.textContent).toContain("This also removes 1 collection link.");

    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    expect(container.textContent).toContain("同时还会移除 1 个书单关联。");
    await act(async () => {
      await i18n.changeLanguage("en");
    });

    // Membership-only collection survival banner surfaces collection link consequences on delete confirmation (EN & ZH).
    const membershipCollectionSurvival = makeSurvival({
      entityKind: "collection",
      entityId: "col-1",
      bookId: null,
      causes: [
        {
          kind: "surviving_descendant",
          field: null,
          descendantKind: "collection_membership",
          descendantId: "col-1:book-1",
          reviewCount: null,
        },
      ],
      highlightCount: 0,
      bookmarkCount: 0,
      vocabCount: 0,
      chatCount: 0,
      collectionMembershipCount: 2,
    });
    await act(async () => {
      root.render(
        <EntitySurvivalBanner
          survival={membershipCollectionSurvival}
          itemLabel="Favorites"
          onUpdated={onUpdated}
        />,
      );
    });
    const colDeleteStep1 = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Delete…"),
    )!;
    await act(async () => {
      colDeleteStep1.click();
    });
    expect(container.textContent).toContain("This also removes 2 collection links.");

    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    expect(container.textContent).toContain("同时还会移除 2 个书单关联。");
  });

  it("surfaces availability states and retry independently across BookGrid, BookList, HomeView, and BookWaitingView while omitting sync affordances for ready books", async () => {
    const readyBook = makeBook({ id: "ready-1", title: "Ready Local Book", progress: 65 });
    const downloadingBook = makeBook({ id: "dl-1", title: "Syncing Book", progress: 18 });
    const failedBook = makeBook({ id: "fail-1", title: "Corrupt Book", progress: 4 });
    const survivedBook = makeBook({ id: "surv-1", title: "Survived Book", progress: 30 });

    const syncStates = new Map<string, BookSyncStateView>([
      [
        "ready-1",
        {
          bookId: "ready-1",
          bookAvailability: "ready",
          coverAvailability: "missing",
          errorCode: null,
          positionVariantCount: 1,
          hasPositionConflict: false,
          survival: null,
        },
      ],
      [
        "dl-1",
        {
          bookId: "dl-1",
          bookAvailability: "downloading",
          coverAvailability: "downloading",
          errorCode: null,
          positionVariantCount: 1,
          hasPositionConflict: false,
          survival: null,
        },
      ],
      [
        "fail-1",
        {
          bookId: "fail-1",
          bookAvailability: "failed",
          coverAvailability: "ready",
          errorCode: "verification_failed",
          positionVariantCount: 1,
          hasPositionConflict: false,
          survival: null,
        },
      ],
      [
        "surv-1",
        {
          bookId: "surv-1",
          bookAvailability: "ready",
          coverAvailability: "ready",
          errorCode: null,
          positionVariantCount: 1,
          hasPositionConflict: false,
          survival: makeSurvival({ entityId: "surv-1", bookId: "surv-1" }),
        },
      ],
    ]);

    const onRetryBook = vi.fn();
    const onReviewSurvival = vi.fn();

    // Grid view: ready book has NO sync pill even though cover is missing; downloading/failed/survived show pills
    await act(async () => {
      root.render(
        <BookGrid
          books={[readyBook, downloadingBook, failedBook, survivedBook]}
          bookSyncStates={syncStates}
          syncControlsEnabled={true}
          onRetryBook={onRetryBook}
          onReviewSurvival={onReviewSurvival}
        />,
      );
    });
    expect(container.querySelector('[data-testid="book-availability-pill-ready-1"]')).toBeNull();
    expect(container.querySelector('[data-testid="book-availability-pill-dl-1"]')?.textContent).toContain(
      "Downloading",
    );
    const retryBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="book-retry-btn-fail-1"]',
    );
    expect(retryBtn?.textContent).toContain("Retry download");
    await act(async () => {
      retryBtn!.click();
    });
    expect(onRetryBook).toHaveBeenCalledWith("fail-1");
    expect(mocks.openReaderWindow).not.toHaveBeenCalled();

    const survBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="book-survival-pill-surv-1"]',
    );
    await act(async () => {
      survBtn!.click();
    });
    expect(onReviewSurvival).toHaveBeenCalledWith(
      survivedBook,
      syncStates.get("surv-1")!.survival,
      false,
    );

    // List view preserves progress (4%) and shows verification-failed guidance + Retry download
    await act(async () => {
      root.render(
        <BookList
          books={[failedBook, readyBook]}
          bookSyncStates={syncStates}
          syncControlsEnabled={true}
          onRetryBook={onRetryBook}
          onReviewSurvival={onReviewSurvival}
        />,
      );
    });
    expect(container.textContent).toContain("4%");
    expect(container.textContent).toContain("Download failed");
    expect(container.textContent).toContain("couldn't be verified");
    expect(container.querySelector('[data-testid="book-list-retry-btn-fail-1"]')).not.toBeNull();

    // Home view surfaces availability on Now Reading without losing progress
    await act(async () => {
      root.render(
        <HomeView
          books={[failedBook, readyBook]}
          totalBooksCount={2}
          booksLoading={false}
          collections={[]}
          bookSyncStates={syncStates}
          syncControlsEnabled={true}
          onRetryBook={onRetryBook}
          onReviewSurvival={onReviewSurvival}
          onNavigate={vi.fn()}
          onImport={vi.fn()}
        />,
      );
    });
    await flush();
    expect(container.textContent).toContain("Retry download");

    // BookWaitingView shows an indeterminate progressbar (with zero fake byte percentage) ONLY while downloading
    const onBack = vi.fn();
    const onOpenSync = vi.fn();
    await act(async () => {
      root.render(
        <BookWaitingView
          book={downloadingBook}
          availability="downloading"
          syncControlsEnabled={true}
          onBackToLibrary={onBack}
          onRetryDownload={() => onRetryBook(downloadingBook.id)}
          onOpenLibrarySync={onOpenSync}
        />,
      );
    });
    const indeterminateBar = container.querySelector(
      '[data-testid="book-waiting-indeterminate-progress"]',
    );
    expect(indeterminateBar).not.toBeNull();
    expect(indeterminateBar?.getAttribute("role")).toBe("progressbar");
    expect(indeterminateBar?.getAttribute("aria-valuenow")).toBeNull();
    expect(container.textContent).toContain("Downloading this book");
    expect(container.textContent).not.toMatch(/\b\d+%\b/);

    // BookWaitingView handles verification_failed, offline, low_space, and disconnected states without progressbar
    await act(async () => {
      root.render(
        <BookWaitingView
          book={failedBook}
          availability="failed"
          errorCode="verification_failed"
          syncControlsEnabled={true}
          onBackToLibrary={onBack}
          onRetryDownload={() => onRetryBook(failedBook.id)}
          onOpenLibrarySync={onOpenSync}
        />,
      );
    });
    expect(container.querySelector('[data-testid="book-waiting-indeterminate-progress"]')).toBeNull();
    expect(container.textContent).toContain("Couldn't verify this book file");
    expect(container.textContent).toContain("Retry download");

    await act(async () => {
      root.render(
        <BookWaitingView
          book={failedBook}
          availability="disconnected"
          syncControlsEnabled={true}
          onBackToLibrary={onBack}
          onOpenLibrarySync={onOpenSync}
        />,
      );
    });
    expect(container.textContent).toContain("Not on this Mac");
    const openSyncBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Open Library Sync"),
    );
    await act(async () => {
      openSyncBtn!.click();
    });
    expect(onOpenSync).toHaveBeenCalledTimes(1);

    // BookCover cache-busts when coverVersion increments after delayed cover arrival
    await act(async () => {
      root.render(
        <BookCover
          title="Delayed Cover"
          author="Author"
          coverPath="/tmp/covers/book-1.jpg"
          coverVersion={2}
        />,
      );
    });
    const img = container.querySelector("img");
    expect(img?.getAttribute("src")).toContain("&v=2");
  });

  it("keeps EN and ZH localization keys in exact parity for all M5c sync keys", () => {
    const enJson = JSON.parse(
      fs.readFileSync(path.resolve(__dirname, "../i18n/en.json"), "utf8"),
    ) as Record<string, string>;
    const zhJson = JSON.parse(
      fs.readFileSync(path.resolve(__dirname, "../i18n/zh.json"), "utf8"),
    ) as Record<string, string>;

    expect(Object.keys(zhJson).sort()).toEqual(Object.keys(enJson).sort());

    const m5cKeys = Object.keys(enJson).filter(
      (k) =>
        k.startsWith("syncConflict.") ||
        k.startsWith("syncAvailability.") ||
        k === "bookMenu.reviewDeletionConflict",
    );
    expect(m5cKeys.length).toBeGreaterThan(50);
    for (const key of m5cKeys) {
      expect(enJson[key].trim().length).toBeGreaterThan(0);
      expect(zhJson[key].trim().length).toBeGreaterThan(0);
    }
  });

  it("invalidates in-progress survival Delete confirmation when a newer survival prop arrives mid-confirmation", async () => {
    const t1 = makeSurvival({ entityKind: "highlight", entityId: "hl-1", stateToken: "st1.T1" });
    const t2 = makeSurvival({ entityKind: "highlight", entityId: "hl-1", stateToken: "st1.T2" });
    const onUpdated = vi.fn();

    await act(async () => {
      root.render(
        <EntitySurvivalBanner survival={t1} itemLabel="Highlight 1" onUpdated={onUpdated} />,
      );
    });

    // Click Delete… on T1 -> enters confirmation pinned to T1
    const deleteStep1 = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Delete…"),
    )!;
    await act(async () => {
      deleteStep1.click();
    });
    expect(container.textContent).toContain("Delete this highlight?");

    // Deliver T2 while confirmation is open -> MUST invalidate confirmation and show stale alert!
    await act(async () => {
      root.render(
        <EntitySurvivalBanner survival={t2} itemLabel="Highlight 1" onUpdated={onUpdated} />,
      );
    });
    expect(container.textContent).not.toContain("Delete this highlight?");
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("changed");
    expect(mocks.invoke).not.toHaveBeenCalled();

    // Same guarantee for BookSurvivalReviewModal when open on T1 and T2 arrives!
    const book = makeBook();
    const bookT1 = makeSurvival({ stateToken: "st1.book-T1", highlightCount: 1 });
    const bookT2 = makeSurvival({ stateToken: "st1.book-T2", highlightCount: 2 });
    await act(async () => {
      root.render(
        <BookSurvivalReviewModal
          open={true}
          book={book}
          survival={bookT1}
          startInDeleteConfirm={true}
          onClose={vi.fn()}
          onResolved={vi.fn()}
        />,
      );
    });
    expect(container.textContent).toContain("Delete this book?");
    await act(async () => {
      root.render(
        <BookSurvivalReviewModal
          open={true}
          book={book}
          survival={bookT2}
          startInDeleteConfirm={true}
          onClose={vi.fn()}
          onResolved={vi.fn()}
        />,
      );
    });
    expect(container.textContent).not.toContain("Delete this book?");
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("changed");
  });

  it("protects regular single-version HighlightsView drafts against unseen N2 and keeps conflict editor mounted through 2-to-1 refresh", async () => {
    const book = makeBook();
    const booksById = new Map([[book.id, book]]);
    let currentHighlight = {
      id: "hl-reg",
      book_id: book.id,
      cfi_range: "epubcfi(/6/4!)",
      color: "yellow",
      note: "N1",
      text_content: "Passage text",
      created_at: 1000,
      updated_at: 1000,
      book_title: book.title,
      book_author: book.author,
    };
    let currentSyncState: HighlightSyncStateView = {
      highlightId: "hl-reg",
      bookId: book.id,
      noteStateToken: "st1.N1",
      hasNoteConflict: false,
      noteVariants: [{ value: "N1", versionTokens: ["v1.n1"], origin: "this_device" }],
      allNoteVersionTokens: ["v1.n1"],
      color: "yellow",
      survival: null,
    };

    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_all_highlights") return [currentHighlight];
      if (cmd === "get_highlight_counts") {
        return {
          total: 1,
          book_count: 1,
          books: [
            {
              book_id: book.id,
              book_title: book.title,
              book_author: book.author,
              book_progress: 42,
              cover_path: null,
              cover_data: null,
              count: 1,
            },
          ],
        };
      }
      if (cmd === "sync_get_highlight_states") return [currentSyncState];
      if (cmd === "sync_resolve_highlight_note") {
        return {
          status: "stale",
          note: null,
          highlightState: {
            ...currentSyncState,
            noteStateToken: "st1.N2",
            noteVariants: [{ value: "N2 from Mac B", versionTokens: ["v1.n2"], origin: "other_device" }],
            allNoteVersionTokens: ["v1.n2"],
          },
        };
      }
      return [];
    });

    await act(async () => {
      root.render(
        <HighlightsView booksById={booksById} syncRefreshVersion={0} onNavigateToLibrary={vi.fn()} />,
      );
    });
    await flush();

    // Open regular note edit on N1 and type draft
    const editBtn = container.querySelector<HTMLButtonElement>('button[aria-label="Edit note"]')!;
    await act(async () => {
      editBtn.click();
    });
    const textarea = container.querySelector<HTMLTextAreaElement>("textarea")!;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set;
      setter?.call(textarea, "My unsaved draft over N1");
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    // Save when core reports N1 was replaced by sole N2 -> MUST keep draft intact & show stale banner!
    const saveBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find((b) =>
      b.textContent?.includes("Save Note"),
    )!;
    await act(async () => {
      saveBtn.click();
    });
    await flush();

    expect(container.querySelector('[data-testid="regular-note-stale-banner"]')).not.toBeNull();
    expect(container.textContent).toContain("N2 from Mac B");
    expect(textarea.value).toBe("My unsaved draft over N1");
    expect(saveBtn.disabled).toBe(true);

    // Now test 2-to-1 refresh while HighlightNoteConflictEditor is expanded -> MUST stay mounted & preserve draft!
    currentSyncState = {
      highlightId: "hl-reg",
      bookId: book.id,
      noteStateToken: "st1.two",
      hasNoteConflict: true,
      noteVariants: [
        { value: "Note A", versionTokens: ["v1.a"], origin: "this_device" },
        { value: "Note B", versionTokens: ["v1.b"], origin: "other_device" },
      ],
      allNoteVersionTokens: ["v1.a", "v1.b"],
      color: "yellow",
      survival: null,
    };
    await act(async () => {
      root.unmount();
    });
    root = createRoot(container);
    await act(async () => {
      root.render(
        <HighlightsView booksById={booksById} syncRefreshVersion={0} onNavigateToLibrary={vi.fn()} />,
      );
    });
    await flush();

    const reviewBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Review"),
    )!;
    await act(async () => {
      reviewBtn.click();
    });
    const conflictTextarea = container.querySelector<HTMLTextAreaElement>("textarea")!;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set;
      setter?.call(conflictTextarea, "Draft kept across 2-to-1");
      conflictTextarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    // Remote resolves 2 variants down to 1 (hasNoteConflict: false) and syncRefreshVersion increments!
    currentHighlight = { ...currentHighlight, note: "Resolved remotely" };
    currentSyncState = {
      highlightId: "hl-reg",
      bookId: book.id,
      noteStateToken: "st1.one-after-two",
      hasNoteConflict: false,
      noteVariants: [
        { value: "Resolved remotely", versionTokens: ["v1.r"], origin: "other_device" },
      ],
      allNoteVersionTokens: ["v1.r"],
      color: "yellow",
      survival: null,
    };
    await act(async () => {
      root.render(
        <HighlightsView booksById={booksById} syncRefreshVersion={1} onNavigateToLibrary={vi.fn()} />,
      );
    });
    await flush();

    expect(container.querySelector('[data-testid="highlight-note-conflict-editor"]')).not.toBeNull();
    expect(container.querySelector('[data-testid="note-conflict-stale-banner"]')).not.toBeNull();
    expect(container.querySelector<HTMLTextAreaElement>("textarea")?.value).toBe(
      "Draft kept across 2-to-1",
    );
  });

  it("routes DeleteBookModal back to survival review on delayed metadata or stale delete refusal", async () => {
    const book = makeBook();
    const survival = makeSurvival();
    const onClose = vi.fn();
    const onSurvivalRequired = vi.fn();
    const onConfirm = vi.fn().mockRejectedValueOnce(new Error("sync_error:delete_stale"));

    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "sync_get_book_delete_state") {
        return {
          bookId: book.id,
          deleteStateToken: "dt1.initial",
          survival: null,
        };
      }
      return [];
    });

    await act(async () => {
      root.render(
        <DeleteBookModal
          book={book}
          onClose={onClose}
          onConfirm={onConfirm}
          onSurvivalRequired={onSurvivalRequired}
        />,
      );
    });
    await flush();

    // Confirming when core refuses sync_error:delete_stale shows stale alert instead of closing
    const confirmBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Delete"),
    )!;
    await act(async () => {
      confirmBtn.click();
    });
    await flush();
    expect(onConfirm).toHaveBeenCalledWith(book.id, "dt1.initial");
    expect(onClose).not.toHaveBeenCalled();
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("changed");

    // If survival arrives before or during delete, modal routes straight to onSurvivalRequired
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "sync_get_book_delete_state") {
        return {
          bookId: book.id,
          deleteStateToken: "dt1.surv",
          survival,
        };
      }
      return [];
    });
    onConfirm.mockRejectedValueOnce(new Error("sync_error:survival_review_required"));
    await act(async () => {
      confirmBtn.click();
    });
    await flush();
    expect(onSurvivalRequired).toHaveBeenCalledWith(book, survival);
  });

  it("keeps BookActionsOverlay DeleteBookModal pinned across parent rerenders and disables Confirm on pending or failed reads", async () => {
    const book = makeBook({ id: "book-pin", title: "Pinned Book" });
    let resolveDeferred!: (val: unknown) => void;
    let fetchCount = 0;

    mocks.invoke.mockImplementation((cmd: string) => {
      if (cmd === "sync_get_book_delete_state") {
        fetchCount += 1;
        if (fetchCount === 1) {
          return new Promise((resolve) => {
            resolveDeferred = resolve;
          });
        }
        return Promise.resolve({
          bookId: book.id,
          deleteStateToken: "dt1.T2-unseen",
          survival: null,
        });
      }
      if (cmd === "delete_book") return Promise.resolve(null);
      return Promise.resolve([]);
    });

    const renderOverlay = (extraTitle: string) => (
      <BookActionsOverlay
        contextMenu={null}
        editBook={null}
        deleteTarget={{ ...book, title: extraTitle }}
        onCloseMenu={vi.fn()}
        onEditBook={vi.fn()}
        onDeleteTarget={vi.fn()}
        onReviewSurvival={vi.fn()}
        onBooksChanged={vi.fn()}
      />
    );

    await act(async () => {
      root.render(renderOverlay("Pinned Book"));
    });

    // While snapshot read is pending, Confirm MUST stay disabled!
    const getConfirmBtn = () =>
      Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find((b) =>
        b.textContent?.includes("Delete Book"),
      )!;
    expect(getConfirmBtn().disabled).toBe(true);

    // Resolve with T1 -> Confirm becomes enabled
    await act(async () => {
      resolveDeferred({ bookId: book.id, deleteStateToken: "dt1.T1", survival: null });
    });
    await flush();
    expect(getConfirmBtn().disabled).toBe(false);
    expect(fetchCount).toBe(1);

    // Parent rerenders with fresh inline closures (simulating background sync rerender) ->
    // MUST NOT refetch or replace T1 with T2!
    await act(async () => {
      root.render(renderOverlay("Pinned Book Updated"));
    });
    await flush();
    expect(fetchCount).toBe(1);

    await act(async () => {
      getConfirmBtn().click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("delete_book", {
      id: book.id,
      expectedDeleteToken: "dt1.T1",
    });

    // Failed snapshot read disables Confirm, shows error + Retry, and Retry recovers cleanly!
    await act(async () => {
      root.unmount();
    });
    root = createRoot(container);
    let failOnce = true;
    mocks.invoke.mockImplementation((cmd: string) => {
      if (cmd === "sync_get_book_delete_state") {
        if (failOnce) {
          failOnce = false;
          return Promise.reject(new Error("read failed"));
        }
        return Promise.resolve({
          bookId: book.id,
          deleteStateToken: "dt1.recovered",
          survival: null,
        });
      }
      return Promise.resolve([]);
    });

    await act(async () => {
      root.render(renderOverlay("Pinned Book"));
    });
    await flush();
    expect(getConfirmBtn().disabled).toBe(true);
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("latest state");

    const retryBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
      (b) => b.textContent === "Retry",
    )!;
    await act(async () => {
      retryBtn.click();
    });
    await flush();
    expect(getConfirmBtn().disabled).toBe(false);
  });

  it("handles delayed N2 metadata mismatch, 1-to-2 transition while typing, highlight delete stale token, and conflict editor stale-before-event race", async () => {
    const book = makeBook();
    const booksById = new Map([[book.id, book]]);
    const hlRow = {
      id: "hl-delay",
      book_id: book.id,
      cfi_range: "epubcfi(/6/4!)",
      color: "yellow",
      note: "N1",
      text_content: "Passage text",
      created_at: 1000,
      updated_at: 1000,
      book_title: book.title,
      book_author: book.author,
    };

    // Part 1: Row shows N1, first delayed sync_get_highlight_states returns N2 ->
    // MUST refuse to silently pin N2, keep draft intact, show stale banner, and never call update_highlight_note!
    const pendingMeta: Array<(rows: HighlightSyncStateView[]) => void> = [];
    mocks.invoke.mockImplementation((cmd: string) => {
      if (cmd === "list_all_highlights") return Promise.resolve([hlRow]);
      if (cmd === "get_highlight_counts") {
        return Promise.resolve({
          total: 1,
          book_count: 1,
          books: [
            {
              book_id: book.id,
              book_title: book.title,
              book_author: book.author,
              book_progress: 42,
              cover_path: null,
              cover_data: null,
              count: 1,
            },
          ],
        });
      }
      if (cmd === "sync_get_highlight_states") {
        return new Promise<HighlightSyncStateView[]>((resolve) => {
          pendingMeta.push(resolve);
        });
      }
      return Promise.resolve([]);
    });

    await act(async () => {
      root.render(
        <HighlightsView booksById={booksById} syncRefreshVersion={0} onNavigateToLibrary={vi.fn()} />,
      );
    });
    await flush();

    // Open Edit note BEFORE metadata resolves -> Save is disabled while loading!
    const editBtn = container.querySelector<HTMLButtonElement>('button[aria-label="Edit note"]')!;
    await act(async () => {
      editBtn.click();
    });
    const textarea = container.querySelector<HTMLTextAreaElement>("textarea")!;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set;
      setter?.call(textarea, "Draft typed over N1");
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const saveBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find((b) =>
      b.textContent?.includes("Save Note"),
    )!;
    expect(saveBtn.disabled).toBe(true);

    // Delayed metadata returns N2 (unseen!) -> MUST surface stale banner and keep Save disabled!
    await act(async () => {
      for (const resolve of pendingMeta.splice(0)) {
        resolve([
          {
            highlightId: "hl-delay",
            bookId: book.id,
            noteStateToken: "st1.N2",
            deleteStateToken: "dt1.hl-1",
            hasNoteConflict: false,
            noteVariants: [
              { value: "N2 from peer", versionTokens: ["v1.n2"], origin: "other_device" },
            ],
            allNoteVersionTokens: ["v1.n2"],
            color: "yellow",
            survival: null,
          },
        ]);
      }
    });
    await flush();
    expect(container.querySelector('[data-testid="regular-note-stale-banner"]')).not.toBeNull();
    expect(container.textContent).toContain("N2 from peer");
    expect(textarea.value).toBe("Draft typed over N1");
    expect(saveBtn.disabled).toBe(true);
    expect(mocks.invoke).not.toHaveBeenCalledWith("update_highlight_note", expect.anything());

    // Part 2: 1-to-2 conflict transition while typing in regular editor keeps draft mounted & saves with both tokens!
    let liveSyncState: HighlightSyncStateView = {
      highlightId: "hl-delay",
      bookId: book.id,
      noteStateToken: "st1.N1-match",
      deleteStateToken: "dt1.hl-a",
      hasNoteConflict: false,
      noteVariants: [{ value: "N1", versionTokens: ["v1.n1"], origin: "this_device" }],
      allNoteVersionTokens: ["v1.n1"],
      color: "yellow",
      survival: null,
    };
    let deleteAttempts = 0;
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_all_highlights") return [hlRow];
      if (cmd === "get_highlight_counts") {
        return {
          total: 1,
          book_count: 1,
          books: [
            {
              book_id: book.id,
              book_title: book.title,
              book_author: book.author,
              book_progress: 42,
              cover_path: null,
              cover_data: null,
              count: 1,
            },
          ],
        };
      }
      if (cmd === "sync_get_highlight_states") return [liveSyncState];
      if (cmd === "sync_resolve_highlight_note") {
        return { status: "resolved", note: "Combined 1-to-2 draft", highlightState: null };
      }
      if (cmd === "remove_highlight") {
        deleteAttempts += 1;
        if (deleteAttempts === 1) {
          liveSyncState = { ...liveSyncState, deleteStateToken: "dt1.hl-b" };
          throw new Error("sync_error:delete_stale");
        }
        return null;
      }
      return [];
    });

    await act(async () => {
      root.unmount();
    });
    root = createRoot(container);
    await act(async () => {
      root.render(
        <HighlightsView booksById={booksById} syncRefreshVersion={0} onNavigateToLibrary={vi.fn()} />,
      );
    });
    await flush();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="Edit note"]')?.click();
    });
    const draftArea = container.querySelector<HTMLTextAreaElement>("textarea")!;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set;
      setter?.call(draftArea, "Combined 1-to-2 draft");
      draftArea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    // Incoming 1-to-2 conflict arrives mid-typing!
    liveSyncState = {
      ...liveSyncState,
      noteStateToken: "st1.two-variants",
      hasNoteConflict: true,
      noteVariants: [
        { value: "N1", versionTokens: ["v1.n1"], origin: "this_device" },
        { value: "Remote competing note", versionTokens: ["v1.n2"], origin: "other_device" },
      ],
      allNoteVersionTokens: ["v1.n1", "v1.n2"],
    };
    await act(async () => {
      root.render(
        <HighlightsView booksById={booksById} syncRefreshVersion={1} onNavigateToLibrary={vi.fn()} />,
      );
    });
    await flush();

    // Regular textarea MUST remain mounted with draft intact and stale banner showing both versions,
    // AND ordinary Delete button MUST stay unavailable during active draft/conflict!
    expect(container.querySelector<HTMLTextAreaElement>("textarea")?.value).toBe(
      "Combined 1-to-2 draft",
    );
    expect(container.querySelector('[data-testid="regular-note-stale-banner"]')).not.toBeNull();
    expect(container.textContent).toContain("Remote competing note");
    expect(container.querySelector('button[aria-label="Delete highlight"]')).toBeNull();

    // Click Review changes -> Save submits BOTH reviewed version tokens!
    const reviewChangesBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Review changes"),
    )!;
    await act(async () => {
      reviewChangesBtn.click();
    });
    const saveAfterReview = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
      (b) => b.textContent?.includes("Save Note"),
    )!;
    expect(saveAfterReview.disabled).toBe(false);
    await act(async () => {
      saveAfterReview.click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("sync_resolve_highlight_note", {
      highlightId: "hl-delay",
      note: "Combined 1-to-2 draft",
      shownVersionTokens: ["v1.n1", "v1.n2"],
      expectedStateToken: "st1.two-variants",
    });

    // Part 3: Ordinary highlight delete popover pins deleteStateToken, refuses to arm on
    // stale/mismatched/conflicting responses, and works once refreshed & re-verified!
    liveSyncState = {
      ...liveSyncState,
      hasNoteConflict: false,
      noteVariants: [{ value: "N1", versionTokens: ["v1.n1"], origin: "this_device" }],
      allNoteVersionTokens: ["v1.n1"],
      deleteStateToken: "dt1.hl-a",
    };
    await act(async () => {
      root.render(
        <HighlightsView booksById={booksById} syncRefreshVersion={2} onNavigateToLibrary={vi.fn()} />,
      );
    });
    await flush();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="Delete highlight"]')?.click();
    });
    await flush();
    const getRemoveBtn = () =>
      Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
        (b) => b.textContent === "Remove",
      )!;
    expect(getRemoveBtn().disabled).toBe(false);
    await act(async () => {
      getRemoveBtn().click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("remove_highlight", {
      id: "hl-delay",
      expectedDeleteToken: "dt1.hl-a",
    });
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("changed");
    // On delete_stale, Remove MUST stay disabled (NOT silently armed with dt1.hl-b)!
    expect(getRemoveBtn().disabled).toBe(true);
    // Explicitly click Review changes to re-verify against the refreshed card -> now Remove arms dt1.hl-b!
    const popoverReviewBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
      (b) => b.textContent?.includes("Review changes"),
    )!;
    await act(async () => {
      popoverReviewBtn.click();
    });
    await flush();
    expect(getRemoveBtn().disabled).toBe(false);
    await act(async () => {
      getRemoveBtn().click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("remove_highlight", {
      id: "hl-delay",
      expectedDeleteToken: "dt1.hl-b",
    });

    // Also verify mismatched response on popover open refuses to arm Remove!
    liveSyncState = {
      ...liveSyncState,
      hasNoteConflict: false,
      noteVariants: [{ value: "Unseen N2", versionTokens: ["v1.n2"], origin: "other_device" }],
      allNoteVersionTokens: ["v1.n2"],
      deleteStateToken: "dt1.unseen",
    };
    await act(async () => {
      root.unmount();
    });
    root = createRoot(container);
    await act(async () => {
      root.render(
        <HighlightsView booksById={booksById} syncRefreshVersion={0} onNavigateToLibrary={vi.fn()} />,
      );
    });
    await flush();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="Delete highlight"]')?.click();
    });
    await flush();
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("changed");
    expect(getRemoveBtn().disabled).toBe(true);

    // Part 4: HighlightNoteConflictEditor stale Save response (T2) -> Review changes -> Save
    // BEFORE sync:library-updated updates prop (still T1) MUST NOT re-queue T1!
    const t1State: HighlightSyncStateView = {
      highlightId: "hl-race",
      bookId: book.id,
      noteStateToken: "st1.T1",
      deleteStateToken: "dt1.T1",
      hasNoteConflict: true,
      noteVariants: [
        { value: "Note A", versionTokens: ["v1.a"], origin: "this_device" },
        { value: "Note B", versionTokens: ["v1.b"], origin: "other_device" },
      ],
      allNoteVersionTokens: ["v1.a", "v1.b"],
      color: "yellow",
      survival: null,
    };
    const t2State: HighlightSyncStateView = {
      ...t1State,
      noteStateToken: "st1.T2",
      noteVariants: [
        ...t1State.noteVariants,
        { value: "Note C", versionTokens: ["v1.c"], origin: "other_device" },
      ],
      allNoteVersionTokens: ["v1.a", "v1.b", "v1.c"],
    };
    let saveCalls = 0;
    const onResolved = vi.fn();
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "sync_resolve_highlight_note") {
        saveCalls += 1;
        if (saveCalls === 1) {
          return { status: "stale", note: null, highlightState: t2State };
        }
        return { status: "resolved", note: "Note A", highlightState: null };
      }
      return [];
    });

    await act(async () => {
      root.unmount();
    });
    root = createRoot(container);
    await act(async () => {
      root.render(
        <HighlightNoteConflictEditor
          syncState={t1State}
          expanded={true}
          onExpand={vi.fn()}
          onCancel={vi.fn()}
          onResolved={onResolved}
        />,
      );
    });

    const conflictSaveBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
      (b) => b.textContent?.includes("Save Note"),
    )!;
    await act(async () => {
      conflictSaveBtn.click();
    });
    await flush();
    expect(container.querySelector('[data-testid="note-conflict-stale-banner"]')).not.toBeNull();

    // Click Review changes while parent prop is STILL T1 -> stale banner MUST disappear & NOT return!
    const reviewBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Review changes"),
    )!;
    await act(async () => {
      reviewBtn.click();
    });
    await flush();
    expect(container.querySelector('[data-testid="note-conflict-stale-banner"]')).toBeNull();
    expect(container.textContent).toContain("Note C");

    // Immediately click Save BEFORE prop updates to T2 -> sends T2 and resolves cleanly!
    await act(async () => {
      conflictSaveBtn.click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenLastCalledWith("sync_resolve_highlight_note", {
      highlightId: "hl-race",
      note: "Note A",
      shownVersionTokens: ["v1.a", "v1.b", "v1.c"],
      expectedStateToken: "st1.T2",
    });
    expect(onResolved).toHaveBeenCalledWith("Note A");
  });

  it("distinguishes two Finished (100%) positions with different locators in ReadingPositionPicker", async () => {
    const positions: ReadingPositionsStateView = {
      bookId: "book-1",
      stateToken: "st1.two-fin",
      hasConflict: true,
      allVersionTokens: ["v1.f1", "v1.f2"],
      options: [
        {
          status: "finished",
          progress: 100,
          locator: "epubcfi(/6/18!/4/2/1:0)",
          versionTokens: ["v1.f1"],
          isProjected: true,
          isCurrentSession: true,
          origin: "this_device",
        },
        {
          status: "finished",
          progress: 100,
          locator: "epubcfi(/6/20!/4/2/1:0)",
          versionTokens: ["v1.f2"],
          isProjected: false,
          isCurrentSession: false,
          origin: "other_device",
        },
      ],
    };

    const triggerRef = createRef<HTMLButtonElement>();
    await act(async () => {
      root.render(
        <ReadingPositionPicker
          open={true}
          positions={positions}
          bookFormat="epub"
          isDarkPaper={false}
          staleNotice={false}
          saving={false}
          triggerRef={triggerRef}
          onClose={vi.fn()}
          onConfirm={vi.fn()}
        />,
      );
    });
    const radios = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
    expect(radios).toHaveLength(2);
    expect(radios[0].textContent).toContain("Saved location 1");
    expect(radios[1].textContent).toContain("Saved location 2");
  });
});
