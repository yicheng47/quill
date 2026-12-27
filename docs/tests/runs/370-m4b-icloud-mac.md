# #370 M4b macOS iCloud adapter and worker QA

## 2026-12-28 · First reviewed candidate

**Verdict.** RDR-01 failed. Offline integration, development startup, synthetic host resume, and MCP wake passed. RDR-01 requires a reviewed fix and a live rerun.

**Candidate.** `7ba7807e360788180f63e054e82e5f50276ab04a` (tree `a85c664f73372da02bac4c393bea1c4b9cb85558`) on `feat/370-m4b-icloud` in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-370-m4b-icloud`. Clean worktree at build and at shutdown before writing this record. Base `38d83ea3bed600ce1b6a2a21e1cac5bc8720c71e`. macOS 26.6.2 (25G83), arm64, Electron 45.3.3, Rust 1.97.1, Node 25.9.0. Logs, screenshots, accessibility transcripts, scripts and the disposable fixture are under `/tmp/quill-m4b-qa.zA9J2k/`. Every QA run used a disposable home and synthetic data.

| Check | Result | Observation and evidence |
| --- | --- | --- |
| RDR-01 immediate quit and reopen. Covers local reading-position durability through host shutdown. | **Failed** | Opened the QA EPUB at chapter 1, clicked Next page and confirmed chapter 2 at 13%. Clicked Next page again and started native Cmd-Q 115 ms after starting the click. The process exited. The closed database still had progress 0 and a NULL locator. On relaunch the EPUB reopened at chapter 1, 0%. Even with time to settle, keyboard paging and a contents jump left the database at 0%. A separate observed turn to chapter 6, 63%, invoked `update_reading_progress` with CFI `epubcfi(/6/12!/4,/2,/4/1:36)` and `initialLayout: true`. The successful IPC reply left the database at 0% with a NULL locator. The trace points to relocation classification in `src/pages/Reader.tsx:1037` and its layout-only handling in `crates/quill-core/src/commands/books.rs:830`. QA did not run a baseline comparison. See `10-reader-before-final-turn.png`, `quit-timing.txt`, `first-quit.txt`, `12-reader-position-lost.png`, `13-control-chapter-two.png` through `16-control-observed-next.png`, `control-position.txt`, and `position-ipc.txt`. |
| Injected adapter and worker lifecycle. Covers retries, native adapter boundaries, and exchange via the provider-managed format. | Passed | 29 focused checks passed. Two independent SQLite libraries exchanged EPUBs, PDFs, notes and covers and verified digests. Checks covered staged versus confirmed upload, placeholders and evictions, coordinator errors, corruption, quota and offline retry, cancellation, account changes and stale callbacks, siblings and pruning safety, mode mixing, lost MCP notifications, restart, coalescing and bounded shutdown. Temporary-file Foundation coordination and synthetic observer tests ran locally. The namespace checks used `Documents/v2/libraries/`, created a missing Documents directory and preserved legacy siblings. The disabled boot tests asserted zero simulated backend activity. See `icloud.log`. |
| Provider-managed interoperability. Covers byte and semantic compatibility separately from signed-device qualification. | Passed | 16 format checks passed. The Rust reader verified 13 Swift objects, raw UTF-8, six blob references, writer history and projection, and merged state and projection in both writer orders with replay. QA compared the imported fixture against `git archive` of iOS tree `67544d1c882d1adbec7198d199437ebf8115384f` at `84bdf1fd9dd4809b51d13854e3226673c4d9b346`, with byte-identical fixture files. The test also reconciled the Swift fixture through the injected adapter. Desktop fixture tree remained `9ad9b3a8f63f905176a804a1856f92cb1d146f5c`. Draft fixtures and migrations 001–017 were unchanged. The operator separately recorded the reverse Rust-to-Swift fixtures passing on iOS #46. See `candidate.txt`, `format.log`, and `icloud.log`. |
| Native and Electron bridge. Covers safe lifecycle hooks in disabled development mode. | Passed | Built the macOS native addon and MCP executable. All four native bridge tests and the focused Electron resume test passed. See `native-build.log`, `node.log`, and `electron-core-test.log`. |
| APP-01 development startup and host resume. Covers dormant startup and live listener delivery. | Passed | The unpackaged app initialized schema 17 in the disposable development root, opened onboarding, and reached Home and Library. Settings presented no sync enabler. At the verified QA Electron PID, a loopback main-process inspector delivered a synthetic `resume` to the actual registered `powerMonitor` listener. The window remained responsive and capture was inactive with zero destinations, staged objects or dirty revisions. Startup logs had no iCloud or ubiquity activity. Zero backend calls were asserted in the injected tests. Physical system sleep and wake were deferred. See `startup.log`, `01-startup.png`, `02-onboarding-skipped.png`, `03-after-resume.png`, and `resume.log`. |
| MCP-02 local mutation and wake. Covers standalone notification forwarding while sync is dormant. | Passed | With write access off the QA MCP call was refused. Enabled only the disposable app’s MCP write preference, opened a fresh stdio client, and imported one synthetic EPUB. A `.mcp-notify` file was written and the open Library changed from zero to one book without a restart or reload. Restored the preference to off and restored the original absent override after close. Capture stayed inactive with zero destinations, staged objects and dirty revisions. See `04-mcp-disabled.png` through `08-mcp-restored.png`, `mcp-refused.log`, `mcp-accepted.log`, `mcp-notify.txt`, `after-mcp-db.txt`, and `teardown.txt`. |
| Signed runtime, real iCloud and paired devices. | Skipped | Deferred release qualification on matching signed nightlies on the Mac Studio and MacBook Pro includes actual container discovery, native coordination and query behavior with iCloud, account changes, interrupted transfers, two-Mac exchange, and Mac-to-iPhone exchange. The gate stays in the M4b plan. |
| Windows runtime and CI. | Skipped | Live Windows is outside this QA run. The mission still requires green macOS and Windows CI after the PR opens. |

### Simulated transport on 359 books

| Operation | PUTs | PUT bytes | Peer GETs | Peer GET bytes |
| --- | ---: | ---: | ---: | ---: |
| Initial library | 742 | 829,948 | 742 | 829,948 |
| Ten-turn burst, final progress 50 | 2 | 248,501 | 2 | 248,501 |
| Isolated turn | 2 | 248,504 | 2 | 248,504 |
| One highlight note | 2 | 167,581 | 2 | 167,581 |
| Three idle passes | 0 | 0 | 0 | 0 |

The isolated turn published a 166,716-byte manifest and an 81,788-byte reading-state chunk. The note published a 166,716-byte manifest and an 865-byte annotation chunk. No unchanged binary objects uploaded during edits or idle. Across the three idle passes, each replica made 168 local listing/hash reads totaling 6,236,232 bytes. These are local filesystem reads. See `icloud.log`.

### Commands and evidence

```sh
qa_dir=/tmp/quill-m4b-qa.zA9J2k
export HOME="$qa_dir/home" CARGO_HOME=/Users/jason/.cargo RUSTUP_HOME=/Users/jason/.rustup CARGO_NET_OFFLINE=true
cargo test -p quill-core --lib sync::icloud:: -- --nocapture
cargo test -p quill-core --lib sync::format::
cargo test -p quill-node
npm test -- electron/main/core.test.ts
git diff --exit-code 38d83ea..HEAD -- crates/quill-core/migrations crates/quill-core/src/sync/fixtures crates/quill-core/src/sync/format_fixtures/v2_draft
git diff --check 38d83ea..HEAD
export CFFIXED_USER_HOME="$qa_dir/home"
npx --no-install napi build --manifest-path crates/quill-node/Cargo.toml -o crates/quill-node --dts index.d.ts
cargo build -p quill-mcp
export TMPDIR="$qa_dir/tmp"
npm run electron:dev -- --inspect 49637
node "$qa_dir/resume.mjs" 63156
python3 "$qa_dir/mcp-check.py" refused
python3 "$qa_dir/mcp-check.py" accepted
# Native Next page, then Cmd-Q. Relaunch with the same disposable home.
npm run electron:dev -- --inspect 49637
node "$qa_dir/observe-progress.mjs" 67546
```

QA used native app controls for onboarding, library navigation, changing and restoring MCP write access, opening the reader, moving pages, and quitting. The inspector was limited to loopback, verified the QA PID, unpackaged runtime and disposable paths, then injected host resume and observed one later navigation’s progress IPC. The first inspector script rejected `/tmp` versus `/private/tmp` before sending an event. The retry compared canonical paths and passed. Schema verification used the app’s `schema_version` table after an initial query used the wrong table name. Both QA Electron instances exited and ports 1430 and 49637 were free after testing. The reusable fixture and evidence are retained separately from the installed application.

### Earlier failures and fixes

- Tests on `f490669` booted with `is_dev: false` under real HOME, and the packaged MCP repair path rewrote the Quill launch commands in `~/.claude.json` and `~/.codex/config.toml`. The operator reported restoring both commands. The revised test helper uses `is_dev: true`, and QA reran the regression against sentinel entries for both formats under a disposable home. The regression passed. QA made no edits to personal configuration.
- The early adapter targeted the container root and then `v2/`. `2bcf982` adopted the cross-client Documents scope and guarded against symlink and legacy-path reuse. The revised namespace regression passed.
- Review found races across worker preflight, teardown and status updates, including stale `cleanup_aborted_attach` status clearing. The final candidate exercised blocked attach and disconnect, stale callbacks, bounded teardown and overlapping reattach refusal. The activation regression also passed after `7ba7807` replaced the flaky UUID-prefix substring assertion, which could collide with a 1-in-16 hexadecimal prefix.

## 2026-12-28 · RDR-01 retry after reader fix

**Verdict.** NO REMAINING MUST-FIX QA ISSUES. RDR-01 passed on the reviewed fix. The initial RDR-01 failure remains recorded above.

**Candidate.** `f832c5294824dcc010a80b34bb38d5fbf38aabaf` (tree `ee12f479552f6f23a35a2c1c57f86c0110d6ff90`) on the same branch, host and worktree. The only untracked file was this QA record. The net code delta was limited to the reader and its tests. QA reused the verified native artifacts, the disposable home and the same eight-chapter EPUB with its initial 0% and NULL locator. The affected reader path was retested. The earlier adapter, format, startup, resume and MCP passes carry forward.

| Check | Result | Observation and evidence |
| --- | --- | --- |
| RDR-01 immediate quit and reopen. Covers the one-page EPUB chapter transition that failed in the first candidate. | Passed | Started at chapter 1, turned to chapter 2 at 13%, clicked Next page again, and started native Cmd-Q 88 ms after starting the click. Electron exited normally. The closed database held 25% and `epubcfi(/6/6!/4,/2,/4/1:36)`. After relaunch, Home showed 25% and Continue reading reopened chapter 3 of 8 at 25%. The next normal quit preserved the same locator. Both QA launch commands exited with status 0 and ports 1430 and 49637 were clear after shutdown. See `18-retry-chapter-one.png`, `19-retry-chapter-two.png`, `retry-quit-timing.txt`, `retry-first-quit.txt`, `20-retry-relaunched.png`, `21-retry-position-restored.png`, and `retry-teardown.txt`. |

```sh
qa_dir=/tmp/quill-m4b-qa.zA9J2k
export HOME="$qa_dir/home" CFFIXED_USER_HOME="$qa_dir/home" TMPDIR="$qa_dir/tmp"
export CARGO_HOME=/Users/jason/.cargo RUSTUP_HOME=/Users/jason/.rustup CARGO_NET_OFFLINE=true
git rev-parse HEAD 'HEAD^{tree}'
git diff --quiet 7ba7807..HEAD -- Cargo.lock crates electron
git diff --check 7ba7807..HEAD
npm run electron:dev -- --inspect 49637
# Native Continue reading, Next page, Next page, Cmd-Q.
sqlite3 -readonly "$HOME/Library/Application Support/com.wycstudios.quill-dev/quill.db" "SELECT title,progress,current_cfi FROM books;"
npm run electron:dev -- --inspect 49637
# Native Continue reading, verify chapter 3 of 8 at 25%, then Cmd-Q.
```

Evidence is in the first run’s directory, including `retry-candidate.txt`, `retry-startup.log` and `retry-relaunch.log`. The MCP override remained absent, capture stayed inactive, and no sync destinations or staged objects appeared. Signed Mac runtime and iCloud, physical paired-device qualification, and live Windows remain outside the local pass. The required macOS and Windows PR CI checks are separate.
