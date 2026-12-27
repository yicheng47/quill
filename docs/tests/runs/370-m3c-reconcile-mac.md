# #370 M3c offline reconciliation QA on macOS

## 2026-12-27 · Reviewed candidate on the temporary M3b base

**Verdict.** NO REMAINING MUST-FIX QA ISSUES. Every selected offline check passed.

**Candidate.** `5bd7b495702e83b5cdc280870b0f3be5a02887e1`, tree `f1903a83902fc27284275a509ddbd914ac730aaa`, on `feat/370-m3c-reconcile` in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-370-m3c-reconcile`. Temporary base `0cb3b73a3b105cfbcfa284c40dd684287d9f1494`. The worktree was clean before and after testing, prior to adding this record. QA used macOS 26.6.2 (25G83) on arm64, Rust and Cargo 1.97.1, disposable SQLite databases and the in-memory simulated provider.

| Check | Result | Observations and evidence |
| --- | --- | --- |
| Migration 017 and dormant production behavior | Passed | Fresh and populated schema 16 databases reached schema 17 with their existing history and rows intact. Schema 16 rejected reconciliation, and production runtime rejected the draft mode. An independent probe forced a late index-name collision during migration of a populated schema 16 database. A separate connection still saw schema 16, zero new tables and the original book, cover bytes and legacy journal row. Clearing the collision and retrying reached schema 17 with three empty reconciliation tables, inactive capture and the original data intact. [Upgrade and guard checks](../../../crates/quill-core/src/sync/reconcile/tests.rs#L415) |
| Bidirectional exchange, transactions and concurrency | Passed | Independent replica writers converged durable history, reading positions, notes, chat order and previews, bookmarks, collections, vocabulary counts and book and cover bytes. Duplicate and reversed listings, restart, disconnected deletes, competing edits and Keep choices preserved the expected results. An injected projection failure rolled back history, visible rows, receipts and downloads together. Independent MCP write connections exercised missed `.mcp-notify` recovery and edits racing metadata or blob reads. An additional probe seeded one EPUB and one PDF on each writer and checked all four file payloads and visible rows on both replicas, equal durable state and zero idle GETs or PUTs. [Exchange](../../../crates/quill-core/src/sync/reconcile/tests.rs#L545) · [MCP and missed notification](../../../crates/quill-core/src/sync/reconcile/tests.rs#L842) · [Receive transaction](../../../crates/quill-core/src/sync/reconcile/tests.rs#L2876) |
| Downloads, restart, cancellation and repair | Passed | Fault injection exercised all five install boundaries, with a database reopen and successful retry each time. Recovery after atomic rename required no second blob transfer. Corrupt, omitted and unavailable bytes prevented premature success. Retry restored a damaged file, a missing cover and a damaged visible row after a verified receipt. The checks also covered durable cancellation, mid-download edit and delete, staged-file tampering with an existing copy, affected IDs, and path ownership and case aliasing. Stale account callbacks, account changes during download and foreign-library queue references could not write across the binding. [Install boundaries](../../../crates/quill-core/src/sync/reconcile/tests.rs#L1462) · [Repair and failed confirmation](../../../crates/quill-core/src/sync/reconcile/tests.rs#L1569) · [Stale binding](../../../crates/quill-core/src/sync/reconcile/tests.rs#L1012) |
| Partial visibility, compatibility, forks and pruning | Passed | Incomplete or omitted newer generations preserved a writer's verified state. A healthy writer still progressed when a peer's newer generation was incomplete. Unsupported format and protection mode paused reconciliation. Direct, relayed and same-number forks, stale manifest reads and a restored database preserved staged history and pending edits. Pruning kept the newest three confirmed generations, staged work, other writers, shared blobs and deletion markers, and deferred under incomplete listings or changed account binding. A clean third library joined after pruning and reconstructed the visible library and readable files. [Partial visibility](../../../crates/quill-core/src/sync/reconcile/tests.rs#L1341) · [Same-number fork](../../../crates/quill-core/src/sync/reconcile/tests.rs#L4067) · [Pruning and third replica](../../../crates/quill-core/src/sync/reconcile/tests.rs#L1160) |
| Transfer efficiency on 359 synthetic books | Passed | Initial receive installed 359 book files and 359 covers. A page turn transferred one reading-state chunk and one manifest, reusing book, cover, chat, catalog and annotation bytes. A note edit transferred one annotation chunk and one manifest. Idle checks used two listings per replica and transferred zero bytes. [Benchmark and assertions](../../../crates/quill-core/src/sync/reconcile/tests.rs#L2069) |
| App and live transport qualification | Skipped | This handoff was limited to offline engine validation on macOS. Desktop launch and lifecycle integration, signed builds, real iCloud accounts and paired devices, Windows filesystem behavior and the rebased integration candidate are outside this run. |

### Simulated provider requests and payload bytes

| Operation | Total | PUT | GET | HEAD | LIST | Confirm | Delete | PUT bytes | GET bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Initial publish | 4,410 | 742 | 0 | 719 | 4 | 2,945 | 0 | 842,016 | 0 |
| Initial receive | 744 | 0 | 742 | 0 | 2 | 0 | 0 | 0 | 842,016 |
| Page-turn publish | 12 | 2 | 0 | 0 | 4 | 6 | 0 | 244,046 | 0 |
| Page-turn receive | 4 | 0 | 2 | 0 | 2 | 0 | 0 | 0 | 244,046 |
| Note-edit publish | 12 | 2 | 0 | 0 | 4 | 6 | 0 | 163,121 | 0 |
| Note-edit receive | 4 | 0 | 2 | 0 | 2 | 0 | 0 | 0 | 163,121 |
| Idle, per replica | 2 | 0 | 0 | 0 | 2 | 0 | 0 | 0 | 0 |

### Commands and evidence

```sh
export CARGO_NET_OFFLINE=true
cargo test -p quill-core --lib sync::reconcile:: -- --nocapture
cargo test -p quill-core sync::
cargo test --workspace
cargo clippy --workspace -- -D warnings
git rev-parse HEAD:crates/quill-core/src/sync/fixtures HEAD:crates/quill-core/src/sync/format_fixtures/v2_draft
git diff --exit-code 0cb3b73..HEAD -- 'crates/quill-core/migrations/00*' 'crates/quill-core/migrations/01[0-6]*' crates/quill-core/src/sync/fixtures crates/quill-core/src/sync/format_fixtures/v2_draft
git diff --check 0cb3b73..HEAD
```

The focused run passed 24 tests, the sync suite passed 148, and the workspace passed 411 with one existing ignored test, `ai::codex::tests::live_installed_codex`. Clippy and diff checks passed. Migrations 001–016 were unchanged, and the fixture trees matched `17ab234b180a4aaf11659f6def6deb8812e9d978` and `06313e054b4ac69b6f58e03052b56bc5d4e55d4f`. The Cargo tests reused compiled artifacts and a pre-existing PDFium library. Cargo replayed the cached PDFium build warning.

The independent migration probe's first build failed because it referenced a test-only helper. The corrected probe used the public `Db::init` path and passed. No candidate test failed. Injected provider, migration and installation failures were observed before the intended retries. Installation interruptions were exercised through fault boundaries followed by database reopen. Real iCloud transport, host lifecycle, hard power loss and live device behavior were not exercised.

Raw logs and the independent probe scripts are preserved on the QA Mac under `/tmp/quill-370-m3c-qa-5bd7b49.BYWLCl/`. The additional probes are repeatable from the tested worktree after the workspace test build by invoking `run-migration-probe.zsh` and `run-bidirectional-probe.zsh` by their absolute paths. Their disposable databases were cleaned up.

## 2026-12-28 · Integrated candidate on #384 and #382

**Verdict.** NO REMAINING MUST-FIX QA ISSUES. All selected offline and Mac development checks passed.

**Candidate.** Reviewed `be994b04c4ac5682004017a38be7876d993f2b93`, tree `64e06e57256dbb730d6926fa64fb28b76613be4f`, on `feat/370-m3c-reconcile` in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-370-m3c-reconcile`, over `235351d7d207480a08941940faeca5a2f3c8ad83`. The worktree was clean through teardown. QA used macOS 26.6.2 (25G83) arm64, Quill 2.0.0, Electron 45.3.3, Node 25.9.0, Rust and Cargo 1.97.1, and Python 3.9.6. The initial app launch used `make dev`. Subsequent launches used `node_modules/.bin/electron-vite dev` with the same candidate addon and MCP binary. Each launch used a disposable child-process home for Electron, Chromium, the library, logs and any client config paths. The development renderer used `localhost:1430`.

| Check | Result | Observations and evidence |
| --- | --- | --- |
| Offline integration and fixture preservation | Passed | The focused run passed 24 tests, sync passed 156, and the workspace passed 420 with one existing ignored Codex test. Clippy with warnings denied and the diff checks passed. Independent rollback and bidirectional EPUB/PDF probes repeated successfully. The full simulation covered two independent writers, restart and every install interruption, duplicate or obscured objects, incompatible generations, concurrent writes, restored writers and a third library joining after pruning. Migrations 001–016, both pinned fixture trees, and the integrated iCloud probe files matched the base. `reconcile.log`, `sync.log`, `workspace.log`, `clippy.log`, `migration-rollback.log`, `bidirectional.log`, `git-identities.txt`. |
| APP-01 · Fresh profile and restart | Passed | The first development launch applied migrations 001–017. Restart opened the empty library with no migration and an identical database snapshot. Capture stayed inactive, all ten publication and reconciliation tables stayed empty, and neither transfer staging directory appeared. `02-fresh-library.png`, `03-fresh-restart.png`, `fresh-launch.log`, `fresh-restart.log`, `fresh-before-restart.json`, `fresh-after-restart.json`. |
| APP-01 · Populated schema 16 upgrade, restart and dormant transfers | Passed | Startup applied only 017. A read-only SQLite connection verified the three new tables, the implemented `idx_sync_download_queue_status` index, the preserved writer identity and install token, the book and cover bytes, the legacy journal row, the vocabulary count of seven and all visible and captured chat records. Restart applied no migration. Snapshots immediately before and after restart matched, including the new local edits. All ten transfer tables stayed empty and no transfer staging directories appeared throughout. `05-v16-library.png`, `29-v16-restart-home.png`, `v16-launch.log`, `v16-restart.log`, `v16-before.json`, `v16-upgraded.json`, `v16-before-restart.json`, `v16-after-restart.json`. |
| LIB-01, LIB-02 and LIB-08 · Imports, covers and metadata | Passed | The native picker imported a synthetic EPUB, a text PDF and an image-only PDF. Library cards displayed their titles, authors and covers. The migrated book's changed title and author persisted across a full restart. File hashes matched all five synthetic sources after the MCP addition and restart, and each book had cover bytes. `09-import-picker.png`, `14-library-imports.png`, `23-metadata-edit.png`, `30-library-after-restart.png`, `v16-after-restart.json`. |
| RDR-01 and RDR-04 · EPUB and PDF rendering and resume | Passed | EPUB advanced from Chapter 1 to Chapter 2 and resumed there on reader reopen and full app restart. The footer displayed 15% on reopen, while SQLite retained progress 14 and the same saved CFI. The text PDF advanced from pages 1–2 to pages 3–4 and resumed at both reopen points with `pdf:v1:p3` saved. The image-only PDF rendered its checkerboard pages. `15-epub-open.png` through `22-scanned-pdf-open.png`, `31-epub-after-app-restart.png`, `32-pdf-after-app-restart.png`, `v16-after-reader-reopens.json`. |
| AI-05 · Seeded chat order and last-message preview | Passed | The local chat with equal timestamps displayed its two messages in ID order, and Home preview matched the last message. The captured chat followed `msg_order` despite earlier timestamps on the replies. Tied captured orders used message ID for the display order and selected the same last message for the Home preview. Both orders and the local preview persisted after restart. This used seeded conversations with no AI requests or account sign-in. `05-v16-library.png`, `06-chats-list.png`, `07-local-chat.png`, `08-local-preview.png`, `29-v16-restart-home.png`, `33-local-chat-after-restart.png`, `34-captured-chat-after-restart.png`. |
| MCP-02 · Standalone write gate, notification and restart | Passed | The disposable profile's default-off gate returned `-32600` for a fresh standalone session attempting `add_book`. Enabling the gate allowed a separate session to import the synthetic EPUB. `.mcp-notify` appeared, and the already-open library displayed the book without navigation or reload. The gate was restored to off. The book persisted after restart with all transfer tables still empty. `24-mcp-off.png` through `28-mcp-restored-off.png`, `30-library-after-restart.png`, `mcp-denied.jsonl`, `mcp-allowed.jsonl`, `mcp-notify-stat.txt`. |
| Signed runtime, real provider, live devices and Windows | Skipped | This run used the simulated provider and the disposable Mac development app. It did not exercise iCloud, signed builds, real accounts or devices, Windows, production sync startup, physical power loss, or the full product regression suite. |

### Integrated transfer benchmark

Payload bytes are the same on publish and receive for each operation. Request counts include listings, confirmation, and metadata operations in the simulated provider.

| Operation | Publish requests | Receive requests | Total bytes per direction | Manifest bytes | Chunk bytes | Blob bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Initial sync, 359 books | 4,410 | 744 | 842,016 | 162,270 | 456,518 | 223,228 |
| One page turn | 12 | 4 | 244,046 | 162,270 | 81,776 | 0 |
| One note edit | 12 | 4 | 163,121 | 162,270 | 851 | 0 |
| Idle per replica | 2 | 2 | 0 | 0 | 0 | 0 |

Initial metadata chunks comprised 351,680 catalog bytes, 81,732 reading-state bytes, 808 annotation bytes and 22,298 chat bytes. Page-turn transfer contained only the manifest and reading-state chunk. Note-edit transfer contained only the manifest and annotation chunk. Both edits used two PUTs to publish and two GETs to receive. An idle pass used two listings and zero GETs or PUTs. The full request breakdown and the payload split for both directions are in `reconcile.log`.

### Commands, retries and teardown

The Rust commands and checks above were repeated on the integrated head with `CARGO_NET_OFFLINE=true` and `235351d..HEAD` as the diff range. The first launch used `make dev` with the child process's home and `CFFIXED_USER_HOME` set to the fresh disposable profile. Restart used the same overrides and the same compiled addon and debug `quill-mcp`. The populated profile was generated from migrations 001–016 and synthetic fixtures in `prepare-v16.py`. The independent reads used `snapshot.py`, which checks SQLite integrity and transfer state and hashes books and covers. The standalone checks used `mcp-probe.py denied` and `mcp-probe.py allowed` against the populated disposable profile.

No candidate check failed. Native picker paste did not replace its remembered location, so QA used direct native typing to enter the exact scratch path. The computer-use connection stalled after the text PDF import. Resetting the connection recovered the same candidate window and confirmed the import had completed. The queue index is `idx_sync_download_queue_status`, correcting the name in the handoff. Initial and integrated failures and retries remain in their respective records.

Evidence is in `/tmp/quill-370-m3c-qa-be994b0.WJPzIx/` on the QA Mac. QA quit the development instance and verified its Electron, Vite and MCP processes exited and TCP port 1430 was free. The ordinary development library, Chromium and log directories retained their device and inode numbers and modification times. Both disposable homes were removed after preserving the logs, read-only snapshots, screenshots and fixture generators. No real MCP client registrations were changed. `teardown.txt`, `build-sha256.txt`.
