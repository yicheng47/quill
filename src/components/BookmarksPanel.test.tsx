/** @vitest-environment jsdom */

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../i18n";
import type { ResolveSavedItemPages } from "../utils/savedItemPages";
import BookmarksPanel from "./BookmarksPanel";

const mockInvoke = vi.fn();

vi.mock("../platform", () => ({
  invoke: (cmd: string, args?: unknown) => mockInvoke(cmd, args),
  listen: vi.fn().mockResolvedValue(() => {}),
}));

const sampleHighlights = [
  {
    id: "hl-1",
    book_id: "book-1",
    cfi_range: "cfi-h",
    color: "purple",
    note: null,
    text_content: "We must imagine Sisyphus happy.",
    created_at: Math.floor(Date.now() / 1000) - 60,
    updated_at: Math.floor(Date.now() / 1000) - 60,
  },
];

const sampleBookmarks = [
  {
    id: "bm-1",
    book_id: "book-1",
    cfi: "cfi-b",
    label: "Chapter III",
    created_at: Math.floor(Date.now() / 1000) - 120,
    updated_at: Math.floor(Date.now() / 1000) - 120,
  },
];

describe("BookmarksPanel nested action keyboard isolation", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(async () => {
    document.documentElement.classList.add("dawn");
    await i18n.changeLanguage("en");
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_highlights") return sampleHighlights;
      if (cmd === "list_bookmarks") return sampleBookmarks;
      if (cmd === "sync_get_highlight_states") {
        return sampleHighlights.map((h) => ({
          highlightId: h.id,
          bookId: h.book_id,
          noteStateToken: `st1.${h.id}`,
          deleteStateToken: `dt1.${h.id}`,
          hasNoteConflict: false,
          noteVariants: [{ value: h.note, versionTokens: [], origin: "this_device" }],
          allNoteVersionTokens: [],
          color: h.color,
          survival: null,
        }));
      }
      if (cmd === "sync_get_entity_survivals") return [];
      return null;
    });
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    container.remove();
    document.documentElement.classList.remove("dawn");
    mockInvoke.mockReset();
  });

  async function renderPanel(overrides: {
    onNavigate?: (cfi: string) => void;
    onAsk?: (text: string, cfi?: string) => void;
    onRemoveHighlight?: (cfiRange: string) => void;
  } = {}) {
    await act(async () => {
      root.render(
        <BookmarksPanel
          bookId="book-1"
          bookTitle="The Myth of Sisyphus"
          onNavigate={overrides.onNavigate ?? vi.fn()}
          onAsk={overrides.onAsk ?? vi.fn()}
          onRemoveHighlight={overrides.onRemoveHighlight ?? vi.fn()}
        />,
      );
    });
    // Flush async list_highlights / list_bookmarks invocations
    await act(async () => {
      await Promise.resolve();
    });
  }

  function dispatchKey(el: Element, key: "Enter" | " "): KeyboardEvent {
    const ev = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
    el.dispatchEvent(ev);
    return ev;
  }

  it("does not intercept Enter or Space on Ask or Delete inside Highlights tab", async () => {
    const onNavigate = vi.fn();
    const onAsk = vi.fn();
    const onRemoveHighlight = vi.fn();
    await renderPanel({ onNavigate, onAsk, onRemoveHighlight });

    const askBtn = Array.from(container.querySelectorAll("button")).find((el) =>
      el.textContent?.includes("Ask"),
    );
    expect(askBtn).toBeDefined();

    for (const key of ["Enter", " "] as const) {
      const ev = dispatchKey(askBtn!, key);
      expect(ev.defaultPrevented).toBe(false);
    }
    expect(onNavigate).not.toHaveBeenCalled();

    await act(async () => {
      askBtn!.click();
    });
    expect(onAsk).toHaveBeenCalledWith("We must imagine Sisyphus happy.", "cfi-h");
    expect(onNavigate).not.toHaveBeenCalled();

    const deleteBtn = Array.from(container.querySelectorAll("button")).find((el) =>
      el.textContent?.includes("Delete"),
    );
    expect(deleteBtn).toBeDefined();
    for (const key of ["Enter", " "] as const) {
      const ev = dispatchKey(deleteBtn!, key);
      expect(ev.defaultPrevented).toBe(false);
    }
    expect(onNavigate).not.toHaveBeenCalled();

    await act(async () => {
      deleteBtn!.click();
    });
    expect(mockInvoke).toHaveBeenCalledWith("remove_highlight", {
      id: "hl-1",
      expectedDeleteToken: "dt1.hl-1",
    });
    expect(onRemoveHighlight).toHaveBeenCalledWith("cfi-h");
    expect(onNavigate).not.toHaveBeenCalled();
  });

  it("still navigates when Enter or Space is pressed on the highlight card itself", async () => {
    const onNavigate = vi.fn();
    await renderPanel({ onNavigate });

    const card = container.querySelector('[role="button"]');
    expect(card).not.toBeNull();

    const enterEv = dispatchKey(card!, "Enter");
    expect(enterEv.defaultPrevented).toBe(true);
    expect(onNavigate).toHaveBeenLastCalledWith("cfi-h");

    const spaceEv = dispatchKey(card!, " ");
    expect(spaceEv.defaultPrevented).toBe(true);
    expect(onNavigate).toHaveBeenCalledTimes(2);
  });

  it("does not intercept Enter or Space on Delete inside Bookmarks tab while preserving card navigation", async () => {
    const onNavigate = vi.fn();
    await renderPanel({ onNavigate });

    const bookmarksTab = container.querySelectorAll<HTMLButtonElement>('[role="tab"]')[1];
    await act(async () => {
      bookmarksTab.click();
    });

    const card = container.querySelector('[role="button"]');
    expect(card).not.toBeNull();
    const enterEv = dispatchKey(card!, "Enter");
    expect(enterEv.defaultPrevented).toBe(true);
    expect(onNavigate).toHaveBeenLastCalledWith("cfi-b");
    onNavigate.mockClear();

    const deleteBtn = container.querySelector<HTMLButtonElement>('button[aria-label="Delete"]');
    expect(deleteBtn).not.toBeNull();

    for (const key of ["Enter", " "] as const) {
      const ev = dispatchKey(deleteBtn!, key);
      expect(ev.defaultPrevented).toBe(false);
    }
    expect(onNavigate).not.toHaveBeenCalled();

    await act(async () => {
      deleteBtn!.click();
    });
    expect(mockInvoke).toHaveBeenCalledWith("remove_bookmark", { id: "bm-1" });
    expect(onNavigate).not.toHaveBeenCalled();
  });

  it("keeps highlight quote and note text selectable inside clickable cards and skips navigation while text is selected", async () => {
    const onNavigate = vi.fn();
    await renderPanel({ onNavigate });

    const card = container.querySelector<HTMLElement>('[role="button"]');
    expect(card).not.toBeNull();
    const quote = Array.from(card!.querySelectorAll("p")).find((p) =>
      p.textContent?.includes("We must imagine Sisyphus happy."),
    );
    expect(quote).toBeDefined();
    expect(quote!.className).toContain("select-text");

    const range = document.createRange();
    range.selectNodeContents(quote!);
    const sel = window.getSelection();
    sel?.removeAllRanges();
    sel?.addRange(range);

    await act(async () => {
      card!.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, detail: 1 }));
    });
    expect(onNavigate).not.toHaveBeenCalled();

    // Keyboard / AT-style click (detail === 0) still navigates even while a range is active.
    await act(async () => {
      card!.click();
    });
    expect(onNavigate).toHaveBeenCalledWith("cfi-h");
    onNavigate.mockClear();

    sel?.removeAllRanges();
    await act(async () => {
      card!.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, detail: 1 }));
    });
    expect(onNavigate).toHaveBeenCalledWith("cfi-h");
  });

  it("keeps Highlights and Bookmarks scroll offsets inset 4px inside the panel's p-4 padding", async () => {
    await renderPanel();

    const panel = container.firstElementChild as HTMLElement;
    expect(panel.className).toContain("p-4");
    expect(panel.className).not.toContain("@[340px]/panel:p-5");

    const checkScrollBox = () => {
      const scrollBox = container.querySelector<HTMLElement>(".overflow-y-auto");
      expect(scrollBox).not.toBeNull();
      expect(scrollBox!.className).toContain("-mr-3");
      expect(scrollBox!.className).toContain("pr-3");
      expect(scrollBox!.className).not.toContain("-mr-4");
    };

    checkScrollBox();

    const bookmarksTab = container.querySelectorAll<HTMLButtonElement>('[role="tab"]')[1];
    await act(async () => {
      bookmarksTab.click();
    });
    checkScrollBox();
  });

  it("shows each highlight and bookmark's own resolved page, hides labels while resolving or unresolved, and stays stable across navigation", async () => {
    const multiHighlights = [
      { ...sampleHighlights[0], id: "hl-1", cfi_range: "cfi-h1", text_content: "First passage." },
      { ...sampleHighlights[0], id: "hl-2", cfi_range: "cfi-h2", text_content: "Second passage." },
      { ...sampleHighlights[0], id: "hl-3", cfi_range: "cfi-h-bad", text_content: "Broken passage." },
    ];
    const multiBookmarks = [
      { ...sampleBookmarks[0], id: "bm-1", cfi: "cfi-b1", label: "Chapter III" },
      { ...sampleBookmarks[0], id: "bm-2", cfi: "cfi-b2", label: "Chapter V" },
      { ...sampleBookmarks[0], id: "bm-3", cfi: "cfi-b-bad", label: "Unknown" },
    ];
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_highlights") return multiHighlights;
      if (cmd === "list_bookmarks") return multiBookmarks;
      return null;
    });

    let settleResolve!: (value: Map<string, number>) => void;
    const resolvePages = vi.fn<ResolveSavedItemPages>(
      () =>
        new Promise<Map<string, number>>((resolve) => {
          settleResolve = resolve;
        }),
    );

    const onAsk = vi.fn();
    await act(async () => {
      root.render(
        <BookmarksPanel
          bookId="book-1"
          bookTitle="Frankenstein"
          currentCfi="cfi-b1"
          onAsk={onAsk}
          resolvePages={resolvePages}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });

    // While resolving, no page labels render
    expect(resolvePages).toHaveBeenCalledTimes(1);
    expect(container.textContent).not.toContain("p. ");

    await act(async () => {
      settleResolve(
        new Map([
          ["cfi-h1", 14],
          ["cfi-h2", 42],
          ["cfi-b1", 19],
          ["cfi-b2", 37],
        ]),
      );
    });
    await act(async () => {
      await Promise.resolve();
    });

    const highlightCards = Array.from(container.querySelectorAll<HTMLElement>('[role="button"]'));
    expect(highlightCards).toHaveLength(3);
    expect(highlightCards[0].textContent).toContain("p. 14");
    expect(highlightCards[1].textContent).toContain("p. 42");
    expect(highlightCards[2].textContent).not.toContain("p. ");

    // Clicking Ask on a resolved highlight forwards its resolved page; unresolved omits it
    const firstAsk = Array.from(highlightCards[0].querySelectorAll("button")).find((el) =>
      el.textContent?.includes("Ask"),
    )!;
    await act(async () => {
      firstAsk.click();
    });
    expect(onAsk).toHaveBeenLastCalledWith("First passage.", "cfi-h1", 14);

    const unresolvedAsk = Array.from(highlightCards[2].querySelectorAll("button")).find((el) =>
      el.textContent?.includes("Ask"),
    )!;
    await act(async () => {
      unresolvedAsk.click();
    });
    expect(onAsk).toHaveBeenLastCalledWith("Broken passage.", "cfi-h-bad");

    // Reader turns pages (currentCfi changes): highlight labels stay fixed without re-resolving
    await act(async () => {
      root.render(
        <BookmarksPanel
          bookId="book-1"
          bookTitle="Frankenstein"
          currentCfi="cfi-b2"
          onAsk={onAsk}
          resolvePages={resolvePages}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(resolvePages).toHaveBeenCalledTimes(1);
    expect(highlightCards[0].textContent).toContain("p. 14");
    expect(highlightCards[1].textContent).toContain("p. 42");

    // Switch to Bookmarks tab: each bookmark shows its own Page N label and omits unresolved CFIs
    const bookmarksTab = container.querySelectorAll<HTMLButtonElement>('[role="tab"]')[1];
    await act(async () => {
      bookmarksTab.click();
    });

    const bookmarkCards = Array.from(container.querySelectorAll<HTMLElement>('[role="button"]'));
    expect(bookmarkCards).toHaveLength(3);
    expect(bookmarkCards[0].textContent).toContain("Page 19");
    expect(bookmarkCards[1].textContent).toContain("Page 37");
    expect(bookmarkCards[2].textContent).not.toContain("Page ");

    // Turn page again on Bookmarks tab: bookmark labels stay fixed
    await act(async () => {
      root.render(
        <BookmarksPanel
          bookId="book-1"
          bookTitle="Frankenstein"
          currentCfi="cfi-chapter-10"
          resolvePages={resolvePages}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(bookmarkCards[0].textContent).toContain("Page 19");
    expect(bookmarkCards[1].textContent).toContain("Page 37");
  });

  it("shows Saved for legacy PDF bookmarks matching a pdf:v1 currentCfi while preserving exact EPUB CFI matching", async () => {
    const legacyPdfBookmarks = [
      { ...sampleBookmarks[0], id: "bm-legacy-cfi", cfi: "epubcfi(/6/10)", label: "Page 5 legacy CFI" },
      { ...sampleBookmarks[0], id: "bm-legacy-page", cfi: "page:7", label: "Page 8 legacy page" },
      { ...sampleBookmarks[0], id: "bm-epub", cfi: "epubcfi(/6/10!/4/2)", label: "EPUB paragraph 2" },
    ];
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_highlights") return [];
      if (cmd === "list_bookmarks") return legacyPdfBookmarks;
      return null;
    });

    const renderWithCfi = async (currentCfi: string) => {
      await act(async () => {
        root.render(
          <BookmarksPanel
            bookId="book-1"
            bookTitle="Mixed Book"
            currentCfi={currentCfi}
          />,
        );
      });
      await act(async () => {
        await Promise.resolve();
      });
    };

    const bookmarkActionButton = () =>
      Array.from(container.querySelectorAll("button")).find(
        (b) => b.getAttribute("role") !== "tab" && (b.textContent === "Saved" || b.textContent === "Bookmark"),
      );

    await renderWithCfi("pdf:v1:p5");
    expect(bookmarkActionButton()?.textContent).toBe("Saved");

    await renderWithCfi("pdf:v1:p8");
    expect(bookmarkActionButton()?.textContent).toBe("Saved");

    await renderWithCfi("pdf:v1:p6");
    expect(bookmarkActionButton()?.textContent).toBe("Bookmark");

    // Non-pdf:v1 EPUB CFIs still require exact equality
    await renderWithCfi("epubcfi(/6/10!/4/8)");
    expect(bookmarkActionButton()?.textContent).toBe("Bookmark");

    await renderWithCfi("epubcfi(/6/10!/4/2)");
    expect(bookmarkActionButton()?.textContent).toBe("Saved");
  });

  it("pins Keep and Delete survival tokens, handles stale refusal without auto-rearm or overlay removal, and removes only the surviving highlight on fresh Delete", async () => {
    const onRemoveHighlight = vi.fn();
    let keepDone = false;
    let deleteAttempts = 0;
    const siblingHighlight = {
      id: "hl-sibling",
      book_id: "book-1",
      cfi_range: "cfi-sibling",
      color: "blue",
      note: "Sibling note",
      text_content: "Unrelated sibling highlight",
      created_at: 1_700_000_005_000,
    };
    const highlightsWithSibling = [...sampleHighlights, siblingHighlight];
    const baseSurvival = {
      entityKind: "highlight",
      entityId: "hl-1",
      bookId: "book-1",
      stateToken: "st1.surv",
      deletionVersionTokens: ["v1.del"],
      causes: [
        {
          kind: "concurrent_field_edit",
          field: "color",
          descendantKind: null,
          descendantId: null,
          reviewCount: null,
        },
      ],
      highlightCount: 0,
      bookmarkCount: 0,
      vocabCount: 0,
      chatCount: 0,
      collectionMembershipCount: 0,
    };
    const updatedSurvival = {
      ...baseSurvival,
      stateToken: "st1.surv-v2",
      deletionVersionTokens: ["v1.del", "v2.del"],
    };
    const survivalState = {
      highlightId: "hl-1",
      bookId: "book-1",
      noteStateToken: "st1.note",
      hasNoteConflict: false,
      noteVariants: [{ value: null, versionTokens: ["v1.a"], origin: "this_device" }],
      allNoteVersionTokens: ["v1.a"],
      color: "purple",
      survival: baseSurvival,
    };
    const siblingState = {
      highlightId: "hl-sibling",
      bookId: "book-1",
      noteStateToken: "st1.sib-note",
      hasNoteConflict: false,
      noteVariants: [{ value: "Sibling note", versionTokens: ["v1.sib"], origin: "this_device" }],
      allNoteVersionTokens: ["v1.sib"],
      color: "blue",
      deleteStateToken: "dt1.sib",
      survival: null,
    };

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_highlights") {
        return deleteAttempts >= 2 ? [siblingHighlight] : highlightsWithSibling;
      }
      if (cmd === "list_bookmarks") return [];
      if (cmd === "sync_get_highlight_states") {
        if (deleteAttempts >= 2) return [siblingState];
        return keepDone
          ? [{ ...survivalState, survival: null }, siblingState]
          : [survivalState, siblingState];
      }
      if (cmd === "sync_keep_entity") {
        keepDone = true;
        return { status: "kept", survival: null };
      }
      if (cmd === "sync_delete_survived_entity") {
        deleteAttempts += 1;
        if (deleteAttempts === 1) {
          return { status: "stale", survival: updatedSurvival };
        }
        return { status: "deleted", survival: null };
      }
      return [];
    });

    await act(async () => {
      root.render(
        <BookmarksPanel
          bookId="book-1"
          bookTitle="Test Book"
          onRemoveHighlight={onRemoveHighlight}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });

    // 1. Clicking Keep highlight sends pinned deletion/state tokens and MUST NOT remove any overlay!
    const keepBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Keep highlight"),
    )!;
    await act(async () => {
      keepBtn.click();
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(mockInvoke).toHaveBeenCalledWith("sync_keep_entity", {
      entityKind: "highlight",
      entityId: "hl-1",
      shownDeletionTokens: ["v1.del"],
      expectedStateToken: "st1.surv",
    });
    expect(onRemoveHighlight).not.toHaveBeenCalled();

    // 2. Remount fresh surviving state -> first final Delete sends pinned ID/state token and receives stale:
    //    must show changed alert, MUST NOT remove any overlay, and MUST NOT auto-rearm confirmation.
    keepDone = false;
    mockInvoke.mockClear();
    await act(async () => {
      root.unmount();
    });
    root = createRoot(container);
    await act(async () => {
      root.render(
        <BookmarksPanel
          bookId="book-1"
          bookTitle="Test Book"
          onRemoveHighlight={onRemoveHighlight}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });
    const deleteStep1 = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Delete…"),
    )!;
    await act(async () => {
      deleteStep1.click();
    });
    const confirmDelete1 = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Delete highlight"),
    )!;
    expect(confirmDelete1).toBeDefined();
    await act(async () => {
      confirmDelete1.click();
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(mockInvoke).toHaveBeenCalledWith("sync_delete_survived_entity", {
      entityKind: "highlight",
      entityId: "hl-1",
      expectedStateToken: "st1.surv",
    });
    expect(onRemoveHighlight).not.toHaveBeenCalled();
    expect(container.querySelector('[role="alert"]')?.textContent).toContain(
      "This item changed while you were reviewing it",
    );
    // Confirmation MUST disarm (no auto-rearm): final Delete button gone, step-1 Delete… back.
    expect(
      Array.from(container.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("Delete highlight"),
      ),
    ).toBeUndefined();
    const deleteStep1AfterStale = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Delete…"),
    )!;
    expect(deleteStep1AfterStale).toBeDefined();

    // 3. Explicit fresh two-step Delete sends the updated state token and removes ONLY the surviving highlight overlay.
    await act(async () => {
      deleteStep1AfterStale.click();
    });
    const confirmDelete2 = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Delete highlight"),
    )!;
    expect(confirmDelete2).toBeDefined();
    await act(async () => {
      confirmDelete2.click();
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(mockInvoke).toHaveBeenCalledWith("sync_delete_survived_entity", {
      entityKind: "highlight",
      entityId: "hl-1",
      expectedStateToken: "st1.surv-v2",
    });
    expect(onRemoveHighlight).toHaveBeenCalledTimes(1);
    expect(onRemoveHighlight).toHaveBeenCalledWith("cfi-h");
    expect(onRemoveHighlight).not.toHaveBeenCalledWith("cfi-sibling");
  });

  it("disables highlight Delete while metadata is pending or mismatched and never sends ID-only remove_highlight", async () => {
    let resolveMeta!: (rows: unknown[]) => void;
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === "list_highlights") return Promise.resolve(sampleHighlights);
      if (cmd === "list_bookmarks") return Promise.resolve([]);
      if (cmd === "sync_get_highlight_states") {
        return new Promise((resolve) => {
          resolveMeta = resolve;
        });
      }
      if (cmd === "sync_get_entity_survivals") return Promise.resolve([]);
      return Promise.resolve(null);
    });

    await act(async () => {
      root.render(
        <BookmarksPanel
          bookId="book-1"
          bookTitle="Test Book"
          onRemoveHighlight={vi.fn()}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });

    const getDeleteBtn = () =>
      Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find((b) =>
        b.textContent?.includes("Delete"),
      )!;
    // Metadata still pending -> Delete MUST be disabled!
    expect(getDeleteBtn().disabled).toBe(true);

    // Metadata returns mismatched note ("Unseen remote note" vs displayed null) -> Delete stays disabled!
    await act(async () => {
      resolveMeta([
        {
          highlightId: "hl-1",
          bookId: "book-1",
          noteStateToken: "st1.mismatch",
          deleteStateToken: "dt1.mismatch",
          hasNoteConflict: false,
          noteVariants: [
            { value: "Unseen remote note", versionTokens: ["v1.r"], origin: "other_device" },
          ],
          allNoteVersionTokens: ["v1.r"],
          color: "purple",
          survival: null,
        },
      ]);
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(getDeleteBtn().disabled).toBe(true);
    await act(async () => {
      getDeleteBtn().click();
    });
    expect(mockInvoke).not.toHaveBeenCalledWith("remove_highlight", expect.anything());
  });

  it("keeps ordinary Delete unavailable during A/B -> A/C note conflict review while preserving explicit survival review", async () => {
    const syncListeners: Array<(e: { payload: unknown }) => void> = [];
    const platform = await import("../platform");
    vi.mocked(platform.listen).mockImplementation(async (event: string, cb: unknown) => {
      if (event === "sync:library-updated") {
        syncListeners.push(cb as (e: { payload: unknown }) => void);
      }
      return () => {};
    });

    const conflictedHl = {
      ...sampleHighlights[0],
      id: "hl-ab",
      note: "Note A",
    };
    let currentSyncState = {
      highlightId: "hl-ab",
      bookId: "book-1",
      noteStateToken: "st1.AB",
      deleteStateToken: "dt1.AB",
      hasNoteConflict: true,
      noteVariants: [
        { value: "Note A", versionTokens: ["v1.a"], origin: "this_device" },
        { value: "Note B", versionTokens: ["v1.b"], origin: "other_device" },
      ],
      allNoteVersionTokens: ["v1.a", "v1.b"],
      color: "purple",
      survival: null,
    };

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_highlights") return [conflictedHl];
      if (cmd === "list_bookmarks") return [];
      if (cmd === "sync_get_highlight_states") return [currentSyncState];
      if (cmd === "sync_get_entity_survivals") return [];
      return null;
    });

    await act(async () => {
      root.render(
        <BookmarksPanel
          bookId="book-1"
          bookTitle="Test Book"
          onRemoveHighlight={vi.fn()}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // While conflicting A/B variants are unreviewed, ordinary Delete MUST NOT be available!
    expect(
      Array.from(container.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("Delete"),
      ),
    ).toBeUndefined();

    // Open conflict review and type a draft
    const reviewBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Review"),
    )!;
    await act(async () => {
      reviewBtn.click();
    });
    const textarea = container.querySelector<HTMLTextAreaElement>("textarea")!;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set;
      setter?.call(textarea, "Draft combining A and B");
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    // Same peer updates B -> C (A/B -> A/C) while editor still displays A/B!
    currentSyncState = {
      ...currentSyncState,
      noteStateToken: "st1.AC",
      deleteStateToken: "dt1.AC",
      noteVariants: [
        { value: "Note A", versionTokens: ["v1.a"], origin: "this_device" },
        { value: "Note C from same writer", versionTokens: ["v1.c"], origin: "other_device" },
      ],
      allNoteVersionTokens: ["v1.a", "v1.c"],
    };
    await act(async () => {
      for (const cb of syncListeners) {
        cb({ payload: { highlightIds: ["hl-ab"] } });
      }
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // Editor keeps A/B displayed + stale banner + draft intact, AND ordinary Delete remains unavailable!
    expect(container.querySelector('[data-testid="note-conflict-stale-banner"]')).not.toBeNull();
    expect(container.querySelector<HTMLTextAreaElement>("textarea")?.value).toBe(
      "Draft combining A and B",
    );
    expect(
      Array.from(container.querySelectorAll("button")).find((b) => b.textContent === "Delete"),
    ).toBeUndefined();
    expect(mockInvoke).not.toHaveBeenCalledWith("remove_highlight", expect.anything());
  });
});
