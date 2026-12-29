# Regression Suite

Quill's maintained list of live regression cases: actions in the running app and what to observe. It holds no results; each run is recorded in `docs/tests/runs/`, as [Recording a run](#recording-a-run) describes. Unit tests stay with the code and run in CI (`cargo test`, `npm test`).

## When to run it

- **A feature or fix** selects only the cases its diff affects, plus its own checks, under [Test Scope](../../../AGENTS.md#test-scope). The suite does not widen a feature's scope.
- **A release** runs the smoke tier on macOS, in the development app at the `main` commit being released, before the version is bumped. Jason can waive it for a release.
- **A major change** runs the full suite: a sync or storage rewrite, a schema migration, a shell change such as [#327](../../features/327-electron-shell.md), or an engine upgrade.

## Environments

- **dev** — the Electron development app, `make dev`, with development data under `com.wycstudios.quill-dev`. Live testing here is standing-authorized under Test Scope. Only one development app runs at a time.
- **signed** — an installed, signed build. It uses the production identity and data directory, so it runs only in a separate macOS user account or VM that Jason prepares, never in his own account.
- **jason** — needs Jason's setup or hands, such as multi-device environments or signed account flows.

Platforms are macOS (`mac`) and Windows (`win`). A `win` instance runs on Jason's Windows machine.

## Tiers

- **smoke** — the short set for a release, and for each #327 mission.
- **full** — everything else. A full run selects both tiers.

## Test corpus

Seven public-domain books in `~/QuillTestCorpus/`, outside the repo. Every run uses the same files, and because none is copyrighted they may appear in run records and screenshots. To rebuild the folder on another machine, download each source and check its SHA-256 prefix.

| File | Covers | Source | SHA-256 |
|---|---|---|---|
| `01-plain-frankenstein.epub` | a plain English EPUB | [Standard Ebooks](https://standardebooks.org/ebooks/mary-shelley/frankenstein/downloads/mary-shelley_frankenstein.epub?source=download) | `0b5c070e2cde4d8b` |
| `02-cjk-vertical-kusamakura.epub` | Japanese vertical writing, right-to-left page order, an embedded font | [EPUB 3 samples](https://github.com/IDPF/epub3-samples/releases/download/20230704/kusamakura-japanese-vertical-writing.epub), 17.9 MB | `6d4d4ed5eda3f612` |
| `03-notes-fonts-wasteland.epub` | 50 footnotes and three embedded fonts | [EPUB 3 samples](https://github.com/IDPF/epub3-samples/releases/download/20230704/wasteland-otf.epub) | `d99ea3b847d713a8` |
| `04-large-pride-and-prejudice-illustrated.epub` | an EPUB over 5 MB with 164 images | [Project Gutenberg](https://www.gutenberg.org/ebooks/1342.epub3.images), 24.9 MB | `fd519471687295a8` |
| `05-text-us-constitution.pdf` | a text PDF, 85 pages | [govinfo](https://www.govinfo.gov/content/pkg/CDOC-110hdoc50/pdf/CDOC-110hdoc50.pdf) | `7f29c4a79e310cc7` |
| `06-scanned-alice-1901.pdf` | a scanned PDF with an OCR layer, 290 pages | [Internet Archive](https://archive.org/download/adventuresalices00carrrich/adventuresalices00carrrich.pdf) | `7454835757666fd7` |
| `07-1000-pages-us-budget-2025-appendix.pdf` | a PDF of 1000+ pages: 1,298 | [govinfo](https://www.govinfo.gov/content/pkg/BUDGET-2025-APP/pdf/BUDGET-2025-APP.pdf) | `878f0fd2950f06a2` |

The case descriptions name these files by what they cover: "the 1000-page PDF" is file 07, "the 5 MB EPUB" is file 04, and so on.

## Cases

### Library

| ID | Tier | Platforms | Env | Check |
|---|---|---|---|---|
| LIB-01 | smoke | mac, win | dev | Import an EPUB with the Import button and file dialog: the book appears with its cover, title and author. |
| LIB-02 | smoke | mac, win | dev | Import a text PDF and a scanned PDF: covers and metadata appear, and the import never hangs (#216, #222). |
| LIB-03 | full | mac, win | dev | Drag an EPUB and a PDF onto the library window: the centered Dawn drop overlay shows, followed by the separate importing progress card, and both import. |
| LIB-04 | full | mac, win | signed | Open an EPUB from Finder or Explorer with Quill (file association) and drop one on the macOS dock icon: it imports or opens. |
| LIB-05 | full | mac | dev | With 300+ books, the library scrolls through every page, search filters, and grid and list views both render. |
| LIB-06 | full | mac | dev | All, Reading, Finished and Unread segments filter correctly. Open Book, Mark as Finished, Mark as Unread and Currently Reading work from the book menu. |
| LIB-07 | full | mac | dev | Create, rename, reorder and delete a collection in the Collections popover; add books via Add Books or the book submenu, and remove a book from it. |
| LIB-08 | full | mac | dev | Edit a book's title and author: the change persists after restart. |
| LIB-09 | full | mac | dev | Delete a book: it disappears, and reopening the app does not bring it back. |

### Reader

| ID | Tier | Platforms | Env | Check |
|---|---|---|---|---|
| RDR-01 | smoke | mac, win | dev | Open an EPUB in its reader window, turn pages, close, reopen: it resumes at the same position. |
| RDR-02 | full | mac | dev | Typography (`Aa`) settings apply live and persist: font, brightness, line, character and word spacing, Narrow/Normal/Wide margins, the four themes (`Original`, `Sepia`, `Gray`, `Dark`), Scrolling vs Paginated, Single Page vs Two Pages. |
| RDR-03 | full | mac | dev | The Contents island opens, expands sections and jumps to a chapter. |
| RDR-04 | smoke | mac, win | dev | Open the 1000-page PDF: pages render, fit and zoom work, scroll mode works, and position resumes after reopening. |
| RDR-05 | full | mac | dev | PDF text selection follows the pointer precisely, after zoom and resize too (#52, #153). Record any difference from the baseline. |
| RDR-06 | smoke | mac, win | dev | Highlight text in an EPUB and in a PDF: each appears in the Highlights tab of the Highlights/Bookmarks island, updates via the inline highlight toolbar, and re-renders in place after reopening. |
| RDR-07 | full | mac | dev | Add bookmarks from the Bookmarks tab or header action, list them, and jump to one. |
| RDR-08 | full | mac, win | dev | Open two books in two reader windows. Clicking an already open book in the library focuses its window, and restores it when minimized (#323). Closing a reader window leaves the others. |
| RDR-09 | full | mac, win | dev | ⌘/Ctrl +, − and 0 zoom the content of the focused reader only. App zoom in Appearance scales the whole UI of every window (#318, #319, #295). |
| RDR-10 | full | mac | dev | Time to first page for the 1000-page PDF and the 5 MB EPUB, recorded against the baseline. |
| RDR-11 | full | mac | dev | The CJK and vertical-writing EPUB renders, paginates and accepts highlights correctly. |

### AI

Use an inexpensive model with tiny prompts.

| ID | Tier | Platforms | Env | Check |
|---|---|---|---|---|
| AI-01 | smoke | mac, win | dev | Look up a word: the definition and "In this passage" explanation stream in, and "Save to Words" adds it to the book's saved words. |
| AI-02 | full | mac | dev | Explain a passage: the answer streams, and "Quote in Chat" puts the passage in the Ask Quill composer. |
| AI-03 | full | mac | dev | Translate a selection: the translation streams in the target language, and switching the target-language chip or toggling surrounding context updates the view. |
| AI-04 | smoke | mac, win | dev | In a reader, chat in the Ask Quill island: the reply streams, the chat gets a generated title, and "open in reader" from a message jumps to the passage. |
| AI-05 | full | mac | dev | The Chats view shows a visible scrollbar and loads more month-grouped chats as it scrolls; the book filter narrows threads, clicking a thread displays its conversation inline with inline rename, thread menu actions (`Copy as Markdown`, `Open in book`, `Delete conversation…`) and live streaming replies, and confirming delete removes the thread. |
| AI-06 | full | mac | dev | Providers in Dawn `Settings → AI Assistant` (auto-saved without a Save button): an API-key provider works with `Saved` badge and reveal/clear; `Sign in with ChatGPT` shows waiting state (with `Cancel` freeing callback port) and returns to `Connected` with model list and reasoning-effort tiers (#294); Ollama shows `Running` / `Not running` status badge and keep-alive selector when available. Restore the provider settings afterwards. |
| AI-07 | full | mac | dev | With no provider configured, AI actions (Ask Quill, Look Up, Explain, Translate) render the Dawn `Set up an AI provider` card with `Open AI Settings` instead of failing silently or flashing raw sentinel text. Restore the provider afterwards. |

### Vocabulary

| ID | Tier | Platforms | Env | Check |
|---|---|---|---|---|
| VOC-01 | full | mac | dev | The Words master-detail view shows a visible scrollbar with no view toggle, filters by word prefix and book popover, sorts by Newest/Oldest/A–Z, renders IPA/POS/meaning/context/explanation inline, "Go to passage" jumps to the saved location in the reader, and the 3-second two-click delete removes the word; in the reader, the Words in Book panel jumps to a saved word or opens Words via "Open in Words →". |

### Settings

| ID | Tier | Platforms | Env | Check |
|---|---|---|---|---|
| SET-01 | smoke | mac, win | dev | Retired (#331 M4); replaced by SET-04 (in-window Settings view and Light-only Appearance until M8). |
| SET-02 | full | mac | dev | The theme and language survive a restart, with no flash of the wrong theme at launch. |
| SET-03 | full | mac, win | dev | Reveal Logs, from settings and from the Help menu, opens the log folder, and `quill.log` is being written. |
| SET-04 | smoke | mac, win | dev | Every in-window settings tab opens and saves (`⌘,` and gear toggle; `Esc` or a TopBar route exits). Switching the language to 中文 and back re-renders the UI. Appearance switches live between System, Light and Dark (moving the active border and check badge onto the chosen card). About shows the version and platform pill, and its links open in the browser. |

### MCP

The integration toggles write the same `quill` entry into `~/.claude.json` and `~/.codex/config.toml` that the installed Quill uses, so the development app's toggles repoint Jason's real integration, and turning one off removes the entry. Record both `quill` entries before these cases and put them back afterwards, changing nothing else in either file: running Claude Code sessions rewrite `~/.claude.json` all the time, so restoring a whole-file backup would lose their changes. Then confirm with `claude mcp list` and `codex mcp list` that the entry runs the installed app again.

| ID | Tier | Platforms | Env | Check |
|---|---|---|---|---|
| MCP-01 | full | mac | dev | Turn on the Claude Code and Codex integrations: each client lists Quill's tools, and `list_books` returns the dev library. The copied config snippet works when pasted by hand. |
| MCP-02 | full | mac | dev | With write access off, write tools are refused. With it on, a book added through MCP appears in the open app without a restart. |

### App lifecycle

| ID | Tier | Platforms | Env | Check |
|---|---|---|---|---|
| APP-01 | smoke | mac, win | dev | Launch: the main window appears at its size with no white flash, and the library is populated. |
| APP-02 | full | mac, win | dev | macOS: closing the main window hides it, the dock click brings it back, and ⌘Q quits with reader windows open. Windows: closing the main window closes every window. |
| APP-03 | full | mac, win | dev | Menus: Check for Updates shows inline feedback in the TopBar without a toast (and no indicator when idle); Reveal Logs works; Edit-menu copy and paste work in text fields and the reader. |
| APP-04 | full | mac | dev | Traffic lights sit correctly in the main and reader windows, including at app zoom other than 100%. Windows drag by their titlebar regions, and the chat titlebar drags (#321). |
| APP-05 | full | mac, win | dev | Launching Quill again focuses the running app instead of starting a second one. On Windows, a second launch with a book argument opens the book. |
| APP-06 | full | mac, win | signed | Update in-app from the previous build to the candidate: the download, install and relaunch complete, and the app opens on the new version. |

### Sync

Legacy iCloud sync cases (`SYN-01`–`SYN-04`) are retired ahead of optional v2 Library Sync (`#370`). New repeatable v2 sync cases start at `SYN-05`. The general release qualification lock (`MAC_REAL_ICLOUD_QUALIFIED = false`) keeps real Apple iCloud locked off in stable releases, RC builds, ordinary developer and unsigned builds, and all Windows builds (including Windows Nightly). Signed regular Mac Nightly builds (`arm64` and `x64`) expose optional **Settings → Library Sync** (off by default) via the narrow `macos-nightly-icloud` build-time opt-in with native signature, entitlement, provisioning-profile, and Nightly-version enforcement; full signed qualification in `iCloud.com.wycstudios.quill` (`SYN-06`–`SYN-10`) and Mac ↔ iPhone (`SYN-11`) remain open. In `dev`, `SYN-06`–`SYN-10` may be rehearsed only with the non-default `sync-local-test-backend` development build against isolated disposable homes and synthetic local containers, and any simulated run must be recorded separately from signed iCloud qualification.

#### Signed two-Mac qualification procedure (Mac Studio and MacBook Pro)

1. Run `SYN-05` separately as the **default-disabled control check** on ordinary disabled builds (`MAC_REAL_ICLOUD_QUALIFIED = false`, dev Mac, unsigned builds, and Windows) to verify local-only schema-014 upgrade, identity preservation, zero sync traffic, zero outbox rows, and no Library Sync UI. Do not run `SYN-05` against an enabled signed qualification candidate.
2. Prepare a separate clean macOS test user on **Mac Studio** and a separate clean macOS test user on **MacBook Pro**. Never run signed qualification in a personal macOS account or against a personal Quill library.
3. Sign both clean test users into **one shared dedicated test Apple Account** with iCloud Drive enabled. Never sign in with a personal Apple Account.
4. Install **matched signed Mac Nightly builds** (or matched signed qualification builds) on both Macs. Ordinary public nightlies share the `com.wycstudios.quill` data directory with stable builds, so never run qualification against a personal library; in ordinary stable/RC builds, carrying the iCloud entitlement and embedded provisioning profile alone does **not** activate sync while `MAC_REAL_ICLOUD_QUALIFIED = false`. Verify before testing that both Macs run the exact same signed qualification candidate commit and version.
5. **Stop conditions (abort immediately before clicking Check iCloud, binding, or uploading):** stop and do not proceed if (a) the ubiquity container resolves to anything other than `iCloud.com.wycstudios.quill` inside the clean test user's account or already contains unexpected non-test files, (b) the app's local data root is anything other than the clean test user's isolated `~/Library/Application Support/com.wycstudios.quill` (or contains personal library data), (c) macOS reports the wrong Apple Account, a signed-out state when expecting the test account, or an unexpected account change, or (d) the signed qualification candidate is disabled (`library_sync_get_status` reports `controlsEnabled: false` / `pending_qualification`, Library Sync is absent in Settings, or `--probe-icloud-container` refuses or fails).
6. Verify **signed normal startup** first on a clean unlinked test profile: launch the signed candidate, open Settings, confirm local reading works offline with zero cloud sync writes before clicking Check iCloud. Then run `SYN-06` through `SYN-09` using **clean unlinked profiles** for the fresh create/join scenarios with corpus files 01 and 05, and reset to **separate clean unlinked profiles** (and clean test container state) before running `SYN-10` with synthetic legacy fixtures so bound v2 history does not bleed across scenarios. Record exact candidate SHA, macOS versions, container observations, failures, retries, and teardown under `docs/tests/runs/`.
7. **Mac ↔ iPhone qualification is separate.** Passing Mac Studio ↔ MacBook Pro qualifies only Mac ↔ Mac. Qualifying Mac ↔ iPhone (`SYN-11`) requires its own compatible signed/TestFlight iPhone build with verified cross-format reader support and separate paired device runs.

| ID | Tier | Platforms | Env | Check |
|---|---|---|---|---|
| SYN-01 | full | mac | jason | Retired (#370 M1): legacy iCloud sync removed ahead of v2 Library Sync (#370). |
| SYN-02 | full | mac | jason | Retired (#370 M1): legacy iCloud sync removed ahead of v2 Library Sync (#370). |
| SYN-03 | full | mac | jason | Retired (#370 M1): legacy iCloud sync removed ahead of v2 Library Sync (#370). |
| SYN-04 | full | mac | jason | Retired (#370 M1): legacy iCloud sync removed ahead of v2 Library Sync (#370). |
| SYN-05 | full | mac, win | dev | Local-only default build and platform guard: upgrade a populated schema-014 library offline, verify `device.json` identity and local books/highlights survive restart, confirm zero provider traffic and zero outbox rows (`sync_dirty_revisions`) on a never-linked library, and verify no Library Sync UI appears on ordinary disabled Mac builds or Windows. |
| SYN-06 | full | mac | signed | Explicit discovery, consent, single-library create/join, and two-way round trip: confirm zero cloud writes before clicking Check iCloud and acknowledging unchecked provider-managed storage disclosure `quill.sync.provider_managed.no_quill_e2ee.v1`; verify no library IDs, display codes, or library pickers appear in Settings; create on Mac A (`Documents/v2/libraries/default/`) and join the same single library on Mac B (covering empty-Mac and populated-Mac previews) with corpus 01 (EPUB) and 05 (PDF); exercise LIB-06–09, RDR-06–07, VOC-01, AI-04, and MCP-02 in both directions; restart both Macs and confirm identical book/cover SHA-256 digests, projections, zero pending counts, and zero uploads across repeated idle and redelivery cycles. |
| SYN-07 | full | mac | signed | Concurrent offline edits, conflicts, and deletion survival: repeat competing reading positions (including Finished vs offline page turn and equal-percentage distinct locators), competing highlight notes (including cleared note + independent color), and delete-versus-edit survival in both reconnect orders; verify open readers do not jump on arrival, stale confirmation tokens fail closed, explicit Keep preserves ancestors across child deletion, and resolved states converge after both devices restart. |
| SYN-08 | full | mac | signed | Interrupted transfers, delayed acknowledgement, repair, and resource pauses: verify local edits alone never advance Last Verified Sync while uploads remain unconfirmed; interrupt downloads and verify pending/failed book and missing-cover states recover independently without opening closed reader windows; reject corrupt bytes and repair missing local files/covers without wiping the library; verify offline, low-space, and quota pauses recover cleanly via Retry across restarts. |
| SYN-09 | full | mac | signed | Account isolation, simultaneous creation vs older duplicate folders, missing bound library, and disconnect: verify sign-out or Apple Account change pauses sync and invalidates stale callbacks; confirm two Apple Accounts both using `default` never share history or consent, blocking switches with retained local sync history and writing zero bytes to the foreign destination even when pending edits are empty; verify a sole pre-existing legacy ID (e.g., `lib-abcdef012345`) is reused in place without creating `default`, and a missing previously bound library fails closed instead of creating a fresh library; cover two distinct concurrency/duplication cases — (a) **updated clients simultaneous empty creation**: both target `default`, stale preview caught before confirmation fails closed and refreshes into a join, and independent publications before mutual visibility retain both per-device writers under `default/` with zero competing folders or discarded edits, and (b) **older client duplicate folder**: when `default` and a second v2 folder (e.g., `lib-abcdef012345`) both exist, first connection blocks with no picker or codes, explicit selection or pending retries cannot bypass it, active sync pauses cloud writes, deletions, and pruning with zero mutation to either remote tree, and local edits survive restart; confirm Disconnect warns on pending work, retains local books/edits/history, leaves remote iCloud untouched, and allows original-account return only with fresh unchecked consent. |
| SYN-10 | full | mac | signed | Legacy recovery, local-only copy-back, guarded rollback, and stale-device join: launch with legacy evidence and verify zero cloud calls on startup, Settings entry, or Later; inspect read-only and verify one-time local copy-back restores readable EPUB/PDF originals with zero cloud writes and leaves sync off; verify guarded rollback succeeds when clean and refuses when stale after a newer local edit; migrate legacy library to v2 (`default` when no v2 library exists, or sole existing v2 library ID reused in place), join a stale device holding 20% progress against migrated 80%, one deleted book, and one offline highlight, and confirm 80%, no resurrection, exactly one offline highlight, and untouched legacy originals. |
| SYN-11 | full | mac | jason | Mac ↔ iPhone paired interoperability (qualified separately from Mac ↔ Mac): between compatible qualified signed Mac and iPhone builds, round-trip EPUB ranges, PDF page/rectangle/multi-page locators and bookmarks, recolor, missing cover, and a final real page turn without initial-layout echo or raw locator/ID rewrites; verify conflicts, legacy baseline reuse, and that older legacy clients cannot alter the v2 library; confirm both peers match after restart. |

### Measurements

Recorded, not pass/fail; a large regression is raised with Jason before release. A debug build is not representative, so sizes come from the release artifacts and the rest run in the signed environment.

| ID | What |
|---|---|
| MEAS-01 | Installed app size, and download size per platform |
| MEAS-02 | Memory at idle with the library open, and with one EPUB and one PDF open |
| MEAS-03 | Cold start time to a populated library |

## Automation

Live cases run by hand or through computer use. Adding Electron automation with an Auto column naming the test that covers each case remains a follow-up; automated coverage must not be inferred from the shell migration. Rendering quality, PDF selection feel, native window chrome, signed builds, upgrades and sync stay with computer use.

## Recording a run

Feature and bug-fix QA runs use `docs/tests/runs/<issue>-<slug>-<platform>.md`, matching the spec/brief slug. Append retries on the same issue to that file so parallel missions do not share a dated log. Full regression and release runs use `docs/tests/runs/YYYY-MM-DD-<platform>.md`; a second such run on the same day adds its own block. Platform is `mac`, `win` or `both`. Existing records keep their names. A run records:

- the candidate: commit, build, shell, environment, and what the run is for, such as a release or a #327 mission
- one row per selected case and platform: the ID, the result and its reason. A result is Passed, Failed, Blocked (a prerequisite was missing) or Skipped (outside the run's scope).
- any setting a case changed, its backup, and confirmation it was restored
- the measurements, when taken

Screenshots stay outside the repo, at a path the record names. Every failure has one, and so does every pass that differs from the run it is compared with. A failure keeps its row after it is fixed; the rerun is a new row. Keep API keys, account names and private book content out of the record.

## Changing the suite

IDs are stable and never reused. Add a case with the next unused number in its area. A case whose expectation changes is retired, keeping its row with the reason and its replacement, and the new expectation gets a new ID. A feature's lasting live checks are added here in the release's docs sweep.
