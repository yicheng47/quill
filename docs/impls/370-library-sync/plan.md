# 370 — Library sync implementation tasks

[Tracking issue](https://github.com/yicheng47/quill/issues/370) · [Reviewed architecture and merge rules](../370-library-sync.md) · [Regression suite](../../tests/regression/README.md)

Start with **M2a**. Two offline replicas must agree on a book’s reading state and annotations before we change a real library. [M1](https://github.com/yicheng47/quill/pull/377) is complete. The proposed split is **11 desktop PRs through iCloud qualification**, three companion tasks in `quill-ios`, then a separate Google Drive release.

## Delivery order

| Workstream | Sequence | Handoff |
| --- | --- | --- |
| Shared Rust engine | M2a → M2b → M3a → M3b → M3c | Two libraries converge through a simulated provider, including after a restart. |
| Mac integration | M4a can start after M2a. M4b needs M4a and M3c. | Two signed test Macs exchange a fixture library over iCloud. |
| Recovery and UI | M5a can start after M3c alongside M4b. M5b needs both. M5c follows M5b. | A reader can join, recover, resolve conflicts and disconnect without losing local books. |
| iPhone | I1 starts after M2b. I2 and I3 follow the format and migration handoffs below. | Mac ↔ iPhone earns its own compatibility result. |
| Qualification | M6 follows M5c. Include I3 for a coordinated launch. | Approve only the tested pairings. Windows remains local-only. |
| Google Drive | M7a → M7b → M7c, after the iCloud release | Mac ↔ Windows uses the same library format and merge tests. |

Each desktop task gets one PR against `main`. Use the existing `feat/370-library-sync` worktree for M2a and include both planning documents with it. Start later branches from `origin/main` once their dependencies land. Use the task ID and slug for the branch, [brief](../briefs/README.md) and test record, for example `feat/370-m3b-publish` and `370-m3b-publish`. Keep #370 open through the Drive work.

Keep intermediate builds local-only. Until M6, exercise the new flows through test fixtures and isolated candidate builds. Gate the commands that start transfers as well as the UI. Development builds can use only a simulated provider or test directory. Signed iCloud checks require isolated macOS users or VMs and test accounts. Keep all sync off by default after M6.

## M2 — Establish the shared behavior

Before M2a, record the choices for divergent positions, note variants and delete-versus-edit in the [milestone decisions](../370-library-sync.md#decisions-by-milestone). Use the reviewed defaults as the proposed fixture expectations.

### M2a — Reading state and annotations (`merge`)

1. Under `crates/quill-core/src/sync/`, write versioned fixtures with starting records, edits on each device, delivery orders and expected results. Use fixed IDs and counters. Keep the fixture inputs readable by Swift.
2. Implement field versions, deterministic ordering and the merge of complete reading states, highlight notes and colors. Preserve unresolved variants and their histories. Use temporary libraries only. Leave production migrations, commands, iCloud and UI outside this PR.
3. Run the cases in both orders, then repeat with duplicates. Marking a 42% book finished must produce Finished at 100% with the original locator. Race that action with an offline page turn and retain both positions without mixing fields. A note and a color edit must both survive. Two competing notes must remain recoverable. A second pass produces no changes.

**Handoff.** Put the fixture tests under `sync::merge` and verify that `cargo test -p quill-core sync::merge` runs each named case without an Apple account. Include the inputs and expected outputs in the PR so the next task can extend them.

### M2b — Remaining records and deletes (`entities`)

Extend the same merge path to book metadata, bookmarks, vocabulary review counts, collections and membership, chats and ordered messages. Cover deletion of a parent and its children, missing parents and resolution of surviving edits. Include the explicit Keep action in the fixtures. Keeping a book must supersede the deletion so removing the highlight that saved it cannot later hide the book.

**Done when** three replicas converge after reordered, repeated and interrupted delivery. Include a late book after a progress update, delete versus new highlight, removal then re-add, two offline reviews and a reply from a slower clock. Compare visible data, unresolved versions, deletion markers and file references. Publish the fixture revision for I1.

## M3 — Make it durable without a cloud account

### M3a — SQLite history and every write path (`capture`)

Add the next migration and register it in `db.rs`. Preserve 001–014 and legacy rows. Implement replica identity, restore detection, counter allocation and durable local history separately from destination-specific transfers. Route desktop commands and standalone MCP writes through the same immediate transactions. Capture initial library state without missing edits in flight. Keep derived page counts and private settings out of sync.

**Done when** fresh and populated databases upgrade, a failed transaction leaves no pending edit, concurrent desktop and MCP writes have distinct versions, and a disconnected delete survives restart. Test writes made while the app is closed, unchanged positions, the last page turn before quit and edits made during initial capture. Run the full applicable regression suite for the migration with sync off. In particular, MCP-02 should still import a book into the open library.

### M3b — Format and resumable publication (`publish`)

Resolve encryption and key recovery before freezing the format. Add the provider operations needed by the simulator, a versioned manifest and object fixtures, writer-owned metadata chunks and shared immutable book and cover bytes. Implement one durable staged generation per destination, confirmation of the exact revisions uploaded, and writer rotation on conflicting remote history.

**Done when** crashes before and after each upload resume the same bytes, newer edits stay pending, a deleted unpublished import cannot stall the queue, and a remote book still downloading cannot block publishing an unrelated edit. Restore an older database and simulate a cloned writer with a conflicting generation. Neither branch may lose its edits. Hand the format fixtures to I2.

### M3c — Receive, reconcile and repair (`reconcile`)

Verify complete metadata before applying it. Commit receipts and pending downloads with the merge. Install books atomically and covers into `books.cover_data`. Add retry, cancellation, safe pruning and reconciliation on launch, resume, notifications, `.mcp-notify` and manual sync. Exercise these through a simulated provider that can delay, reorder, duplicate or corrupt objects.

**Done when** two real temporary databases round-trip an EPUB and PDF and a third can join after pruning. Stop at each install boundary and recover. Repair one missing cover without wiping the library. Refuse incompatible formats. Record bytes and requests for a 359-book initial sync, one page turn, one changed note and idle sync. Repeated idle sync publishes nothing.

## M4 — Prove iCloud on Mac

### M4a — Signed container access (`icloud-signing`)

Check the provisioning profile and container entitlement in `build/`, `electron-builder.ts` and both Mac build workflows. Add the minimal isolated opt-in probe that resolves the container through the system ubiquity API off the UI thread. Keep helpers and bundled native binaries restricted, keep production transfers off, and limit this PR to packaging, entitlement isolation, and the probe.

**Done when** local signed packaging with the staged profile embeds the profile only in the main app with exact main-only entitlements and restricted helpers/native binaries, unsigned macOS fallback and Windows builds without Apple dependencies pass in CI, development and unbundled hosts refuse production container access, simulated/injected probe checks cover success, unavailable, timeout, background execution and bounded errors without creating library files, and offline local startup passes without a startup probe. Per the 2026-12-27 decision, live signed container resolution and signed runtime startup are deferred to Jason’s later two-Mac testing (Mac Studio and MacBook Pro on matching signed nightlies) and remain explicitly unverified until run there. M2 and M3 can continue independently.

### M4b — Provider and worker lifecycle (`icloud`)

Connect M3c to iCloud through `quill-core` and the existing host lifecycle. Implement the native macOS adapter behind `SyncObjectProvider` (coordinated transfers off the UI thread, opaque account binding with native `isEqual:` equality and run-loop observation, async upload confirmation outside coordination, bounded placeholder downloads, and sibling-library discovery), the single controlled background sync worker integrated with `Core` and host lifecycle (`launch`, `resume`, periodic, remote notifications, local edit coalescing + manual flush, `.mcp-notify` and lost-notification recovery, cancellation, disconnect, and bounded shutdown), and the distinct interoperable `provider_managed` protection mode with checked-in test vectors and pre-upload disclosure contract. Keep automatic real transfers unreachable in UI, renderer commands, environment overrides, or URLs, preserve development refusal and disabled-by-default startup, keep Windows local-only with zero Apple dependencies, and leave first-time join and legacy data to M5a.

**Local acceptance (M4b PR gate).** Native macOS Foundation code compiles cleanly and Windows builds carry zero Apple dependencies. Offline/injected integration tests over real temporary SQLite libraries and disposable container directories exercise the same `IcloudProvider` and `SyncWorker` paths in `provider_managed` / `Production` mode: bidirectional EPUB, PDF, highlight notes, and covers with verified digests; independent local staging vs upload confirmation; quota, offline, low-space, coordinator failures, corrupt bytes, and restart recovery; evicted and stale (`Downloaded`) placeholders with bounded concurrency, backoff, cancellation, and delayed covers never blocking reading; incomplete-listing and non-authoritative pruning safety; opaque account identity (`isEqual:` across differing archives), mid-flight sign-out/change abort before write/delete/commit, stale-callback invalidation, and redacted logs/IPC; simultaneous library creation surfacing sibling ambiguity without auto-joining; mixed-mode fail-closed rejection; local edit coalescing, manual flush, `.mcp-notify` + lost-notification recovery, zero echo loops, zero concurrent passes, zero DB lock waits around provider I/O, immediate-quit durability, and bounded shutdown; 359-book benchmark measurements (burst, isolated turn, one note, idle); canonical local-only pre-upload disclosure (`quill.sync.provider_managed.no_quill_e2ee.v1`, never transferred across devices); Swift-to-Rust `provider_managed` fixture verification against merged `quill-ios` #46 (`711ee22e27cd37ba9856bab180938d4b1b71f6bf`, `QuillTests/Fixtures/sync/v2_provider_managed`, tree `67544d1c882d1adbec7198d199437ebf8115384f`, pinned verbatim under `crates/quill-core/src/sync/format_fixtures/v2_provider_managed_ios/`, verified across both merge orders and replay while keeping `v2_provider_managed/` at `9ad9b3a8f63f905176a804a1856f92cb1d146f5c`); plus disposable Mac development startup, resume, shutdown, and disabled-by-default verification.

**Deferred signed qualification (release gate retained for M6 / two-Mac nightlies and paired devices).** Live signed macOS container resolution, signed runtime startup, real iCloud account transfers, native `NSFileCoordinator` / `NSMetadataQuery` / `NSUbiquityIdentityDidChange` behavior under Apple's `bird` daemon, paired two-Mac exchange on Jason’s Mac Studio and MacBook Pro running matching signed nightlies, and live Mac ↔ iPhone paired-device sync remain explicitly deferred and unverified until run on signed hardware (separately from the offline Swift-to-Rust fixture verification above). A real staged file staying pending offline or over quota, delayed covers not blocking reading, account changes invalidating old callbacks, simultaneous library creation surfacing both libraries, and worker restart resuming without duplicating uploads MUST still pass on those two signed Macs before release.

## M5 — Move existing readers safely

### M5a — Preview, migration and rollback (`recovery`)

Build the read-only inventory and staging path against fixtures first. Support an empty destination, an existing library, a populated local library and legacy iCloud recovery. Preserve the old source inventory and common baseline, identify genuinely unpublished edits and recheck inputs before commit. Include a local-only copy-back option, cancellation, restart and a verified rollback copy. Keep cloud access behind the provider boundary so this can proceed alongside M4b.

**Done when** cancelling, losing a file or changing the source mid-preview leaves originals intact. Repeat a completed migration and join a stale device. Migrated 80% progress must survive its old 20% copy, a deleted book must stay deleted and the offline highlight must appear once. Give I3 the same input libraries and expected outputs.

### M5b — Connect, recover and disconnect (`library-sync`)

Settle the Pencil flows in `quill/desktop/specs/370-library-sync.pen` before UI work. Record approved nodes in the feature spec, including one destination, low-space behavior, storage retention and copy-back. Wire tested Rust commands through `dispatch.rs`, the Electron bridge and `src/platform/`. Build Settings → Library Sync, the launch recovery entry point, preview and confirmation, progress, retry and disconnect. Localize both languages. Invalidate transfers before reset without expanding this PR into [#276](https://github.com/yicheng47/quill/issues/276). The follow-up desktop simplification against the signed-off 12-frame spec (`quill/desktop/specs/370-icloud-sync.pen`) is tracked in [simplified-icloud-ui-plan.md](simplified-icloud-ui-plan.md).

**Done when** SET-04 passes for navigation and language changes and APP-01 passes for local startup. Separately, launch with unavailable legacy books and verify the recovery entry point, zero cloud traffic before consent, safe preview cancellation, a usable local-only copy, accurate pending counts after restart and intact files after disconnect. Check that Windows has no iCloud controls.

### M5c — Reader, library and conflict resolution (`reader-sync`)

Connect `Reader.tsx`, library cards and annotation controls to verified availability and the M2 conflict states. Preserve an open reader’s position, suppress unchanged callbacks, offer alternate positions and note resolution, and expose Keep or Delete for surviving edits. Refresh affected cards as covers arrive.

**Done when** LIB-06, RDR-01, RDR-04 and RDR-06 pass for status, EPUB/PDF resume and highlights. Resolve competing notes and positions on one Mac and verify the result on the other. Keep a book, remove the concurrent highlight and reopen it. Confirm that a pending download and a missing cover recover independently.

## iPhone companion tasks

Track these in [quill-ios](https://github.com/yicheng47/quill-ios). Pin each fixture set to the desktop commit that produced it. An incompatible client must leave the new library untouched.

| Task | Needs | Deliverable and acceptance |
| --- | --- | --- |
| I1 · Swift merge | M2b | Run the same edits in Swift and compare normalized results, including hidden conflicts and deletion history. |
| I2 · Persistence and transport | I1 and M3b to start, M3c and M4b to qualify | Store local books and pending work, read and write the shared format and use iCloud. Interrupt transfers by suspending and relaunching. Verify both directions against M4b. |
| I3 · Migration and reader flows | I2 and M5a to start, M5c to qualify | Support safe join, legacy recovery and the approved conflict choices. Verify the M5c scenarios between a Mac and iPhone and record the exact compatible versions. |

## M6 — Qualify the iCloud release (`icloud-ready`)

Prepare a candidate that exposes the opt-in flow on supported Macs. Run the full applicable [regression suite](../../tests/regression/README.md) and the [M6 device matrix](../370-library-sync.md#m6--qualify-the-icloud-release) before that change lands. Use corpus files 01 and 05 and compare file digests, reading state and annotations after both devices restart. Replay the legacy upgrade and failure cases on isolated signed builds. Record the 359-book results and retained storage cost.

After the iCloud implementation is complete, run the entire active Windows smoke suite on the integrated M6 candidate with sync off. Include the [remaining Windows checks from M3a](../../tests/runs/370-m3a-capture-win.md), including a populated upgrade from schema 014, rapid close and quit in both reader formats, and a restart with no pending uploads. Record the candidate, environment, failures, retries and evidence in the qualification run. Complete the [deferred Mac checks](../../tests/runs/370-m3a-capture-mac.md#2026-12-27--qualification-handoff) in isolated test environments. Complete M4a’s deferred signed iCloud container resolution and signed startup checks together with M4b’s deferred live iCloud adapter and two-Mac paired transfer qualification on Jason’s Mac Studio and MacBook Pro using matching signed nightlies, and keep any unverified live iCloud pairing explicitly disclosed before release.

Promote the repeatable checks for round trips, concurrent edits, interrupted transfers, account isolation and legacy recovery into the regression suite starting at SYN-05. Update the README, architecture and privacy docs with verified pairings, storage behavior and recovery limits. If I3 is pending, a Mac-only launch needs a separate rollout decision. Keep the upgrade warning until recovery passes. A failed required check blocks that pairing. A clean candidate is ready for release review.

## M7 — Google Drive after iCloud ships

| PR | Scope | Done when |
| --- | --- | --- |
| M7a · Drive adapter | Add authorization, local token storage, account discovery and resumable transfer operations. | The existing provider tests pass through Drive. Revocation, quota and restart preserve local edits. |
| M7b · Destination switching | After design sign-off add the picker, preview and explicit copy consent. Keep old work bound to its original account. | Cancel, finish or pause pending work and switch accounts without redirecting uploads or deleting the source. |
| M7c · Compatibility | Qualify Mac ↔ Windows, rerun iCloud checks and qualify iPhone separately. | Both desktop directions pass the M6 conflict and interruption cases. Only verified pairings appear in the release docs. |

## Review and evidence

Use the [repo workflow](../../../AGENTS.md#crew-missions) for each approved task. Recommend a Claude duo for test-covered engine work and a Neon trio for migrations, signed checks and user-visible behavior. Confirm the crew for each mission. Apply `core-review` by diff, including sync, schema and secrets changes. Serialize desktop QA on the shared development app.

Run the affected Rust tests first, then workspace tests and Clippy. For frontend changes run typecheck, lint and affected tests. Record live checks, candidate commits, failures and retries under [test runs](../../tests/runs/). Keep paired-device results separate from local simulator results.
