export type SettingsSection =
  | "general"
  | "appearance"
  | "reading"
  | "dictionary"
  | "tools"
  | "librarySync"
  | "ai"
  | "mcp"
  | "updates"
  | "about";

export interface SettingsProps {
  settings: Record<string, string>;
  loading: boolean;
  save: (key: string, value: string) => Promise<void>;
  saveBulk: (entries: Record<string, string>) => Promise<void>;
  showSavedToast: (msg?: string) => void;
}

export function normalizeSettingsSection(
  section?: string,
  options?: { librarySyncEnabled?: boolean },
): SettingsSection {
  if (section === "lookup" || section === "translation" || section === "tools") {
    return "tools";
  }
  if (section === "librarySync") {
    return options?.librarySyncEnabled ? "librarySync" : "general";
  }
  if (
    section === "general" ||
    section === "appearance" ||
    section === "reading" ||
    section === "dictionary" ||
    section === "tools" ||
    section === "ai" ||
    section === "mcp" ||
    section === "updates" ||
    section === "about"
  ) {
    return section;
  }
  return "general";
}
