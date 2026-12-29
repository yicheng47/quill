<!-- LOGO -->
<h1 align="center">
  <img src="assets/icon.png" alt="Quill Reader" width="128" />
  <br />
  Quill Reader
</h1>

<p align="center">
  Trace your thoughts as you read
  <br />
  A local-first ebook reader where offline dictionaries meet contextual AI — bring your own subscriptions, API keys, local models, or agents.
</p>

<p align="center">
  <a href="#about">About</a>
  ·
  <a href="#download">Download</a>
  ·
  <a href="#demo">Demo</a>
  ·
  <a href="#ai-providers">AI providers</a>
  ·
  <a href="#documentation">Documentation</a>
  ·
  <a href="./AGENTS.md">Contributing</a>
</p>

---

> Status: shipping on Mac, Windows, and iPhone. Older Mac builds with legacy iCloud Sync in Settings (such as the `v1.3.4` stable release) sync with iPhone over legacy iCloud sync. On `main`, **signed regular Mac Nightly builds** (`arm64` and `x64`) expose optional **Settings → Library Sync** (iCloud Drive, off by default; local reading remains the default) via a narrow Nightly build-time opt-in while the general release lock (`MAC_REAL_ICLOUD_QUALIFIED = false`) remains off for stable releases, RC builds, ordinary developer/unsigned builds, and all Windows builds (including Windows Nightly) ([#370](https://github.com/yicheng47/quill/issues/370)). Only a scoped signed two-Mac round trip and online PDF position-conflict resolution have passed in `#391`'s separate test environment; production-container Mac Nightly qualification, signed offline/legacy recovery, and live **Mac ↔ iPhone v2** pairing remain open. Google Drive sync (for Mac and Windows) comes next after iCloud ships.

---

## About

Quill Reader is what happens when you stop alt-tabbing between a reader and ChatGPT and put them in one window instead.

You open a book — EPUB or PDF, paginated or scrolled, the typography knobs you'd expect. You select a word for an instant offline dictionary entry (built-in English/Chinese or your own StarDict/MDict dictionaries) paired with contextual AI meaning, and save it to your vocabulary with the passage it came from. You highlight a longer passage that confuses you and ask the assistant what's going on; your selection is the context, no copy-pasting. You pick how it reaches a model: Codex, which uses the ChatGPT plan you already pay for, your own API key for OpenAI, Anthropic, Gemini, DeepSeek, OpenRouter or any OpenAI-compatible service, or Ollama running on your own machine.

Older Mac builds with legacy iCloud Sync in Settings sync reading progress, highlights, and notes with iPhone via legacy iCloud sync. Signed regular Mac Nightly builds offer optional v2 iCloud **Settings → Library Sync** (off by default, local-first), while stable releases, RC builds, ordinary developer/unsigned builds, and all Windows builds stay local-only until full signed qualification completes ([#370](https://github.com/yicheng47/quill/issues/370)), with Google Drive next. The desktop app is built on Electron, React, foliate-js (EPUB), PDF.js (PDF), and a Rust core (`quill-core`); the iOS app is native SwiftUI.

## Download

Latest installers on the [releases page](https://github.com/yicheng47/quill/releases/latest) (or preview builds from the rolling [`nightly` prerelease](https://github.com/yicheng47/quill/releases/tag/nightly)):

### macOS

| File | Platform |
| --- | --- |
| `Quill-x.x.x-arm64.dmg` | Apple Silicon (M1/M2/M3/M4) |
| `Quill-x.x.x-x64.dmg` | Intel Mac |

Open the `.dmg` and drag **Quill.app** to your Applications folder. Upgrading from `1.x` to `2.0.0` is a one-time manual download because the desktop shell moved from Tauri to Electron; existing library data, settings, API keys, and MCP configurations are preserved automatically. If you signed in with ChatGPT in `1.x`, `2.0.0` reaches your plan through Codex instead and walks you through connecting it on first launch.

> **Upgrading from an older Mac build with legacy iCloud Sync enabled (`v1.3.4` or earlier pre-`#370` M1 nightly):** Legacy iCloud sync has been removed from desktop builds on `main` ahead of optional v2 Library Sync ([#370](https://github.com/yicheng47/quill/issues/370)). Unlinked builds open only local app data and never contact iCloud automatically, and signed legacy recovery has not yet completed live production-container qualification. Before installing a `2.0.0` stable or Nightly build on a Mac where legacy iCloud Sync is enabled, open your existing `1.x` build, turn off legacy sync, wait for the local copy to finish, and verify a book opens before replacing the app. Downgrading from `2.0.0-nightly` (schema 018) back to `1.x` (`v1.3.4`, schema 014) is not supported.

### Windows

| File | Platform |
| --- | --- |
| `Quill-Setup-x.x.x-x64.exe` | Windows 10/11 (x64, unsigned NSIS installer) |

Upgrading from `1.x` to `2.0.0` is a one-time manual installer download.

### iOS

[Quill Reader for iPhone](https://apps.apple.com/us/app/quill-ai-book-reader/id6762075206) on the App Store. Sign in to the same iCloud account as an older Mac build with legacy iCloud Sync in Settings (such as `v1.3.4`) to sync over legacy iCloud; live **Mac ↔ iPhone v2** sync is qualified separately from Mac ↔ Mac and remains **unverified** until compatible signed builds pass paired checks ([#370](https://github.com/yicheng47/quill/issues/370)).

## Demo

https://github.com/user-attachments/assets/b0bcbe54-de4b-4ea8-b4c9-b0c4346eda40

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="assets/home.png" alt="Library view" width="100%" /></td>
    <td width="50%"><img src="assets/reader.png" alt="Reader with AI assistant and word lookup" width="100%" /></td>
  </tr>
  <tr>
    <td align="center"><em>Library — grid/list, search, status filters, collections</em></td>
    <td align="center"><em>Reader — AI assistant + word lookup inline with the text</em></td>
  </tr>
</table>

## What it does

- **Reading** — EPUB and direct PDF.js reading, paginated or scrolled, customizable fonts/spacing/margins, paper, sepia and dark themes (including image-safe PDF themes), color-coded highlights with notes, and bookmarks.
- **Offline dictionaries** — built-in English and Chinese dictionaries with English lemmatization, plus support for importing your own StarDict and MDict (`.mdx`) dictionaries — works completely offline with no AI required.
- **AI assistant** — select a word to look it up with contextual meaning, explain a passage, translate inline, or quote into chat with your selection as context. Conversations stay in Chats, linked back to the passage.
- **Vocab** — save words under their canonical lemma with every passage they came from and browse them across books.
- **Library** — Home, grid and list views, status filters, collections, and one search across books, highlights, vocab, and chats.
- **Sync (local-only by default; opt-in in signed Mac Nightly, Google Drive next)** — local reading stays the default on every platform. On signed regular **Mac Nightly** builds (`arm64` and `x64`), open **Settings → Library Sync** to opt in; staying unlinked (or clicking **Disconnect** later) keeps everything local with zero iCloud calls. While unlinked, launching Quill, opening Settings, or dismissing a recovery notice never contacts iCloud; once linked, launching Nightly automatically resumes background sync and can publish local edits made offline or on a disabled build until you disconnect. **Check iCloud** inspects your `iCloud.com.wycstudios.quill` container read-only; creating, joining, or migrating requires reviewing the preview and checking the unchecked **provider-managed storage** disclosure (`quill.sync.provider_managed.no_quill_e2ee.v1` — **no Quill encryption or end-to-end encryption claim**) before anything uploads. Stable releases, RC builds, ordinary developer/unsigned builds, and all Windows builds (including Windows Nightly) remain local-only (`MAC_REAL_ICLOUD_QUALIFIED = false`). Because Mac Nightly (`2.0.0-nightly`) and same-schema `2.0.0` builds share `com.wycstudios.quill`, automated/simulated tests verify that switching from a linked Nightly to a sync-locked same-schema `2.0.0` build pauses transfers and hides Library Sync connection controls (retained local conflict prompts can still appear if unresolved conflicts exist) while preserving local data, pending work, and local edit capture until you return to Nightly, which auto-resumes and can publish those edits unless you disconnected first; downgrading to `1.x` (`v1.3.4`, schema 014) is not supported. See [`docs/privacy.md`](./docs/privacy.md) and [`docs/arch/overview.md`](./docs/arch/overview.md) for synced/excluded data, retention, and current qualification limits. Google Drive sync (Mac ↔ Windows) follows after iCloud ships.
- **Agent integration** — a local MCP server lets Claude Code, Codex, and other MCP clients read your library, highlights, vocabulary, and chats, and manage books and collections when you allow it.

## AI providers

Configure in Settings → AI Assistant. Chat, look-up, explain, and translate can each use a different model.

| Connection | Setup |
| --- | --- |
| **Agent: Codex** *(recommended)* | Uses the ChatGPT plan you already pay for. Install Codex and sign in with ChatGPT; Quill stores no OpenAI tokens of its own |
| **API: OpenAI, Anthropic, Gemini, DeepSeek, OpenRouter** | Add your API key (pay-per-use). Keys stay on this computer and never sync |
| **API: Ollama** | Install [Ollama](https://ollama.com/) and pull a model, no API key |
| **API: Custom** | Point it at any OpenAI-compatible endpoint |

## Documentation

Architecture notes, feature specs, implementation plans, and the roadmap live in [`docs/`](./docs/):

- [`docs/arch/`](./docs/arch/) — architecture overview
- [`docs/features/`](./docs/features/) — specs of features in development
- [`docs/impls/`](./docs/impls/) — implementation plans paired with each feature
- [`docs/roadmap/`](./docs/roadmap/) — active `v2.0.0` release roadmap and milestone plans
- [`docs/guide/`](./docs/guide/) — engineering guides
- [`docs/tests/`](./docs/tests/README.md) — validation scope, live regression cases and run records
- [`docs/privacy.md`](./docs/privacy.md) — privacy policy

For dev setup, tech stack, and conventions see the shared [agent guide](./AGENTS.md). Design sources live under `quill/desktop/` in the private `YeelinksCo/yeelinks_design` repo.

## License

[MIT](LICENSE)
