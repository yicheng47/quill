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
