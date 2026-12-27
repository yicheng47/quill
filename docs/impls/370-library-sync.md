# 370 — Local-first library sync with iCloud, then Google Drive

Draft implementation plan for [#370](https://github.com/yicheng47/quill/issues/370). [M1](https://github.com/yicheng47/quill/pull/377) removed the desktop event-log engine. The December 27, 2026 decision splits the two providers into separate releases. The protocol and product choices below are proposals pending design review.

## Release order

| Stage | What readers get | Release gate |
| --- | --- | --- |
| Today | A local desktop library that works offline | Keep this the default on every platform, with no sync traffic while disabled. |
| First release | Optional **iCloud** sync on Mac. Windows stays local-only. | Prove Mac ↔ Mac sync and safe recovery of legacy libraries. Advertise Mac ↔ iPhone only after compatible builds pass the same tests together. |
| Next release | Optional **Google Drive** on Mac and Windows, followed by each verified iPhone pairing | Pass the same reconciliation tests, Mac ↔ Windows round trips and explicit provider switching. |

Keep one active destination per library. The first release has no provider picker, Google credentials or Drive implementation. Neither release requires a Quill account, subscription or hosted sync service.

Quill always reads and writes its local library. Each device publishes its current state in small reusable files. A new device can reconstruct the library from the latest complete publication by each writer, even if it has missed every previous sync.

## What the new engine must fix

The last desktop engine could produce different libraries from the same inputs. Reproduce these cases in fixtures before building the replacement. The examples below come from inspecting [the old code](https://github.com/yicheng47/quill/tree/7c6a588/crates/quill-core/src/sync) and exercising its SQL and replay order in memory.

| Legacy behavior | Required result |
| --- | --- |
| [Mark as Finished](https://github.com/yicheng47/quill/blob/7c6a588/crates/quill-core/src/commands/books.rs#L899-L935) emitted two changes with the same timestamp. A peer could show Finished at 42%. | One edit sets status and progress together, preserves the resume location and reaches every peer at 100%. |
| [Note and color](https://github.com/yicheng47/quill/blob/7c6a588/crates/quill-core/src/sync/merge.rs#L431-L456) shared one version. Changing color could suppress an offline note. | Both edits survive in either delivery order. |
| [Replay](https://github.com/yicheng47/quill/blob/7c6a588/crates/quill-core/src/sync/replay.rs#L564-L625) could advance past a failed change. [A late snapshot](https://github.com/yicheng47/quill/blob/7c6a588/crates/quill-core/src/sync/snapshot.rs#L430-L442) could then be skipped. | Deliver progress before the book, interrupt the transfer, then deliver the book. Both peers must show exactly one book at the expected position. |
| [A fresh Mac had 359 books and zero covers](https://github.com/yicheng47/quill/issues/298). Cover reads waited on iCloud in one batch. | Persist each verified transfer independently. Restart resumes the remaining work. One unavailable cover cannot block the library. |

## M2 — Prove reconciliation offline

Start with temporary SQLite libraries and a simulated provider in `crates/quill-core/src/sync/`. Use the same merge function for joining, normal sync and repair. Share input and expected-output fixtures with `quill-ios`. Test out-of-order records here and incomplete cloud transfers in M3.

### Versions and conflicts

Use stable entity IDs. Identical files may share bytes while keeping separate book IDs and notes. Specify the fields that leave the device. Exclude local paths, databases and WAL files, settings, secrets, credentials, ephemeral translations and device-derived page counts (`update_book_pages` stays local).

Each field candidate stores its value, authoring pair `(writer UUID, counter)` and a version vector of the edits it supersedes. Build that vector from the field versions the edit actually used, including their histories. Never assume the writer resolved every change it received. Merge by union, dropping superseded versions. Display equal concurrent values once while preserving both histories. For scalar ties, choose the greatest authoring pair by unsigned UUID bytes, then numeric counter, identically in Rust and Swift. Do not use wall clocks for conflict resolution.

| State | Proposed merge rule |
| --- | --- |
| Book metadata and highlights | Merge title, author, genre and highlight color independently. Keep distinct concurrent note texts together until the reader resolves them. A resolution supersedes all variants shown. |
| Reading state | Version status, percentage and locator as one value. Mark as Finished sets 100% and preserves the locator. Mark as Unread preserves the saved position. Apply the same rules to MCP. A later reread can move backwards. |
| Bookmarks and vocabulary | Merge by ID and retain EPUB and PDF locators. Treat mastery and next review as one value. Count reviews once using the initial count plus each writer’s increments, merging per-writer totals by maximum. |
| Collections | Merge name and sort order independently, then sort by order, creation time and ID. Version each membership pair. Concurrent removal wins, and a later explicit re-add supersedes it. |
| Chats | Merge title and pinned independently. Union messages by ID. Assign each new message a per-chat order one higher than the largest observed, breaking concurrent ties by ID. Use this order for the thread and last-message preview so replies follow their prompts despite clock skew. |

**Divergent reading sessions.** Project one complete tuple into SQLite. For concurrent positions prefer Finished, then greater progress, then the authoring pair. Retain the alternative for an explicit choice. Do not jump an open reader. Page turns advance the session’s own version until the reader selects a position, which resolves both. Initial layout and unchanged relocation callbacks must not generate a sync edit. Preserve the existing Unread → Reading transition on open. Opening a finished book alone cannot lower its 100% completion.

**Deletion.** Propose removing only versions the reader saw. Record a durable deletion marker covering the entity and its observed descendants. A stale copy stays deleted. A concurrent edit, such as a new note on another device, keeps the edited item and its required ancestors alive with their content references. Keep the marker against older versions and show why the item survived. A second delete after seeing that edit removes it. Apply this rule to child deletions too. Keep unresolved children out of live query tables until their parents are present. Missing files, partial listings, disconnect and [local reset](https://github.com/yicheng47/quill/issues/276) never imply deletion.

**Exit check.** Deliver edits to two and three replicas in different orders with duplicates, delayed parents, restarts and clock skew. Test Finished versus a page turn, unchanged reopen, concurrent notes, book deletion versus a new highlight, highlight deletion versus a note, membership re-add, simultaneous reviews, chat ordering and a late third device. Compare visible records, hidden variants, deletion markers and content references. A second pass must make no new publication.

## M3 — Make local saves and cloud transfers restartable

### Capture every local edit

Add a migration after 014 in [db.rs](../../crates/quill-core/src/db.rs). Preserve 001–014 and legacy sync rows for recovery. Separate local history from transfer state.

- **Local history.** Persist the writer UUID, counter, field versions, pending revisions and deletion markers in SQLite. Use `Db::with_tx` (`BEGIN IMMEDIATE`) for the edit, counter allocation and pending work, including [standalone MCP](../../crates/quill-core/src/mcp/stdio.rs) writes while the desktop app is closed. Skip unchanged values. Keep recording edits and deletes after disconnect. Remote merges do not mint local edits.
- **Transfers.** Key staged publications, receipts and downloads by provider, account and library ID. Only the active binding can run them. On first opt-in seed existing rows and capture changes during the copy. On reconnect to the same library reconcile intervening edits. Wake the publisher on `.mcp-notify` and scan durable work on launch even if notifications were lost.
- **Restores and clones.** Give each replica a writer UUID separate from [DeviceIdentity](../../crates/quill-core/src/sync/device.rs). Pair the database with a local installation token excluded from backups. Rotate the writer on reset, restore or a missing/mismatched token. Before merging or publishing compare the writer’s remote generations and digests with confirmed and staged receipts. An unexplained advance or divergent digest means a fork. Preserve unsent edits with their original causal bases, reissue them under a fresh writer before comparing counters, and merge the remote branch as a peer. Never overwrite a conflicting generation.

### Publish and receive

1. **Capture a full view.** Each writer publishes its full merged library. A numbered, immutable manifest identifies the library, format, writer, generation and the sizes and digests of its objects. Reuse unchanged metadata chunks under `writers/<writer-id>/`. Split reading state from catalog, annotations and per-book chats. Share immutable book and cover bytes under `blobs/<digest>`. A turn of the page must not upload unchanged books, covers or chats.
2. **Stage once.** Persist one in-flight generation, its exact bytes or pinned sources, and the revisions it covers. Upload its new local blobs and metadata first, then the manifest. Reference known remote blobs without waiting for their local downloads. If an unpublished import is deleted before upload, supersede the incomplete generation with a new one carrying the deletion. Never reuse the abandoned number. Coalesce later changes in SQLite, retaining the final position before quit.
3. **Confirm.** Distinguish locally staged from provider-confirmed. Resume observation of the same generation after a restart. Clear only its included revisions once the manifest and every new referenced object are confirmed. Keep later edits pending.
4. **Receive.** Check library identity, format, lengths and digests. Use the newest verified complete metadata generation for each writer. Keep prior verified state while a newer one is incomplete. Continue other writers and retry missing chunks. Commit merged metadata, its receipt and pending binary downloads together. Verify each file independently. Install books by atomic rename into `books/` and covers by updating `books.cover_data` in SQLite, then refresh the affected cards. Never replace a readable copy with partial bytes.
5. **Repair.** Reconcile on launch, resume, notifications, periodic checks and Sync Now. Compare actual local data with manifest references even after a successful pass. Re-fetch missing bytes and reapply damaged records without wiping the library. A newer unsupported format pauses publication and prompts for an upgrade.
6. **Retain safely.** Keep the last three confirmed generations per writer plus staged work. Prune only that writer’s older manifests and metadata chunks unreachable from retained generations after a newer upload confirms. Never prune shared blobs or deletion markers this way. Retain both for the first release and quantify storage growth before shipping.

**Exit check.** Interrupt every publication and installation step. Include a restored database behind its own remote generation, same-number divergent manifests, desktop and MCP writes racing, disconnected deletion, edits during a pending download, an import deleted before upload, partial listings, bad bytes and stale account callbacks. Join a fresh device after pruning. Check for missing edits, duplicates, unintended deletion and premature success. Measure bytes and requests for initial sync, one page turn, a changed note and idle sync on a 359-book fixture.

## M4 — Connect iCloud on Mac

Use iCloud Drive in the existing Quill ubiquity container. Put each new library under `v2/libraries/<library-id>/`, separate from all legacy folders. Keep Quill’s working files local. The adapter identifies the account, lists libraries and manifests, transfers objects and distinguishes staged, confirmed and failed transfers.

- **Prove signing early.** Update [nightly](../../.github/workflows/nightly.yml) and [release](../../.github/workflows/release.yml) checks to accept scoped main-app iCloud entitlements while keeping helper restrictions, native-binary isolation, and unsigned [CI packaging](../../.github/workflows/ci.yaml). Resolve the container through the system ubiquity API off the main thread with no hardcoded path fallback. Development builds use only simulated providers or isolated test directories, with production container access disabled. M4a verifies packaging, staged profile embedding, entitlement scope, helper isolation, offline local startup, and the opt-in probe locally; real signed container resolution and signed runtime startup are deferred to Jason’s later two-Mac testing on Mac Studio and MacBook Pro running matching signed nightlies before enabling or releasing iCloud sync.
- **Handle delayed files.** Run coordinated I/O outside SQLite transactions and the UI thread. Request downloads for placeholders and dataless files with bounded concurrency, cancellation and backoff. Observe [iCloud upload status](https://developer.apple.com/documentation/foundation/urlresourcekey/ubiquitousitemisuploadedkey) asynchronously outside coordinated reads. A successful local file write only stages an upload.
- **Protect account boundaries.** Compare [iCloud identity tokens](https://developer.apple.com/documentation/foundation/filemanager/ubiquityidentitytoken) using object equality. Observe account changes on an active run loop. Pause on sign-out or mismatch, invalidate outstanding work and require confirmation before binding another account. On every discovery check for other library IDs. Surface unexpected siblings and offer a deliberate join. Never redirect a queue or combine libraries automatically.

**Exit check.** On two isolated signed Macs (Mac Studio and MacBook Pro on matching signed nightlies), verify signed container resolution, cross-device upload, eviction and repair, offline reading, quota exhaustion across restarts and simultaneous library creation. Both Macs must surface a second library once visible. Neither may claim the two libraries are in sync. Do not mark live iCloud checks passed from local or static inspection alone, and keep unverified live iCloud status explicit in release disclosures until the two-Mac qualification passes.

## M5 — Join, migrate and disconnect safely

Settle the flows in Pencil at `quill/desktop/specs/370-library-sync.pen` in the private design repo before UI implementation. Record approved nodes and behavior in the spec. Expose sync through `quill-core` dispatch and the Electron bridge. Localize all states in English and Chinese.

| Situation | Expected behavior |
| --- | --- |
| First enable | Explain which data leaves the device and inspect iCloud read-only. Preview creating or joining a library, additions, missing files, overlaps and conflicts. Recheck identity before writing. Cancellation leaves both libraries intact. |
| Settings → Library Sync | Show the library, last verified sync, pending transfers and actions for offline, quota, account and verification errors. Advance success time only after known required work is confirmed. Show retry on incomplete books. |
| Conflicts | Offer alternate resume positions, preserve both note texts until resolved and identify items kept because another device edited them during deletion. Support the same choices on iPhone. |
| Disconnect or reset | Stop workers and invalidate callbacks. Keep local files, edits and history on disconnect. Warn about unfinished downloads. Detach before local reset. Leave provider data intact in both cases. |

### Legacy recovery

On launch check local evidence such as `.icloud_setting` and missing local books. Offer recovery before the reader deletes or reimports unavailable items. Do not contact iCloud until the reader chooses recovery or enables sync. Offer one-time copy-back for readers who prefer local-only mode. Retain the [Mac upgrade warning](../../README.md#macos) until recovery is verified.

1. **Inventory.** Ask the reader to stop edits on legacy clients. Inspect read-only copies of local rows, pending events, legacy snapshots, logs, tombstones and files. An unavailable listing is unresolved. Stage the candidate separately. Do not trust the old replay cursor or infer deletions from absence.
2. **Establish one baseline.** For the first migration, record the verified source inventory, per-writer snapshot and log coverage, and a shared baseline version for imported records and deletions. Preserve evidence of the source values for later joins. Layer proven unpublished changes onto their actual bases. Include pending local events, new IDs and post-M1 edits. Preview ambiguous differences instead of silently discarding or uploading them.
3. **Join later devices.** Reuse that baseline. A stale local row already covered by the migration gets no new version. Preserve genuinely unsynced edits and surface uncertain ones. A stale book cannot undo a migrated deletion. An offline highlight on a surviving book must still transfer. Flag subsequent legacy changes for review. Never dual-write or assume older iPhones participate in the new protocol.
4. **Verify and commit.** Download evicted originals. Verify expected books, digests, links and annotations. Recheck local and remote source inventories. On missing originals or conflicting changes stop before applying and offer retry. After confirmation keep a local rollback copy, install the verified merge and persist restart progress. Publish only into the new directory if sync was selected. Leave legacy originals intact.

**Exit check.** Start with an upgraded Mac whose books exist only in iCloud. Test local-only recovery, cancellation, missing and evicted books, edits during migration, repeat import and interruption after commit. Then join a stale device with 20% progress against a migrated 80%, one deleted book and one unpublished highlight. Verify 80%, no resurrection, exactly one new highlight and unchanged originals.

### iPhone companion work

In [quill-ios](https://github.com/yicheng47/quill-ios), implement the format and merge rules against the M2 fixtures. Keep book files local, persist transfers across suspension and support the same migration preview. Joining an existing library must reuse its baseline. Explain the compatibility boundary in both clients.

## M6 — Qualify the iCloud release

This changes storage and sync across the app. Run the full [regression suite](../tests/regression/README.md) on applicable platforms plus the checks below. Assign new sync cases from SYN-05 onward. Record results, failures and retries in [test runs](../tests/runs/) for each candidate and platform. Use development data for local checks. For iCloud use signed builds with test libraries in isolated macOS accounts or VMs. Never test against a reader’s production library.

| Check | What it proves |
| --- | --- |
| Local-only Mac and Windows, offline from first launch | LIB-01, RDR-01 and SET-04 cover import, reopen and preferences. Verify zero provider traffic and no unusable sync controls on Windows. |
| Mac A ↔ Mac B with corpus files 01 and 05 | LIB-06–09, RDR-06–07, VOC-01, AI-04 and MCP-02 exercise each write path. Compare book bytes, covers, metadata, EPUB and PDF locations, annotations, vocabulary, chats and collections after restart on both devices. |
| Offline edits and repair | Repeat M2 conflicts on real devices in both reconnect orders. Interrupt a download, remove a test cover locally, exhaust quota and change account during upload. Verify repair without a rebuild and no writes to another account. |
| Mac ↔ iPhone | Run shared fixtures in Swift, then the same round trips, conflict and recovery checks on compatible builds. Verify an old client cannot modify the new library. Publish only the pairings that pass. |

Run Rust workspace tests and Clippy, frontend tests, typecheck, lint and signed packaging checks. Update the README, architecture and privacy docs to match tested availability, stored data and recovery limits. Keep [#370](https://github.com/yicheng47/quill/issues/370) open for Drive.

## M7 — Add Google Drive next

After the iCloud release, add Drive authorization, account identification, object discovery, resumable transfers and error mapping behind the same adapter boundary. Keep tokens in local secrets storage. Reuse the format, reconciliation engine, queue, repair flow and test fixtures. Add destination selection only at this stage.

Switching providers requires a preview and explicit consent to copy local data. Offer to finish pending work on the old provider or leave it paused there. Never redirect its queue, silently merge another account or delete the source library. Test revoked access, quota, cancellation, restart and Mac ↔ Windows convergence. Repeat iCloud regression checks and qualify iPhone separately.

## Decisions by milestone

| When | Proposed default for design review |
| --- | --- |
| Before M2 fixtures | Prefer the more advanced concurrent position with an alternate choice, preserve competing notes, and keep an item when an unseen edit conflicts with a delete. |
| Before M3 format freeze | Decide whether Quill adds end-to-end encryption. If enabled, settle key recovery, cross-device access and how encryption changes object IDs before freezing the format. |
| Before M5 design sign-off | Use one active destination, automatic downloads with a low-space pause and one-time local recovery for legacy users. Confirm retention and explain storage costs, including retained deleted files. |
| Before M6 release | Target coordinated Mac and iPhone availability. Decide whether Mac ↔ Mac can ship first if iPhone qualification is still pending. |
