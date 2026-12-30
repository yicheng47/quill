# Quill — Architecture

> The architecture doc defines *how* Quill works — the runtime picture, domain model, storage layout, AI integration, and the design decisions behind each. For feature specs and roadmap, see [`../features/`](../features/) and [`../roadmap/`](../roadmap/).

## 1. Overview

Quill is a local-first AI-powered ebook reader. It reads EPUBs and PDFs, provides AI-assisted lookup/chat/translation, and stores all library data locally in SQLite and on-disk book files. The desktop app pairs an Electron 45 shell (main/preload/renderer) with a shared Rust core loaded through the `quill-node` N-API addon (`crates/quill-core` + `crates/quill-node`), React 19 + TypeScript UI, and SQLite (WAL mode) for persistent state.

### 1.1 Runtime picture

```
┌──────────────────────────────────────────────────────────────────────────────┐
│ Electron main process + React renderer (Quill desktop app)                   │
│                                                                              │
│  ┌───────────────────────────────────────────────────────────────────────┐   │
│  │ React renderer (src/ + src/platform/electron.ts)                      │   │
│  │                                                                       │   │
│  │  Home ── BookGrid / BookList (cursor-paginated)                       │   │
│  │  Reader ── Foliate.js (EPUB) / PDF.js (PDF)                           │   │
│  │  Settings View (9 tabs)                                               │   │
│  │  Popovers: LookupPopover, TranslationPopover, HighlightToolbar        │   │
│  │  Side panels: AI chat, bookmarks, highlights, vocab                   │   │
│  └────────────────────────────────┬──────────────────────────────────────┘   │
│                                   │ preload contextBridge + Electron IPC     │
│                                   ▼                                          │
│  ┌───────────────────────────────────────────────────────────────────────┐   │
│  │ Electron main (electron/main/) + quill-node (N-API) → quill-core      │   │
│  │                                                                       │   │
│  │  QuillUpdaterService (electron-updater)  |  protocols (quill-app/file)│   │
│  │                                                                       │   │
│  │  ┌──────────────────────────────┐  ┌───────────────────────────────┐  │   │
│  │  │ commands/                    │  │ ai/                           │  │   │
│  │  │  books, bookmarks, chats,    │  │  anthropic, openai_compat,    │  │   │
│  │  │  collections, vocab,         │  │  codex                        │  │   │
│  │  │  translation, settings,      │  └──────────────┬────────────────┘  │   │
│  │  │  dictionary, ai, mcp, app    │                 │                   │   │
│  │  └──────────────┬───────────────┘                 │                   │   │
│  └─────────────────┼─────────────────────────────────┼───────────────────┘   │
│                    │                                 │                       │
│                    ▼                                 ▼                       │
│     ┌─────────────────────────────┐      ┌──────────────────────────┐        │
│     │ Local app_data_dir          │      │ AI provider API / Codex  │        │
│     │  quill.db (SQLite WAL 018)  │      │  (OpenAI, Anthropic,     │        │
│     │  secrets.db (credentials)   │      │   Ollama, custom, Codex) │        │
│     │  device.json                │      └──────────────────────────┘        │
│     │  .sync-install-token        │                                          │
│     │  books/ (EPUB/PDF)          │                                          │
│     │  covers/ (legacy covers)    │                                          │
│     └─────────────────────────────┘                                          │
└──────────────────────────────────────────────────────────────────────────────┘

Separate process (standalone binary in Contents/Resources/quill-mcp):
┌──────────────────────────┐
│ quill-mcp mcp            │  stdio binary built on quill-core,
│  (MCP server for Claude  │  sharing WAL SQLite with the desktop app.
│   Code, Codex, etc.)     │  .mcp-notify sentinel for write-back.
└──────────────────────────┘
```

**Two primary runtime subsystems.** The commands layer (`quill-core::dispatch`) handles typed command dispatch from Electron main — each command runs plain SQLite queries or transactions (`Db::with_tx`) and returns. The AI layer streams LLM responses over per-request IPC event channels forwarded through `ShellHost` callbacks.

**The invariant this picture encodes.** `quill.db` is the single source of truth for the running app. Everything reads and writes directly against the local SQLite database and local `books/` directory under `app_data_dir`.

## 2. Tech stack

| Layer | Choice | Why |
|---|---|---|
| Desktop shell | **Electron 45** (`electron-vite`, `electron-builder`) | Cross-platform desktop shell; ships signed/notarized macOS `.dmg` + `.zip` (`arm64`/`x64`) and Windows `x64` NSIS installer. |
| Native bridge | **`quill-node`** (`napi` 3) | In-process N-API `.node` addon exposing async command dispatch, media root authorization, and event streaming from Rust into Electron main. |
| Backend | **Rust** (`quill-core`, `quill-mcp`) | Owns SQLite, AI streaming, MCP server, offline dictionaries, EPUB/PDF metadata extraction, and PDFium cover rendering. |
| Frontend | **React 19 + TypeScript** | Fast SPA bundled cleanly inside Electron's renderer (`quill-app://`). |
| Styling | **Tailwind CSS 4** | Utility-first; theme tokens via CSS variables. |
| EPUB rendering | **Foliate.js** (git submodule) | Best open-source EPUB renderer. Handles CFI positions, pagination, search, annotations. |
| PDF rendering | **`pdfjs-dist`** + **`pdfium-render`** | Direct `pdfjs-dist` (`src/reader/pdf/`) renders reader pages in the document DOM over `quill-file://` byte ranges; PDFium extracts metadata and renders cover thumbnails in `quill-core`. |
| Persistence | **SQLite via `rusqlite`** (WAL mode, dual connections) | All app state — library, highlights, chats, vocab, settings. WAL gives concurrent readers + one writer without blocking. |
| Secrets | **Separate SQLite** (`secrets.db`) | API keys, kept local and never exposed through bulk settings queries without endpoint-binding checks. |
| File watching | **`notify` crate** | Watches the local `.mcp-notify` sentinel for external MCP write-back. |
| AI providers | **reqwest + streaming / Codex** | Direct HTTP to OpenAI, Anthropic, Ollama, or any OpenAI-compatible endpoint, plus local Codex CLI integration. |
| MCP | **`rmcp` crate** | Model Context Protocol server for AI coding assistants (`quill-mcp` stdio binary). |
| i18n | **i18next + react-i18next** | English + 简体中文. All UI strings externalized. |
| Icons | **lucide-react** | Consistent icon set across all UI surfaces. |
| Logging | **`fern` + `log`** (`quill-core`) + panic hook | Rotated file logs (`quill.log`, 10 MB × 3). Panic hook captures backtraces before logger teardown. |
| Auto-update | **`electron-updater`** | GitHub Releases (`latest-mac.yml` / `latest.yml`) with channel routing (`releases/latest`, prerelease `-rc.`, and `nightly`). |

**Platform targets.** macOS (Apple Silicon + x64) primary. Windows (x64, NSIS installer) secondary. Both platforms share the same local-first storage and settings tabs.

## 3. Domain model

Quill's domain is a personal reading library. The objects are simpler than Runner's — there's no config-vs-runtime split because reading is inherently stateful (you're always mid-book).

### 3.1 Relationship diagram

```
┌─ Library ──────────────────────────────────────────────────────────────────┐
│                                                                            │
│   Book ──────────────── file (EPUB or PDF, stored in data_dir/books/)      │
│    │                     cover_data (BLOB in SQLite)                       │
│    │                                                                       │
│    ├── Bookmarks[]       (CFI position + label)                            │
│    ├── Highlights[]      (CFI range + color + note + text_content)         │
│    ├── Chats[]           (per-book AI conversation threads)                │
│    │    └── ChatMessages[]  (role + content, persisted)                    │
│    └── progress / status / current_cfi  (reading state)                    │
│                                                                            │
│   Collection ─── CollectionBooks (M:N junction) ─── Book                   │
│    (named group with sort_order)                                           │
│                                                                            │
│   VocabWord              (word + definition + context + mastery_level,     │
│    (optionally linked     spaced-repetition tracking)                      │
│     to a book)                                                             │
│                                                                            │
│   Settings               (key-value pairs: theme, language, AI config;     │
│                            Reader prefs stored per-book in localStorage)   │
│                                                                            │
└────────────────────────────────────────────────────────────────────────────┘

┌─ Device, v2 sync state & inert legacy schema tables ───────────────────────┐
│                                                                            │
│   DeviceIdentity         UUID persisted at `device.json`                   │
│   sync_* tables (015–18) Dormant on never-linked libraries; causal history,│
│                          destinations, staged generations, downloads,      │
│                          recovery runs, and migration baselines for #370   │
│   _pending_publish       inert legacy table from migration 011             │
│   _replay_state          inert legacy table from migration 010             │
│   _tombstones            inert legacy table from migration 010             │
│                                                                            │
└────────────────────────────────────────────────────────────────────────────┘
```

**Book is the central entity.** Almost everything hangs off a book — bookmarks, highlights, and chats. The exceptions are vocab words (which may reference a book but exist independently) and collections (which group books without owning them).

### 3.2 Book — *one imported ebook*

An EPUB or PDF file imported into the library. Carries metadata (title, author, description, pages, genre), reading state (status, progress percentage, current CFI position), and a cover image stored as a BLOB in SQLite (`cover_data`, served to the frontend as a `data:image/…;base64,…` URI).

Two identifying fields:
- **`id`** — UUID, assigned at import.
- **`file_path`** — relative path under `data_dir/books/`, resolved to an absolute path when returned to the desktop frontend. `available` is computed at query time via `abs_path.exists()`.

### 3.3 Collection — *a named group of books*

Flat list (no nesting). Each collection has a `sort_order` for drag-and-drop reordering in the sidebar. Books can belong to multiple collections. The junction table `collection_books` is the M:N link.

### 3.4 Chat — *an AI conversation thread anchored to a book*

Multiple chats per book. Each chat has a title and a list of messages (role: user/assistant, content). Chat messages retain the highlighted passage that triggered them as context. The AI provider sees the full message history on each turn.

### 3.5 Settings — *key-value configuration store*

App-wide settings live in a single `settings` table (`key TEXT PRIMARY KEY, value TEXT`). Reader persists per-book typography, theme, and PDF zoom preferences in browser `localStorage` (`reader-settings-<bookId>`, `reader-zoom-<bookId>`); the `book_settings` SQLite table remains in the schema for compatibility.

Sensitive settings (API keys) live in `secrets.db`, not the main settings table. `get_all_settings` only returns `ai_api_key` when its persisted endpoint binding matches the configured provider and base URL.

## 4. Storage — *two databases, one local directory*

### 4.1 Directory layout

```
<app_data_base_dir>/com.wycstudios.quill/   (local_dir — always local)
├── quill.db                                SQLite database (WAL mode, schema 018)
├── quill.db-wal                            WAL journal
├── secrets.db                              API keys, bound account tokens & sync consent (local-only)
├── device.json                             Stable device UUID
├── .sync-install-token                     Backup-excluded installation token for restore detection
├── .mcp-notify                             Sentinel JSON for MCP write-back
├── books/                                  EPUB/PDF files
├── covers/                                 Legacy on-disk covers (backfilled into cover_data)
├── dictionaries/                           Imported offline dictionaries
└── codex-workspace/                        Local Codex runtime workspace
```

### 4.2 Dual-connection SQLite

`Db` holds two connections to `local_dir/quill.db`:
- **Write connection** — used by mutation commands (transactional mutations via `Db::with_tx`, which uses `BEGIN IMMEDIATE`, plus direct write-connection statements for single-statement updates). One writer at a time (SQLite's built-in serialization).
- **Read-only connection** — used by query commands (`Db::reader()`). WAL mode lets concurrent readers proceed alongside the writer without blocking.

`Db::init_with_backfill(app_data_dir)` creates `books/` and `covers/`, opens `quill.db` in WAL mode, applies shipped migrations `001`–`018`, migrates legacy absolute paths to relative paths, and reports whether `cover_data` backfill is needed.

### 4.3 Secrets store

`secrets.db` is a separate SQLite file with a single `secrets` table. Keeping secrets separate ensures credentials stay isolated from general library data and prevents accidental exposure through bulk queries or sync. In addition to AI API keys, `secrets.db` holds local-only archived iCloud account tokens and per-destination upload consent records (`sync:consent:...`), none of which ever leave the device. Early versions stored API keys in the main `settings` table; on startup, `Secrets::migrate_from_settings` moves them into `secrets.db` and deletes the originals.

## 5. Library Sync (`#370`) — *local-first v2 engine, opt-in in signed Mac Nightly, general release lock still off*

The legacy iCloud Drive event-log engine was removed in `#370` M1 and replaced across M2–M5c with a local-first, causal v2 reconciliation engine under `crates/quill-core/src/sync/` (`merge`, `capture`, `identity`, `format`, `publish`, `reconcile`, `icloud`, `worker`, `recovery`, `controller`, `reader_state`) backed by migrations `015`–`018`.

### 5.1 Current availability and qualification boundary

- **General release lock stays off (`MAC_REAL_ICLOUD_QUALIFIED = false`).** Stable releases (`release.yml`), RC builds, ordinary developer and unsigned builds, PR CI builds, and all Windows builds (including Windows Nightly) remain **local-only** with zero cloud sync traffic and no Library Sync UI. Carrying the signed macOS iCloud entitlement, embedded provisioning profile, version string, runtime flag, renderer value, or environment variable alone does not activate sync.
- **Narrowly scoped build-time opt-in for signed regular Mac Nightly (`macos-nightly-icloud`).** Only the macOS job of `.github/workflows/nightly.yml` (`arm64` and `x64`) builds with Cargo feature `macos-nightly-icloud`, `electron.vite.nightly-mac.config.ts`, and `electron-builder.nightly-mac.ts`, producing standard `Quill.app` (`com.wycstudios.quill`, standard icon, updater, file associations, data paths, and `iCloud.com.wycstudios.quill`). CI signing verification (`nightly.yml` / `scripts/sync-test-profile.mjs`) enforces Developer ID signing authority, provisioning-profile leaf certificate match, notarization/stapling, restricted entitlements, and helper/binary isolation; at runtime, native enforcement in `quill-core` (`native_macos.rs`) enables **Settings → Library Sync** only when `!is_dev` and the running main bundle passes macOS signature validity (`SecCodeCheckValidity`), `com.wycstudios.quill` bundle ID, team `49B2V2W538`, exact 6 restricted iCloud entitlements, a valid unexpired embedded provisioning profile, and a signed `CFBundleShortVersionString` matching `X.Y.Z-nightly.YYYYMMDDHHMM`. Electron main, `quill-node`, and `quill-mcp` embed compile-time build-variant markers verified at packaging (`validate-pack.mjs` / `artifacts.ts`), and Electron main plus `quill-node` additionally cross-check build variant and identity at runtime boot so stale or mixed artifacts fail closed.
- **Unverified pairings and shared-library switching.** `#391` verified a scoped signed two-Mac round trip and online PDF position-conflict resolution in its separate test environment; ordinary Mac Nightly production-container checks, signed offline conflict/interruption/legacy recovery runs, and live **Mac ↔ iPhone v2** pairing remain open on `#370`. Automated/simulated tests (not yet live signed runs) verify that switching a shared `com.wycstudios.quill` library from a linked Mac Nightly to a sync-locked same-schema `2.0.0` build pauses sync traffic and hides Settings → Library Sync connection controls (retained local conflict prompts can still appear if unresolved conflicts exist) without discarding local data, pending uploads/downloads, consent, or bindings: undownloaded books report `disconnected` rather than spinning `downloading`, strict open still honors SHA-256-verified local bytes even if a download queue row was retained across an interrupted install, and local desktop/MCP edits keep recording into `sync_*` / `sync_dirty_revisions`; returning to Mac Nightly automatically resumes an active matching binding and can publish edits made while on the disabled build unless disconnected first. Downgrading from `2.0.0-nightly` (schema 018) to `1.x` (`v1.3.4`, schema 014) is not supported.
- **Windows and Google Drive next.** Windows stays local-only with zero Apple dependencies and no iCloud controls. Optional Google Drive sync (M7, bringing Mac ↔ Windows convergence over the same v2 format and merge engine) follows after iCloud ships.
- **Dev-only synthetic testing.** Automated and local Mac QA tests exercise the full controller, worker, recovery, and UI stack strictly via the non-default `sync-local-test-backend` Cargo feature on macOS development builds (`is_dev == true`), reading a fixed sibling harness directory outside `com.wycstudios.quill-dev` with an explicit marker and JSONL audit log — never via environment variables, URLs, or renderer flags.

### 5.2 Wire format, provider-managed storage, and data boundaries

- **Provider-managed storage without Quill E2EE.** Production v2 sync writes compact, content-addressed UTF-8 JSON manifests/chunks and immutable binary blobs under `Documents/v2/libraries/<library-id>/` in the user's `iCloud.com.wycstudios.quill` container with `format_version = 2` and `protection_mode = "provider_managed"`. Quill adds no client-side encryption, no Quill-managed encryption key, no key recovery, and no end-to-end encryption claim. Unsupported versions, unknown modes, or draft/production mode mixing fail closed.
- **One iCloud library per Apple Account.** Library IDs are internal storage identifiers; Settings never displays library IDs, display codes, or a library picker. Every brand-new v2 setup — including first legacy-to-v2 conversion when no v2 library exists — uses the canonical internal ID `default` (`Documents/v2/libraries/default/`). If an account already has exactly one established v2 library (such as an older `lib-*` ID), Quill reuses that ID in place without renaming folders, redirecting history, or creating a competing `default`. Simultaneous empty setups by two updated clients both target `default` with separate per-device writers: stale empty previews caught before confirmation fail closed and refresh into a join, while independent publications before mutual visibility retain both writers under `default/` and converge through normal verified sync without discarding edits. If more than one v2 library exists in the container (for example when an older build created a sibling), every route — inspection, preview, confirmation, recovery, restart, and retry — fails closed without accepting caller-selected IDs, blocking first connection and pausing active cloud writes, deletions, and pruning with zero mutation to either remote tree while keeping local reading and edits intact. Incomplete discovery, incomplete uploads, placeholders, or a previously established bound library disappearing from iCloud Drive fail closed (`remote_library_missing` / incomplete discovery) rather than being treated as proof of a fresh account; only a proven same-account interrupted initial setup with no remote confirmation resumes its original destination.
- **Data sent vs excluded (Library Sync scope).** Synced domains are books (EPUB/PDF binaries, covers, metadata), complete reading-position tuples (status, progress, EPUB/PDF locators), highlights (ranges, colors, competing notes, selected text), bookmarks, vocabulary words and additive per-writer review counts, collections and memberships, per-book chats and deterministically ordered messages, causal history/deletion markers, and migration baselines. Library Sync never uploads raw SQLite/WAL/journal files (rejected even as blob payloads), `secrets.db`, API keys or OAuth tokens (used only when calling configured AI providers), account tokens, consent records, app settings, reader `localStorage` prefs, device-derived `pages`, local paths, `device.json`, `.sync-install-token`, dictionaries, or ephemeral translations.
- **Explicit consent and post-link resume.** On an unlinked library, cold boot, opening Settings, and clicking Later make zero cloud sync provider calls and keep `capture_state = Inactive` with zero outbox rows (`sync_dirty_revisions`) on never-linked libraries. Explicit Check iCloud performs strictly read-only inspection. Publishing requires explicit preview approval and unchecked acknowledgement of `quill.sync.provider_managed.no_quill_e2ee.v1`, stored locally in `secrets.db` bound strictly to `(disclosure_id, device_uuid, provider, account_id, library_id)` and cleared on disconnect, rollback, or local reset. Once a destination is linked, subsequent launches automatically resume background sync (`host.rs` / `LibrarySyncController::maybe_resume_confirmed_destination_async`) until disconnected or paused.

### 5.3 Retention, recovery, and destination isolation

- **Retention and Keep/Delete survival.** Causal deletion markers stay in writer metadata chunks so stale devices never resurrect deleted items, while unseen concurrent edits to a deleted item or its descendants keep the item and its parent visible until explicitly resolved via Keep or Delete (`docs/features/370-library-sync.md`). Shared book and cover blobs under `blobs/` are retained across deletions in the first release (no blob GC), so deleted books can continue to consume cloud storage. Safe local-writer pruning retains the latest three confirmed generations plus staged work only when the provider proves authoritative complete listing coverage; because macOS iCloud Drive listings are non-authoritative (`authoritative_for_pruning = false`), macOS iCloud retains superseded writer manifests and metadata chunks rather than risking unsafe deletion (quantified in the 359-book simulated production benchmark).
- **Legacy upgrade warning and recovery.** In older Mac builds with legacy iCloud Sync in Settings (such as `v1.3.4` and pre-`#370` M1 nightlies), enabling sync relocated `books/` and `covers/` into the iCloud container, whereas current local-only builds open only `local_dir` without automatically copying legacy files back. Before replacing such an older build with a local-only build, open the older build, turn off legacy iCloud Sync, wait for the local copy-back to finish, and verify a book opens until signed legacy recovery passes. On qualified builds, M5a/M5b recovery inspects legacy iCloud sources read-only, leaves originals intact, offers one-time local-only copy-back (no cloud writes, no upload consent) or v2 migration with a shared baseline (`migrations/sha256-*.json`), and maintains a verified local rollback backup guarded against stale post-recovery edits.
- **Single-destination isolation.** One library binds to at most one `(provider, account_id, library_id)` destination tuple. Local sync history (`sync_*` tables, tombstones, pending revisions, migration baselines) and persisted upload consent stay bound to that full tuple; switching to another Apple Account or destination while non-local history is retained is blocked fail-closed with zero writes to the foreign destination, even when dirty queues are empty or both accounts use `default`. Readers can reconnect the original account and library with fresh unchecked consent or stay disconnected for offline reading. Disconnect stops the worker, invalidates callbacks, retains local books, edits, and history, and leaves remote iCloud files untouched.

Two legacy compatibility pieces remain intentionally preserved:
- **`DeviceIdentity`** (`crates/quill-core/src/sync/device.rs`, stored at `device.json`) stays stable across upgrades and separate from each database's backup-excluded `.sync-install-token` and rotatable `writer_id`.
- **Shipped migrations `001`–`014`** remain unmodified; legacy `_replay_state`, `_tombstones`, and `_pending_publish` tables stay intact as read-only inputs for legacy recovery.

## 6. Boot sequence

```
electron/main/index.ts
  1. Set Chromium `userData` to `appData/com.wycstudios.quill-chromium[-dev]`
     so Chromium state stays outside Quill's core data directory
  2. Register custom protocols (`quill-app://`, `quill-file://`) as privileged
  3. Acquire single-instance lock (forwarding `open-file` / second-instance args)
  4. app.whenReady() → bootQuillCore() loads `quill-node/index.node` and calls quill_core::host::boot():
     a. Install panic hook + init `fern` rotating logger (`<log_dir>/quill.log`)
     b. Configure PDFium path (`pdfium::set_configured_path`) if resolved
     c. Resolve local_dir (`<app_data_base_dir>/com.wycstudios.quill[-dev]/`)
     d. Load or create DeviceIdentity (`device.json`)
     e. `Db::init_with_backfill(&local_dir)` → runs migrations 001–018, returns `needs_cover_backfill`
     f. If `needs_cover_backfill`: spawn `cover-backfill` thread → `db.backfill_cover_data()`
     g. Init `Secrets` store, migrate legacy secrets, run AI startup migration
     h. Spawn `.mcp-notify` watcher
     i. If `!is_dev` (packaged boot): repair legacy packaged MCP entries in `~/.claude.json` and `~/.codex/config.toml`
     j. Initialize `Codex` runtime and `DictionaryManager`
  5. Wire `QuillUpdaterService`, register protocols + IPC handlers, install menu, create main window
  6. Frontend mounts → calls `app_ready` → replays queued `file-open` paths and shows window
```

## 7. MCP server — *AI coding assistant integration*

`quill-mcp mcp` (invoked from the standalone `quill-mcp` binary bundled alongside app resources, or `target/debug/quill-mcp` in dev) serves the Model Context Protocol over stdin/stdout. It gives AI coding assistants (Claude Code, Codex) read (and optionally write) access to the user's library.

**Why a separate binary.** MCP clients expect a stdio binary they can spawn directly without launching Electron. `crates/quill-mcp` builds cleanly against `quill-core` and shares WAL-mode SQLite safely — concurrent readers are free, and the single-writer constraint is handled by SQLite locking. On packaged app boot (`!is_dev`), Quill inspects `~/.claude.json` (`mcpServers.quill`) and `~/.codex/config.toml` (`[mcp_servers.quill]`) and upgrades only existing legacy packaged Quill paths (e.g., `Quill.app/...`) to the new `quill-mcp` binary path while leaving absent, up-to-date, and third-party entries untouched.

**Write-back coordination.** When MCP write access is enabled, `quill-mcp` mutates the database and touches `.mcp-notify` (a sentinel JSON file). The main app's filesystem watcher detects this and notifies the renderer to refresh. This avoids polling and keeps the two processes decoupled.

**Tools exposed:** library (list/search/import books), chats (list/create), vocab (add/remove/list), highlights (list), and collections (list/add/remove books).

## 8. AI integration — *provider-agnostic streaming*

### 8.1 Provider abstraction

Quill supports multiple AI providers through a common streaming interface:

| Provider | Module | Auth |
|---|---|---|
| OpenAI | `ai::openai_compat` | API key or OAuth |
| Anthropic | `ai::anthropic` | API key |
| Ollama | `ai::openai_compat` | None (local) |
| Custom (OpenAI-compatible) | `ai::openai_compat` | API key |

The `openai_compat` module handles any endpoint that speaks the OpenAI chat completions API. Ollama and custom providers use this path with a different `base_url`.

### 8.2 Streaming via event channels

AI responses stream via per-request IPC event channels forwarded through `ShellHost`, not command return values. Each request gets a unique channel ID:

```
Frontend: invoke("ai_lookup", { word, sentence, ... }) → preload → Electron IPC → quill-node
Backend:  → compose prompt with book context
          → POST to provider API with streaming
          → for each chunk: host.emit("ai-lookup-response", { id, chunk })
          → final: host.emit("ai-lookup-response", { id, done: true })
Frontend: listen("ai-lookup-response") → append chunks to UI
```

This pattern avoids holding the request/response IPC promise open for long LLM streams (which can run 10+ seconds) and lets the renderer update incrementally.

### 8.3 AI features

| Feature | Entry point | Behavior |
|---|---|---|
| **Lookup** | Select text → popover | Streamed definition with book context (title, author, surrounding passage). |
| **Chat** | Side panel | Multi-turn per book. Full history sent on each turn. Persisted in `chats`/`chat_messages`. |
| **Translation** | Select text → popover | Passage-level streaming translation. Results are ephemeral; copy what you need from the popover. |

All AI features respect the user's configured language. The system prompt adapts: if the user's language is Chinese, explanations come back in Chinese.

## 9. Frontend architecture

### 9.1 Routing

Two routes, both top-level:
- **`/`** — Home (library). BookGrid or BookList view, sidebar with collections, chats, and saved items such as Vocab, plus search + filter and drag-drop import.
- **`/reader/:bookId`** — Reader. Rendered in a separate Electron `BrowserWindow`. Foliate.js for EPUB, PDF.js for PDF.

### 9.2 State management

No global state library. Each domain has a custom hook backed by `src/platform/` command and event adapters:

| Hook | Domain |
|---|---|
| `useBooks` | Library: fetch (cursor-paginated), import, delete, backfill covers |
| `useCollections` | Collections: CRUD, reorder, add/remove books |
| `useBookmarks` | Bookmarks: add/remove, navigate by CFI |
| `useChats` | Chat sessions: create/rename/delete, save messages |
| `useAiChat` | AI streaming: compose requests, handle event chunks |
| `useDictionary` | Vocab: add/remove, mastery tracking, review |
| `useSettings` | App + per-book settings: get/set, theme, language |
| `useUpdateChecker` | Auto-update: check GitHub releases via `electron-updater`, stream progress, prompt install |

### 9.3 Reader integration

`src/pages/Reader.tsx` keeps one unified Reader shell (toolbar, TOC, Highlights/Bookmarks, Vocab, Ask Quill, Look Up/Explain, Translate, bottom pills, and themes) backed by a thin `ReaderViewerHandle` adapter (`src/reader/types.ts`):

- **EPUB and other non-PDF formats:** rendered by `<foliate-view>` (`public/foliate-js`) using EPUB CFIs.
- **PDF:** rendered directly in the document DOM by `src/reader/pdf/PdfViewer.tsx` (`pdfjs-dist` 6.5.438, range-streamed over `quill-file://` `206` requests, lazy page-size probing, bounded `8,388,608`-pixel canvases, `RenderTask` cancellation, scroll virtualization teardown, native cross-page selection, and versioned `pdf:v1:` PDF user-space `QuadPoints` locators stored in the existing `current_cfi` / `cfi_range` / `cfi` columns with legacy `epubcfi` fallback).

Reader windows are independent Electron windows. Closing the main window hides it on macOS (standard Mac convention); reader windows close normally. The main window reappears on dock icon click (recreating it if previously closed).

## 10. Build and release

### 10.1 CI pipeline

| Workflow | Trigger | Steps |
|---|---|---|
| `ci.yaml` | Pull request | Build `quill-node` + smoke test, typecheck (`src/` + `electron/`), ESLint, Vitest, `electron-vite build`, `cargo clippy`, `cargo test --workspace`, unpacked `electron-builder --dir` layout/arch checks |
| `release.yml` | `v*` tag push | Build macOS (`arm64` + `x64`, signed + notarized) and Windows (`x64` unsigned NSIS), merge `latest-mac.yml`, create draft release (`prerelease: true` when tag contains `-`) |
| `nightly-on-merge.yml` | Merge commits to `main` (non-doc changes) | Dispatch `nightly.yml` with `platform: all` |
| `nightly.yml` | Merge dispatch or manual dispatch (`all` / `both` / `macos` / `windows`) | Stamp `X.Y.Z-nightly.<YYYYMMDDHHMM>`, build/sign/notarize macOS (`arm64` + `x64` with narrow `macos-nightly-icloud` opt-in) + Windows (`standard`, local-only), verify signed bundle/entitlements/profile/helpers, update rolling `nightly` tag/prerelease, verify public feeds before pruning to latest 2 stamps per platform/arch |

### 10.2 Release process

1. Bump version in `package.json` and `Cargo.toml` (`[workspace.package]`).
2. `cargo check --workspace` to sync `Cargo.lock`, and `npm install --package-lock-only --ignore-scripts` to sync `package-lock.json`.
3. Commit, tag `v{version}`, push.
4. `release.yml` builds signed/notarized macOS DMGs + updater zips (`arm64` and `x64`), merges `latest-mac.yml`, builds Windows NSIS + `latest.yml`, and uploads them to a draft release.
5. Edit release notes and publish the draft.

`QuillUpdaterService` configures `electron-updater` based on the running `app.getVersion()`: nightly builds (`-nightly.`) check the rolling `https://github.com/yicheng47/quill/releases/download/nightly` feed; prerelease builds (`-rc.`) read GitHub Releases with `allowPrerelease = true`; stable builds read `releases/latest` (`allowPrerelease = false`). Both stable and nightly builds share `com.wycstudios.quill`.

### 10.3 Dev/prod isolation

When `!app.isPackaged` (`make dev`), `bootQuillCore` passes `isDev = true` to `quill-core`, pointing local data, logs, and Chromium `userData` at `com.wycstudios.quill-dev` / `com.wycstudios.quill-chromium-dev`, refusing release `quill-mcp` fallbacks, skipping MCP config auto-repair, and returning `null` from update checks. Packaged builds run with `isDev = false` against `com.wycstudios.quill`; any local packaged smoke test must isolate `HOME`.

## 11. Key dependencies

### Backend (`Cargo.toml` workspace)

| Crate | Purpose |
|---|---|
| `napi` 3 / `napi-derive` 3 | N-API bindings in `crates/quill-node` bridging async Rust work to Electron main |
| `rusqlite` 0.31 (bundled) | SQLite with WAL mode |
| `tokio` | Async runtime (sync channels, timers, networking, N-API async tasks) |
| `reqwest` 0.12 | HTTP client for AI provider APIs (streaming) |
| `rmcp` 1.7 | MCP protocol server (`crates/quill-mcp` stdio binary) |
| `epub` 2 | EPUB metadata and content extraction |
| `pdfium-render` 0.9 | PDF cover thumbnail rendering (dynamic `libpdfium` bundled into app resources) |
| `lopdf` 0.40 | PDF test fixtures (`dev-dependencies`) |
| `fern` 0.7 / `log` 0.4 | Rotating file logs (10 MB × 3) |
| `notify` 6 | Filesystem watcher (`.mcp-notify` sentinel) |
| `serde` / `serde_json` | Serialization for IPC, settings, and AI payloads |
| `chrono` | Timestamps (with serde support) |
| `uuid` / `ulid` | Entity IDs (UUID v4) and unique temporary probe paths (`ai/codex/discovery.rs`, ULID) |
| `sha2` / `base64` | Content hashing, cover encoding |
| `toml_edit` | Round-trip TOML editing (MCP config in `~/.codex/config.toml`) |

### Desktop & Frontend (`package.json`)

| Package | Purpose |
|---|---|
| `electron` 45 / `electron-vite` 6 / `electron-builder` 26 | Desktop shell, Vite-based main/preload/renderer bundling, macOS/Windows packaging |
| `electron-updater` 6 | GitHub Releases auto-updater (`latest-mac.yml`, `latest.yml`) |
| `react` 19 / `react-dom` 19 | UI framework |
| `react-router-dom` 7 | Client-side routing (Home ↔ Reader) |
| `tailwindcss` 4 | Utility CSS |
| `i18next` + `react-i18next` | Internationalization (en, zh) |
| `lucide-react` | Icon library |
| `react-markdown` / `remark-gfm` | Markdown rendering in AI chat responses |
| `pdfjs-dist` 6.5 | Direct PDF rendering (`TextLayer`, `AnnotationLayer`, worker, CMaps/standard fonts/WASM) |
| `vite` 7 / `vitest` 4 | Build tool, dev server, unit tests |
| `typescript` 5.8 | Type safety (`src/` + `electron/`) |

### Submodules

| Submodule | Path | Purpose |
|---|---|---|
| `foliate-js` | `public/foliate-js/` | EPUB rendering engine |
