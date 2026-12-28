/** @vitest-environment jsdom */

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

import fs from "node:fs";
import path from "node:path";
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../../i18n";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn<(cmd: string, args?: Record<string, unknown>) => Promise<unknown>>(),
  getAppVersion: vi.fn<() => Promise<string>>(),
  getPlatformInfo: vi.fn<() => Promise<{ platform: string; arch: string }>>(),
  setZoom: vi.fn<(zoom: number) => Promise<void>>(),
  setTitlebarZoom: vi.fn<(zoom: number) => Promise<void>>(),
  setWindowBackgroundColor: vi.fn<(color: string) => Promise<void>>(),
  openUrl: vi.fn<(url: string) => Promise<void>>(),
  openFileDialog: vi.fn<(opts?: unknown) => Promise<string | null>>(),
  settingsMap: {} as Record<string, string>,
  dictionaries: [] as Array<{
    id: string;
    name: string;
    format: string;
    sizeBytes: number;
    entryCount: number;
    enabled: boolean;
  }>,
}));

vi.mock("../../platform", () => ({
  invoke: (cmd: string, args?: Record<string, unknown>) =>
    args !== undefined ? mocks.invoke(cmd, args) : mocks.invoke(cmd),
  getAppVersion: () => mocks.getAppVersion(),
  getPlatformInfo: () => mocks.getPlatformInfo(),
  getOpenReaderCount: vi.fn().mockResolvedValue(0),
  setZoom: (z: number) => mocks.setZoom(z),
  setTitlebarZoom: (z: number) => mocks.setTitlebarZoom(z),
  setWindowBackgroundColor: (color: string) => mocks.setWindowBackgroundColor(color),
  openUrl: (url: string) => mocks.openUrl(url),
  openFileDialog: (opts?: unknown) => mocks.openFileDialog(opts),
  listen: () => Promise.resolve(() => {}),
  listenCurrentWindow: () => Promise.resolve(() => {}),
}));

vi.mock("../../contexts/UpdateContext", () => ({
  useUpdate: () => ({
    status: "idle",
    update: null,
    progress: 0,
    downloadedBytes: 0,
    totalBytes: 0,
    lastCheckedAt: null,
    skippedVersion: null,
    error: null,
    manualCheck: false,
    upToDateSeq: 0,
    checkForUpdate: vi.fn().mockResolvedValue(null),
    downloadAndInstall: vi.fn().mockResolvedValue(undefined),
    cancelDownload: vi.fn().mockResolvedValue(undefined),
    skipVersion: vi.fn().mockResolvedValue(undefined),
    restart: vi.fn().mockResolvedValue(undefined),
  }),
}));

import SettingsView from "./SettingsView";
import type { SettingsSection } from "./types";
import { resetThemeControllerForTests } from "../../lib/theme";

function Harness({
  initialSection = "general",
  onClose,
}: {
  initialSection?: SettingsSection;
  onClose: () => void;
}) {
  const [section, setSection] = useState<SettingsSection>(initialSection);
  return (
    <SettingsView
      section={section}
      onSelectSection={setSection}
      onClose={onClose}
    />
  );
}

describe("SettingsView and redesigned sections", () => {
  const storage = new Map<string, string>();
  let container: HTMLDivElement;
  let root: Root;

  const setOs = (os: "mac" | "win") => {
    Object.defineProperty(window.navigator, "userAgent", {
      value:
        os === "mac"
          ? "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)"
          : "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
      configurable: true,
    });
  };

  const flush = async () => {
    for (let i = 0; i < 4; i++) {
      await act(async () => {
        await Promise.resolve();
      });
    }
  };

  const renderView = async (initialSection: SettingsSection = "general", onClose = vi.fn()) => {
    await act(async () => {
      root.render(<Harness initialSection={initialSection} onClose={onClose} />);
    });
    await flush();
    return { onClose };
  };

  const clickTab = async (id: SettingsSection) => {
    const btn = container.querySelector<HTMLButtonElement>(`button[data-settings-tab="${id}"]`);
    await act(async () => {
      btn?.click();
    });
    await flush();
  };

  beforeEach(async () => {
    storage.clear();
    vi.stubGlobal("localStorage", {
      getItem: (k: string) => storage.get(k) ?? null,
      setItem: (k: string, v: string) => storage.set(k, v),
      clear: () => storage.clear(),
    });
    await i18n.changeLanguage("en");
    setOs("mac");
    mocks.settingsMap = {
      user_name: "Jason",
      language: "en",
      reader_theme: "original",
      font_family: "literata",
      font_size: "18",
      line_spacing: "1.6",
      char_spacing: "0",
      word_spacing: "0",
      margins: "40",
      auto_save: "true",
    };
    mocks.getAppVersion.mockReset().mockResolvedValue("2.0.0");
    mocks.getPlatformInfo.mockReset().mockResolvedValue({ platform: "darwin", arch: "arm64" });
    mocks.setZoom.mockReset().mockResolvedValue(undefined);
    mocks.setTitlebarZoom.mockReset().mockResolvedValue(undefined);
    mocks.setWindowBackgroundColor.mockReset().mockResolvedValue(undefined);
    resetThemeControllerForTests();
    document.documentElement.classList.remove("dawn", "dark");
    Object.defineProperty(window, "matchMedia", {
      writable: true,
      value: vi.fn(() => ({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      })),
    });
    mocks.openUrl.mockReset().mockResolvedValue(undefined);
    mocks.openFileDialog.mockReset().mockResolvedValue(null);
    mocks.dictionaries = [
      {
        id: "builtin",
        name: "Quill Built-in (EN / ZH)",
        format: "builtin",
        sizeBytes: 18_500_000,
        entryCount: 100_000,
        enabled: true,
      },
    ];
    mocks.invoke.mockReset().mockImplementation(async (cmd, args) => {
      if (cmd === "get_all_settings") return { ...mocks.settingsMap };
      if (cmd === "list_dictionaries") return [...mocks.dictionaries];
      if (cmd === "import_dictionary" && args) {
        const added = {
          id: "dict-imported-1",
          name: "Oxford Learner",
          format: "mdx",
          sizeBytes: 4_200_000,
          entryCount: 35_000,
          enabled: true,
        };
        mocks.dictionaries = [...mocks.dictionaries, added];
        return added;
      }
      if (cmd === "update_dictionaries_config" && args && Array.isArray(args.items)) {
        const byId = new Map(mocks.dictionaries.map((d) => [d.id, d]));
        mocks.dictionaries = (args.items as Array<{ id: string; enabled: boolean }>)
          .map((item) => {
            const cur = byId.get(item.id);
            return cur ? { ...cur, enabled: item.enabled } : null;
          })
          .filter((x): x is NonNullable<typeof x> => x !== null);
        return null;
      }
      if (cmd === "remove_dictionary" && args) {
        mocks.dictionaries = mocks.dictionaries.filter((d) => d.id !== args.id);
        return null;
      }
      if (cmd === "set_setting" && args) {
        mocks.settingsMap[String(args.key)] = String(args.value);
        return null;
      }
      if (cmd === "set_settings" && args && typeof args.entries === "object" && args.entries) {
        Object.assign(mocks.settingsMap, args.entries);
        return null;
      }
      if (cmd === "set_settings_bulk" && args && typeof args.settings === "object" && args.settings) {
        Object.assign(mocks.settingsMap, args.settings);
        return null;
      }
      if (cmd === "mcp_integration_status") {
        return { claude_code: true, codex: false, write_enabled: false, binary_path: "/usr/local/bin/quill-mcp" };
      }
      if (cmd === "mcp_config_snippet") {
        return '{"mcpServers":{"quill":{"command":"/Applications/Quill.app/Contents/Resources/quill-mcp"}}}';
      }
      if (cmd === "codex_status") {
        return {
          state: "not_signed_in",
          version: "0.170.0",
          min_version: "0.170.0",
          path: "/opt/homebrew/bin/codex",
          from_override: false,
          email: null,
          plan: null,
          error: null,
        };
      }
      if (cmd === "list_codex_models") {
        return { models: [] };
      }
      if (cmd === "list_api_models") {
        return { models: [] };
      }
      if (cmd === "check_ollama_status") {
        return { running: false, models: null };
      }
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
  });

  it("shows all 9 tabs in 4 groups on macOS and Windows, falls back legacy librarySync to general, and omits Reset All Data", async () => {
    await renderView();
    const expectedTabs = [
      "general",
      "appearance",
      "reading",
      "dictionary",
      "tools",
      "ai",
      "mcp",
      "updates",
      "about",
    ];
    const macTabs = Array.from(container.querySelectorAll("button[data-settings-tab]")).map((b) =>
      b.getAttribute("data-settings-tab"),
    );
    expect(macTabs).toEqual(expectedTabs);
    const navText = container.querySelector("aside")?.textContent ?? "";
    expect(navText).toContain("App");
    expect(navText).toContain("Tools");
    expect(navText).toContain("Integrations");
    expect(navText).toContain("System");
    expect(navText).toContain("Dictionary");
    expect(navText).toContain("Look Up & Translate");
    expect(navText).not.toContain("iCloud Sync");
    expect(container.textContent).not.toContain("Reset All Local Data");
    expect(container.textContent).toContain("Quill 2.0.0");

    await act(async () => {
      root.unmount();
    });
    root = createRoot(container);
    await renderView("librarySync" as SettingsSection);
    expect(container.querySelector("h2")?.textContent).toBe("General");

    await act(async () => {
      root.unmount();
    });
    setOs("win");
    root = createRoot(container);
    await renderView("librarySync" as SettingsSection);
    const winTabs = Array.from(container.querySelectorAll("button[data-settings-tab]")).map((b) =>
      b.getAttribute("data-settings-tab"),
    );
    expect(winTabs).toEqual(expectedTabs);
    expect(container.querySelector("h2")?.textContent).toBe("General");
  });

  it("manages Dictionary settings: import, reorder, toggle, remove, behavior switches, and Windows folder picker", async () => {
    await renderView("dictionary");

    expect(container.textContent).toContain("Quill Built-in (EN / ZH)");
    expect(container.textContent).toContain("Built-in");
    expect(container.textContent).toContain("CC-BY-SA 4.0");
    // Built-in dictionary has no remove button
    expect(container.querySelector('button[aria-label^="Remove "]')).toBeNull();

    // Import dictionary via file picker
    mocks.openFileDialog.mockResolvedValueOnce("/tmp/oxford.mdx");
    const importBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Import dictionary…"),
    )!;
    await act(async () => {
      importBtn.click();
    });
    await flush();

    expect(mocks.openFileDialog).toHaveBeenCalledWith(
      expect.objectContaining({
        allowDirectory: true,
        filters: [{ name: "Dictionaries", extensions: ["mdx", "ifo", "zip"] }],
      }),
    );
    expect(mocks.invoke).toHaveBeenCalledWith("import_dictionary", { path: "/tmp/oxford.mdx" });
    expect(container.textContent).toContain("Oxford Learner");

    // Reorder Oxford above Built-in via Move up button
    const moveUpBtn = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Move Oxford Learner up"]',
    )!;
    await act(async () => {
      moveUpBtn.click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("update_dictionaries_config", {
      items: [
        { id: "dict-imported-1", enabled: true },
        { id: "builtin", enabled: true },
      ],
    });
    const orderedRows = Array.from(container.querySelectorAll("[data-dictionary-row]")).map((el) =>
      el.getAttribute("data-dictionary-row"),
    );
    expect(orderedRows).toEqual(["dict-imported-1", "builtin"]);

    // Toggle lookup behavior switches
    const lemmatizeSwitch = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Match inflected English forms"]',
    )!;
    const showAllSwitch = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Show all matching dictionaries"]',
    )!;
    await act(async () => {
      lemmatizeSwitch.click();
      showAllSwitch.click();
    });
    await flush();
    expect(mocks.settingsMap.dictionary_lemmatize).toBe("false");
    expect(mocks.settingsMap.dictionary_show_all_matches).toBe("false");

    // Remove imported dictionary
    const removeBtn = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Remove Oxford Learner"]',
    )!;
    await act(async () => {
      removeBtn.click();
    });
    await flush();
    expect(mocks.invoke).toHaveBeenCalledWith("remove_dictionary", { id: "dict-imported-1" });
    expect(container.querySelector('[data-dictionary-row="dict-imported-1"]')).toBeNull();

    // Windows exposes dedicated Import folder… button calling directoryOnly: true
    await act(async () => {
      root.unmount();
    });
    setOs("win");
    root = createRoot(container);
    await renderView("dictionary");
    mocks.openFileDialog.mockResolvedValueOnce("C:\\dicts\\stardict-folder");
    const folderBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Import folder…"),
    )!;
    await act(async () => {
      folderBtn.click();
    });
    await flush();
    expect(mocks.openFileDialog).toHaveBeenCalledWith({ directoryOnly: true });
    expect(mocks.invoke).toHaveBeenCalledWith("import_dictionary", {
      path: "C:\\dicts\\stardict-folder",
    });
  });

  it("saves Display name inline edit, ignores Esc while closing Select or inline input, then closes on outer Esc", async () => {
    const onClose = vi.fn();
    await renderView("general", onClose);

    expect(container.textContent).toContain("Jason");

    // Edit Display name -> Esc cancels inline edit WITHOUT calling onClose
    const editBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Edit",
    );
    await act(async () => {
      editBtn?.click();
    });
    const input = container.querySelector<HTMLInputElement>('input[aria-label="Display name"]');
    expect(input?.value).toBe("Jason");

    await act(async () => {
      input?.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(container.querySelector('input[aria-label="Display name"]')).toBeNull();
    expect(onClose).not.toHaveBeenCalled();

    // Edit again -> Save persists user_name
    const editBtn2 = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Edit",
    );
    await act(async () => {
      editBtn2?.click();
    });
    const input2 = container.querySelector<HTMLInputElement>('input[aria-label="Display name"]')!;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => {
      setter.call(input2, "Alice");
      input2.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const saveBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Save",
    );
    await act(async () => {
      saveBtn?.click();
    });
    await flush();
    expect(mocks.settingsMap.user_name).toBe("Alice");
    expect(container.textContent).toContain("Alice");

    // Open language Select -> Esc closes listbox only, second Esc calls onClose
    const selectTrigger = container.querySelector<HTMLButtonElement>('button[aria-haspopup="listbox"]');
    await act(async () => {
      selectTrigger?.click();
    });
    expect(document.querySelector('[role="listbox"]')).not.toBeNull();
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(document.querySelector('[role="listbox"]')).toBeNull();
    expect(onClose).not.toHaveBeenCalled();

    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("renders Appearance with System, Light, and Dark cards enabled and switches live with a single native update", async () => {
    await renderView("appearance");

    const systemCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="system"]');
    const lightCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="light"]');
    const darkCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="dark"]');
    expect(systemCard?.disabled).toBe(false);
    expect(lightCard?.disabled).toBe(false);
    expect(darkCard?.disabled).toBe(false);
    expect(systemCard?.getAttribute("aria-pressed")).toBe("true");
    expect(lightCard?.getAttribute("aria-pressed")).toBe("false");
    expect(darkCard?.getAttribute("aria-pressed")).toBe("false");

    mocks.setWindowBackgroundColor.mockClear();
    await act(async () => {
      darkCard?.click();
    });
    await flush();
    expect(darkCard?.getAttribute("aria-pressed")).toBe("true");
    expect(systemCard?.getAttribute("aria-pressed")).toBe("false");
    expect(mocks.settingsMap.theme).toBe("dark");
    expect(storage.get("quill-theme")).toBe("dark");
    expect(document.documentElement.classList.contains("dawn")).toBe(true);
    expect(document.documentElement.classList.contains("dark")).toBe(true);
    expect(mocks.setWindowBackgroundColor).toHaveBeenCalledTimes(1);
    expect(mocks.setWindowBackgroundColor).toHaveBeenCalledWith("#0D0C0B");

    mocks.setWindowBackgroundColor.mockClear();
    await act(async () => {
      lightCard?.click();
    });
    await flush();
    expect(lightCard?.getAttribute("aria-pressed")).toBe("true");
    expect(darkCard?.getAttribute("aria-pressed")).toBe("false");
    expect(mocks.settingsMap.theme).toBe("light");
    expect(storage.get("quill-theme")).toBe("light");
    expect(document.documentElement.classList.contains("dark")).toBe(false);
    expect(mocks.setWindowBackgroundColor).toHaveBeenCalledTimes(1);
    expect(mocks.setWindowBackgroundColor).toHaveBeenCalledWith("#EEEBF8");

    const zoomInBtn = container.querySelector<HTMLButtonElement>('button[aria-label="Zoom in"]');
    await act(async () => {
      zoomInBtn?.click();
    });
    expect(mocks.setZoom).toHaveBeenCalled();
  });

  it("restores committed theme, DOM, cache, and native background and shows an alert when saving theme fails", async () => {
    mocks.settingsMap.theme = "light";
    await renderView("appearance");

    const lightCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="light"]');
    const darkCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="dark"]');
    expect(lightCard?.getAttribute("aria-pressed")).toBe("true");

    mocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "set_setting" && args?.key === "theme") {
        throw new Error("DB locked");
      }
      return { ...mocks.settingsMap };
    });

    await act(async () => {
      darkCard?.click();
    });
    await flush();

    expect(lightCard?.getAttribute("aria-pressed")).toBe("true");
    expect(darkCard?.getAttribute("aria-pressed")).toBe("false");
    expect(mocks.settingsMap.theme).toBe("light");
    expect(storage.get("quill-theme")).toBe("light");
    expect(document.documentElement.classList.contains("dark")).toBe(false);
    expect(mocks.setWindowBackgroundColor).toHaveBeenLastCalledWith("#EEEBF8");
    expect(container.querySelector('[role="alert"]')?.textContent).toContain(
      "Could not save theme preference",
    );
  });

  it("serializes rapid successive theme selections so slow earlier saves cannot overwrite newer selections", async () => {
    mocks.settingsMap.theme = "light";
    await renderView("appearance");

    const systemCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="system"]');
    const darkCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="dark"]');

    let resolveFirstSave!: () => void;
    const savedValues: string[] = [];
    mocks.invoke.mockImplementation((cmd, args) => {
      if (cmd === "set_setting" && args?.key === "theme") {
        const value = String(args.value);
        savedValues.push(value);
        if (savedValues.length === 1) {
          return new Promise<null>((resolve) => {
            resolveFirstSave = () => {
              mocks.settingsMap.theme = value;
              resolve(null);
            };
          });
        }
        mocks.settingsMap.theme = value;
        return Promise.resolve(null);
      }
      return Promise.resolve({ ...mocks.settingsMap });
    });

    await act(async () => {
      darkCard?.click();
      systemCard?.click();
    });
    await flush();

    // Second write must wait behind the first in-flight save.
    expect(savedValues).toEqual(["dark"]);
    expect(systemCard?.getAttribute("aria-pressed")).toBe("true");

    await act(async () => {
      resolveFirstSave();
    });
    await flush();

    expect(savedValues).toEqual(["dark", "system"]);
    expect(mocks.settingsMap.theme).toBe("system");
    expect(storage.get("quill-theme")).toBe("system");
    expect(systemCard?.getAttribute("aria-pressed")).toBe("true");
    expect(document.documentElement.classList.contains("dark")).toBe(false);
    expect(mocks.setWindowBackgroundColor).toHaveBeenLastCalledWith("#EEEBF8");
  });

  it("preserves pending theme write across tab switches and ignores rejected earlier save when superseded", async () => {
    Object.defineProperty(window, "matchMedia", {
      writable: true,
      value: vi.fn(() => ({
        matches: true,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      })),
    });
    mocks.settingsMap.theme = "light";
    await renderView("appearance");

    // Verify Light and System previews pin their light side to Dawn preview tokens rather than live palette variables.
    const lightPreview = container.querySelector<HTMLDivElement>('button[data-theme-card="light"] > div');
    const systemPreview = container.querySelector<HTMLDivElement>('button[data-theme-card="system"] > div');
    expect(lightPreview?.getAttribute("style")).toContain("--color-preview-light-start");
    expect(lightPreview?.getAttribute("style")).toContain("--color-preview-light-end");
    expect(lightPreview?.getAttribute("style")).not.toContain("--color-bg-start");
    expect(lightPreview?.getAttribute("style")).not.toContain("--color-bg-glow-peach");
    expect(systemPreview?.getAttribute("style")).toContain("--color-preview-light-start");
    expect(systemPreview?.getAttribute("style")).toContain("--color-preview-light-end");
    expect(lightPreview?.querySelector(".bg-preview-light-accent")).not.toBeNull();
    expect(lightPreview?.querySelector(".bg-accent")).toBeNull();
    expect(systemPreview?.querySelector(".bg-preview-light-accent")).not.toBeNull();
    expect(systemPreview?.querySelector(".bg-accent")).toBeNull();

    // Verify .dawn.dark does not override the pinned Dawn preview tokens.
    const indexCss = fs.readFileSync(path.resolve(__dirname, "../../index.css"), "utf8");
    expect(indexCss).toContain("--color-preview-light-start: #eeebf8;");
    expect(indexCss).toContain("--color-preview-light-end: #f7f5f3;");
    expect(indexCss).toContain("--color-preview-light-accent: #6f63d2;");
    const darkBlockStart = indexCss.indexOf(".dawn.dark {");
    const darkBlockEnd = indexCss.indexOf("\n}", darkBlockStart);
    const darkBlock = indexCss.slice(darkBlockStart, darkBlockEnd);
    expect(darkBlock).not.toContain("--color-preview-light-");

    let rejectFirstSave!: (reason: unknown) => void;
    const savedCalls: string[] = [];
    mocks.invoke.mockImplementation((cmd, args) => {
      if (cmd === "set_setting" && args?.key === "theme") {
        const value = String(args.value);
        savedCalls.push(value);
        if (savedCalls.length === 1) {
          return new Promise<null>((_resolve, reject) => {
            rejectFirstSave = reject;
          });
        }
        mocks.settingsMap.theme = value;
        return Promise.resolve(null);
      }
      return Promise.resolve({ ...mocks.settingsMap });
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[data-theme-card="dark"]')?.click();
    });

    // Navigate away to General and back to Appearance while Dark save is still pending.
    await clickTab("general");
    await clickTab("appearance");

    const remountedDarkCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="dark"]');
    const remountedSystemCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="system"]');
    expect(remountedDarkCard?.getAttribute("aria-pressed")).toBe("true");

    mocks.setWindowBackgroundColor.mockClear();
    await act(async () => {
      remountedSystemCard?.click();
    });
    await flush();

    // System write is still queued behind the pending Dark write; OS is Dark so window stays Dark.
    expect(savedCalls).toEqual(["dark"]);
    expect(remountedSystemCard?.getAttribute("aria-pressed")).toBe("true");
    expect(document.documentElement.classList.contains("dark")).toBe(true);
    expect(mocks.setWindowBackgroundColor).toHaveBeenLastCalledWith("#0D0C0B");

    // Rejecting the obsolete Dark write must NOT revert System or report an error or send #EEEBF8.
    mocks.setWindowBackgroundColor.mockClear();
    await act(async () => {
      rejectFirstSave(new Error("transient db error"));
    });
    await flush();

    expect(savedCalls).toEqual(["dark", "system"]);
    expect(container.querySelector('[role="alert"]')).toBeNull();
    expect(remountedSystemCard?.getAttribute("aria-pressed")).toBe("true");
    expect(mocks.settingsMap.theme).toBe("system");
    expect(storage.get("quill-theme")).toBe("system");
    expect(document.documentElement.classList.contains("dark")).toBe(true);
    expect(mocks.setWindowBackgroundColor).not.toHaveBeenCalled();
  });

  it("keeps dark card and rollback state authoritative when Settings unmounts and reopens during a deferred save", async () => {
    mocks.settingsMap.theme = "light";
    await renderView("appearance");

    let resolveDarkSave!: () => void;
    mocks.invoke.mockImplementation((cmd, args) => {
      if (cmd === "get_all_settings") return Promise.resolve({ ...mocks.settingsMap });
      if (cmd === "set_setting" && args?.key === "theme") {
        const value = String(args.value);
        if (value === "dark") {
          return new Promise<null>((resolve) => {
            resolveDarkSave = () => {
              mocks.settingsMap.theme = value;
              resolve(null);
            };
          });
        }
        mocks.settingsMap.theme = value;
        return Promise.resolve(null);
      }
      return Promise.resolve(null);
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[data-theme-card="dark"]')?.click();
    });

    // Unmount Settings completely before Dark finishes persisting, then reopen on General
    // (the fresh SettingsView snapshot still reads SQLite Light).
    await act(async () => {
      root.render(null);
    });
    await renderView("general");

    // Original deferred Dark save now settles.
    await act(async () => {
      resolveDarkSave();
    });
    await flush();

    // Opening Appearance must reflect committed Dark rather than the stale reopened snapshot,
    // and clicking Light must persist cleanly instead of being treated as a no-op.
    await clickTab("appearance");

    const lightCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="light"]');
    const darkCard = container.querySelector<HTMLButtonElement>('button[data-theme-card="dark"]');
    expect(mocks.settingsMap.theme).toBe("dark");
    expect(storage.get("quill-theme")).toBe("dark");
    expect(document.documentElement.classList.contains("dark")).toBe(true);
    expect(darkCard?.getAttribute("aria-pressed")).toBe("true");
    expect(lightCard?.getAttribute("aria-pressed")).toBe("false");

    await act(async () => {
      lightCard?.click();
    });
    await flush();

    expect(mocks.settingsMap.theme).toBe("light");
    expect(storage.get("quill-theme")).toBe("light");
    expect(document.documentElement.classList.contains("dark")).toBe(false);
    expect(lightCard?.getAttribute("aria-pressed")).toBe("true");
    expect(mocks.setWindowBackgroundColor).toHaveBeenLastCalledWith("#EEEBF8");
  });

  it("renders Reading with 4 themes, Literata font, steppers, and nearest margin preset without mutating stored value", async () => {
    await renderView("reading");

    // 4 theme swatches
    expect(container.textContent).toContain("Original");
    expect(container.textContent).toContain("Sepia");
    expect(container.textContent).toContain("Gray");
    expect(container.textContent).toContain("Dark");

    const decSizeBtn = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Decrease font size"]',
    );
    expect(decSizeBtn).toBeDefined();

    // Font Select includes Literata
    const fontSelect = container.querySelector<HTMLButtonElement>('button[aria-haspopup="listbox"]');
    expect(fontSelect?.textContent).toContain("Literata");

    // Stored margins=40 maps nearest preset Normal without auto-saving "60"
    const normalBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
      (el) => el.textContent === "Normal",
    );
    expect(normalBtn?.getAttribute("aria-pressed")).toBe("true");
    expect(mocks.settingsMap.margins).toBe("40");

    // Clicking Wide writes "120"; word spacing Stepper persists word_spacing
    const wideBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
      (el) => el.textContent === "Wide",
    );
    await act(async () => {
      wideBtn?.click();
    });
    expect(mocks.settingsMap.margins).toBe("120");

    const incWordBtn = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Increase word spacing"]',
    );
    await act(async () => {
      incWordBtn?.click();
    });
    expect(mocks.settingsMap.word_spacing).toBe("1");

    // Adapt PDF page colors switch defaults ON with cYCoi scoped sizing/fill and persists pdf_adapt_page_colors
    const adaptPdfSwitch = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Adapt PDF page colors"]',
    )!;
    const autoSaveSwitch = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Auto-save progress"]',
    )!;
    expect(adaptPdfSwitch).not.toBeNull();
    expect(adaptPdfSwitch.getAttribute("aria-checked")).toBe("true");
    expect(adaptPdfSwitch.className).toContain("w-[36px] h-[20px] p-[2px]");
    expect(autoSaveSwitch.className).toContain("w-[38px] h-[22px] p-[3px]");
    const adaptPdfRow = adaptPdfSwitch.closest(".bg-surface-tint\\/40");
    expect(adaptPdfRow?.className).toContain("!px-[18px]");
    expect(adaptPdfRow?.innerHTML).toContain("text-[13.5px]");
    expect(adaptPdfRow?.innerHTML).toContain("text-[11.5px]");
    expect(container.textContent).toContain(
      "Apply Sepia, Gray, and Dark to PDF pages while keeping images natural",
    );

    await act(async () => {
      adaptPdfSwitch.click();
    });
    await flush();
    expect(adaptPdfSwitch.getAttribute("aria-checked")).toBe("false");
    expect(mocks.settingsMap.pdf_adapt_page_colors).toBe("false");

    await act(async () => {
      adaptPdfSwitch.click();
    });
    await flush();
    expect(adaptPdfSwitch.getAttribute("aria-checked")).toBe("true");
    expect(mocks.settingsMap.pdf_adapt_page_colors).toBe("true");

    // Verify Chinese labels render cleanly
    await act(async () => {
      await i18n.changeLanguage("zh");
    });
    expect(container.textContent).toContain("适配 PDF 页面颜色");
    expect(container.textContent).toContain(
      "在护眼、浅灰和深色模式下自动适配 PDF 页面，同时保留图片原色",
    );
  });

  it("renders redesigned AI Assistant without header Save button, plus Tools, MCP, and About", async () => {
    await renderView("ai");
    const headerSaveBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "Save",
    );
    expect(headerSaveBtn).toBeUndefined();
    expect(container.textContent).toContain("Sign in with ChatGPT");

    await clickTab("tools");
    expect(container.textContent).toContain("Look Up & Explain");
    expect(container.textContent).toContain("Response language");
    expect(container.textContent).not.toContain("Explain language");
    const briefToggle = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Brief translation"]',
    );
    await act(async () => {
      briefToggle?.click();
    });
    expect(mocks.settingsMap.show_translation).toBe("true");

    await clickTab("mcp");
    expect(container.textContent).toContain("~/.claude.json");
    expect(container.textContent).toContain("~/.codex/config.toml");

    await clickTab("about");
    expect(container.textContent).toContain("macOS · arm64");
    expect(container.textContent).toContain("Trace your thoughts as you read");
    expect(container.textContent).toContain("CC-BY-SA 4.0");

    const revealBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Reveal in Finder"),
    );
    await act(async () => {
      revealBtn?.click();
    });
    expect(mocks.invoke).toHaveBeenCalledWith("reveal_logs");

    const ghBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("GitHub"),
    );
    await act(async () => {
      ghBtn?.click();
    });
    expect(mocks.openUrl).toHaveBeenCalledWith("https://github.com/yicheng47/quill");
  });

  it("clears the saved API key on AI-pane unmount cross-origin Base URL edit and never passes cached key on remount", async () => {
    mocks.settingsMap = {
      ...mocks.settingsMap,
      ai_auth_mode: "api_key",
      ai_provider: "openai",
      ai_base_url: "https://api.openai.com/v1",
      ai_api_key: "sk-origin-a",
      ai_model: "gpt-4o",
    };

    await renderView("ai");

    const baseUrlInput = container.querySelector<HTMLInputElement>('input[aria-label="Base URL"]')!;
    const apiKeyInput = container.querySelector<HTMLInputElement>('input[aria-label="API key"]')!;
    expect(baseUrlInput.value).toBe("https://api.openai.com/v1");
    expect(apiKeyInput.value).toBe("sk-origin-a");

    // Edit Base URL to a different origin WITHOUT blurring, then immediately switch away
    // from the AI tab so AiSettings flushes via its unmount cleanup through real useSettings.
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    mocks.invoke.mockClear();
    await act(async () => {
      setter.call(baseUrlInput, "https://evil.example/v1");
      baseUrlInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await clickTab("general");

    expect(mocks.settingsMap.ai_base_url).toBe("https://evil.example/v1");
    expect(mocks.settingsMap.ai_api_key).toBe("");

    // Remount the AI tab: parent useSettings must reflect the cleared key and never pass
    // an explicit apiKey to list_api_models.
    mocks.invoke.mockClear();
    await clickTab("ai");

    const remountedBaseUrl = container.querySelector<HTMLInputElement>('input[aria-label="Base URL"]')!;
    const remountedApiKey = container.querySelector<HTMLInputElement>('input[aria-label="API key"]')!;
    expect(remountedBaseUrl.value).toBe("https://evil.example/v1");
    expect(remountedApiKey.value).toBe("");

    const listCalls = mocks.invoke.mock.calls.filter(([cmd]) => cmd === "list_api_models");
    expect(listCalls).toHaveLength(0);

    // Even for an optional-key Custom provider where automatic listing runs on remount,
    // automatic list_api_models must omit apiKey so Rust's origin-bound store governs.
    mocks.settingsMap = {
      ...mocks.settingsMap,
      ai_auth_mode: "api_key",
      ai_provider: "custom",
      ai_base_url: "https://origin-a.example/v1",
      ai_api_key: "sk-custom-a",
      ai_model: "local-m",
    };
    await act(async () => {
      root.unmount();
    });
    root = createRoot(container);
    await renderView("ai");

    const customUrlInput = container.querySelector<HTMLInputElement>('input[aria-label="Base URL"]')!;
    mocks.invoke.mockClear();
    await act(async () => {
      setter.call(customUrlInput, "https://origin-b.example/v1");
      customUrlInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await clickTab("general");
    await clickTab("ai");

    expect(mocks.settingsMap.ai_api_key).toBe("");
    const customListCalls = mocks.invoke.mock.calls.filter(([cmd]) => cmd === "list_api_models");
    expect(customListCalls.length).toBeGreaterThanOrEqual(1);
    for (const [, args] of customListCalls) {
      expect(args).toEqual({
        provider: "custom",
        baseUrl: "https://origin-b.example/v1",
      });
      expect(args).not.toHaveProperty("apiKey");
    }
  });

  it("holds a Custom API key entered before Base URL across typing debounce and passive unmount until explicit blur/Enter", async () => {
    vi.useFakeTimers();
    try {
      mocks.settingsMap = {
        ...mocks.settingsMap,
        ai_auth_mode: "api_key",
        ai_provider: "custom",
        ai_base_url: "",
        ai_model: "",
      };

      const baseImpl = mocks.invoke.getMockImplementation()!;
      mocks.invoke.mockImplementation(async (cmd, args) => {
        if (cmd === "set_setting" && args?.key === "ai_api_key" && String(args.value).trim()) {
          if (!mocks.settingsMap.ai_base_url?.startsWith("http")) {
            throw new Error("Cannot save an API key without a valid HTTP(S) base URL");
          }
        }
        if (cmd === "set_settings_bulk" && args && typeof args.settings === "object" && args.settings) {
          const s = args.settings as Record<string, string>;
          const nextUrl = s.ai_base_url ?? mocks.settingsMap.ai_base_url ?? "";
          if (s.ai_api_key?.trim() && !nextUrl.startsWith("http")) {
            throw new Error("Cannot save an API key without a valid HTTP(S) base URL");
          }
        }
        return baseImpl(cmd, args);
      });

      await renderView("ai");

      const baseUrlInput = container.querySelector<HTMLInputElement>('input[aria-label="Base URL"]')!;
      const apiKeyInput = container.querySelector<HTMLInputElement>('input[aria-label="API key"]')!;
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;

      // 1) User enters API key first while Base URL is blank and blurs -> held locally without saving.
      mocks.invoke.mockClear();
      await act(async () => {
        setter.call(apiKeyInput, "sk-custom-first");
        apiKeyInput.dispatchEvent(new Event("input", { bubbles: true }));
        apiKeyInput.focus();
        apiKeyInput.blur();
      });
      await flush();

      expect(apiKeyInput.value).toBe("sk-custom-first");
      expect(mocks.settingsMap.ai_api_key).toBeUndefined();
      expect(mocks.invoke.mock.calls.some(([cmd]) => cmd === "set_setting" || cmd === "set_settings_bulk")).toBe(false);

      // 2) Focus Base URL, pause past 450ms debounce at an intermediate valid port -> must NOT save or list!
      await act(async () => {
        baseUrlInput.focus();
        setter.call(baseUrlInput, "http://localhost:1143");
        baseUrlInput.dispatchEvent(new Event("input", { bubbles: true }));
      });
      await act(async () => {
        vi.advanceTimersByTime(1000);
      });
      await flush();

      expect(mocks.settingsMap.ai_api_key).toBeUndefined();
      expect(mocks.settingsMap.ai_base_url).toBe("");
      expect(mocks.invoke.mock.calls.some(([cmd]) => cmd === "set_setting" || cmd === "set_settings_bulk")).toBe(false);
      expect(mocks.invoke.mock.calls.some(([cmd]) => cmd === "list_api_models")).toBe(false);

      // 3) Finish the port/path and blur -> first key-bearing save and first listing belong to completed URL.
      await act(async () => {
        setter.call(baseUrlInput, "http://localhost:11434/v1");
        baseUrlInput.dispatchEvent(new Event("input", { bubbles: true }));
        baseUrlInput.blur();
      });
      await flush();

      const keySaves = mocks.invoke.mock.calls.filter(
        ([cmd, args]) =>
          (cmd === "set_settings_bulk" && Boolean((args?.settings as Record<string, string> | undefined)?.ai_api_key)) ||
          (cmd === "set_setting" && args?.key === "ai_api_key"),
      );
      expect(keySaves).toHaveLength(1);
      expect(keySaves[0]).toEqual([
        "set_settings_bulk",
        expect.objectContaining({
          settings: expect.objectContaining({
            ai_provider: "custom",
            ai_base_url: "http://localhost:11434/v1",
            ai_api_key: "sk-custom-first",
          }),
        }),
      ]);
      const listCalls = mocks.invoke.mock.calls.filter(([cmd]) => cmd === "list_api_models");
      expect(listCalls).toEqual([
        [
          "list_api_models",
          {
            provider: "custom",
            baseUrl: "http://localhost:11434/v1",
          },
        ],
      ]);

      // 4) Switching away and back preserves both the URL and the committed key.
      await clickTab("general");
      await clickTab("ai");
      expect(container.querySelector<HTMLInputElement>('input[aria-label="Base URL"]')?.value).toBe(
        "http://localhost:11434/v1",
      );
      expect(container.querySelector<HTMLInputElement>('input[aria-label="API key"]')?.value).toBe(
        "sk-custom-first",
      );

      // 5) Passive unmount while editing an intermediate URL with a waiting draft key must NEVER promote it.
      mocks.settingsMap = {
        ...mocks.settingsMap,
        ai_auth_mode: "api_key",
        ai_provider: "custom",
        ai_base_url: "",
        ai_model: "",
      };
      delete mocks.settingsMap.ai_api_key;
      await act(async () => {
        root.unmount();
      });
      root = createRoot(container);
      await renderView("ai");

      const freshUrl = container.querySelector<HTMLInputElement>('input[aria-label="Base URL"]')!;
      const freshKey = container.querySelector<HTMLInputElement>('input[aria-label="API key"]')!;
      mocks.invoke.mockClear();
      await act(async () => {
        setter.call(freshKey, "sk-never-promote");
        freshKey.dispatchEvent(new Event("input", { bubbles: true }));
        freshKey.focus();
        freshKey.blur();
      });
      await flush();
      await act(async () => {
        setter.call(freshUrl, "http://localhost:808");
        freshUrl.dispatchEvent(new Event("input", { bubbles: true }));
      });
      // Unmount passively without blurring Base URL.
      await clickTab("general");

      expect(mocks.settingsMap.ai_api_key).toBeUndefined();
      expect(mocks.settingsMap.ai_base_url).toBe("");
      expect(mocks.invoke.mock.calls.some(([cmd]) => cmd === "list_api_models")).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  it("shows Library Sync first under Integrations when backend enables controls and keeps outer Escape suppressed for inner dialogs", async () => {
    const baseImpl = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "library_sync_get_status") {
        return {
          platformSupported: true,
          controlsEnabled: true,
          disabledReason: null,
          state: "up_to_date",
          connectedLibrary: {
            libraryId: "lib-aabbcc",
            displayCode: "AABBCC",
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
          disclosureId: "quill.sync.provider_managed.no_quill_e2ee.v1",
        };
      }
      return baseImpl(cmd, args);
    });

    const onClose = vi.fn();
    await renderView("librarySync", onClose);

    const tabs = Array.from(container.querySelectorAll("button[data-settings-tab]")).map((b) =>
      b.getAttribute("data-settings-tab"),
    );
    expect(tabs).toEqual([
      "general",
      "appearance",
      "reading",
      "dictionary",
      "tools",
      "librarySync",
      "ai",
      "mcp",
      "updates",
      "about",
    ]);
    expect(container.querySelector("h2")?.textContent).toBe("Library Sync");
    expect(container.textContent).toContain("Up to date");

    // Open Disconnect dialog -> Escape closes ONLY the inner dialog and NOT SettingsView!
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="library-sync-disconnect-open-btn"]')!
        .click();
    });
    await flush();
    expect(
      document.body.querySelector('[data-testid="library-sync-disconnect-dialog"]'),
    ).not.toBeNull();

    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    await flush();
    expect(
      document.body.querySelector('[data-testid="library-sync-disconnect-dialog"]'),
    ).toBeNull();
    expect(onClose).not.toHaveBeenCalled();

    // Second Escape now closes SettingsView cleanly.
    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
