# 370 M2b — Merge library records and explicit deletions offline

## Starting point

Part of [#370](https://github.com/yicheng47/quill/issues/370). Use `feat/370-m2b-entities` in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-370-m2b-entities` from `origin/main` at `31a2c1fcc673bd1be98269675480e2c5a87aaa42`. Read [AGENTS.md](../../../AGENTS.md), the [feature scope](../../features/370-library-sync.md), [M2 rules](../370-library-sync.md#m2--prove-reconciliation-offline) and [task split](../370-library-sync/plan.md). The reviewed M2 rules own conflict semantics. M2a in [#380](https://github.com/yicheng47/quill/pull/380) supplies the merge primitives and test harness.

## Outcome

Three offline replicas converge on the same library even when edits, deletions and parent records arrive out of order. This is the second isolated Rust slice. Reuse `crates/quill-core/src/sync/merge/` and its existing field registers and author history. Keep M2a fixtures passing. Add versioned, Swift-readable JSON fixtures with fixed IDs, inputs, explicit delivery orders and independently specified expected normalized records, visible values, conflict variants, deletion history and content references.

- Merge book metadata field by field and retain content identity separately from book ID. Cover bookmarks, EPUB/PDF locators and vocabulary. Couple mastery to the next review time. Count simultaneous reviews exactly once across replays.
- Merge collection names and ordering deterministically. A concurrent membership removal wins and a later observed re-add works. Merge chat title and pinned status independently. Orders for the thread and last-message preview must agree even with skewed clocks and tied messages.
- Record exactly the versions covered by a delete. Suppress stale versions and observed descendants. Keep concurrent edits and the required ancestors plus file references. Hold unresolved children out of the visible view until their parent arrives. An explicit Keep must outlive deletion of the surviving child. A subsequent informed delete must remove the item. Missing rows or files alone never create a deletion.
- Use `commands/{books,bookmarks,collections,vocab,chats}.rs` for current field meanings. Keep fixtures synthetic. Leave live SQLite, migrations, production commands, UI, account access, provider formats, iOS and file transfers for later tasks.

## Validation and handoff

The coder runs `cargo test -p quill-core sync::merge`, `cargo test --workspace` and `cargo clippy --workspace -- -D warnings`. Report counts and fixture paths. For each affected domain, include reversed delivery, duplicates and repeated reconciliation. Test a late join and readback from temporary replicas. Require unchanged normalized state on another pass.

The reviewer checks convergence, stale-versus-concurrent behavior, fixture independence and scope. After clean review, QA independently traces delete versus new annotation followed by Keep and child deletion, collection remove/re-add, two offline vocabulary reviews and a delayed chat reply against the expected data and named test evidence. No live checks apply to this disconnected module. Record findings in `docs/tests/runs/370-m2b-entities-mac.md` and report the fixture revision usable by the iPhone companion work. Include `core-review` for sync changes. Leave #370 open.

## Authorization

Under Jason’s delegation for #370 the Neon trio may commit on the named branch, push and open a non-draft PR against `main` after clean review and QA, and drive CI green. Fold the brief into the work. Report the PR, head, review, QA and CI results to the linked operator. The operator handles merge and cleanup. No release or additional missions.
