# 370 M2a — Merge reading state and highlights offline

## Starting point

Part of [#370](https://github.com/yicheng47/quill/issues/370). Use the existing branch `feat/370-library-sync` in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-370-library-sync`, based on `origin/main` at `e9466ed46777cac92eea13d107803c41882430dd`. The starting commit contains the plans, spec and brief. Include them in the PR and fold this preparation commit into the work.

Read [AGENTS.md](../../../AGENTS.md), the [feature scope](../../features/370-library-sync.md), [M2 merge rules](../370-library-sync.md#m2--prove-reconciliation-offline) and [task split](../370-library-sync/plan.md). This brief bounds M2a. The reviewed M2 rules define the expected results.

## Outcome and limits

The old engine could show Finished at 42% or discard a note after a color change. Implement the small, reusable Rust merge functions and deterministic fixtures that demonstrate these cases now converge. Start at [sync/mod.rs](../../../crates/quill-core/src/sync/mod.rs) under `crates/quill-core`. Use fixed writer IDs and counters, field-specific causal history and the documented tie-breaker. Keep the actual merge logic available to later code. Use synthetic data and temporary replicas.

Check in versioned JSON fixtures readable from Swift with initial state, edits, delivery orders and expected values including unresolved candidates and histories. These examples define merge behavior only. The provider format is a later decision.

1. Merge status, percentage and locator as one value. Marking a 42% book finished yields 100% with the original locator. Concurrent progress retains both complete positions with Finished projected first. A later intentional reread can move backwards. Mark as Unread preserves the saved location.
2. Merge highlight color independently from note text. Keep concurrent distinct texts until explicit resolution. Equal text appears once while both histories survive. A late unseen edit must survive a resolution that did not observe it.
3. Reverse delivery, duplicate inputs and repeat the merge. Compare complete normalized results. Include an unchanged position, tied scalar choices and a third writer to expose accidental order dependence.

Use these as M2 fixture choices. For M2b an unseen concurrent edit keeps the item alive, with older copies suppressed. Leave deletion, other entities, migrations, production commands, providers, the reader and UI for their own tasks. No changes in `quill-ios` or to the installed library. Keep #370 open and its UI design pending.

## Validation and handoff

- Coder runs `cargo test -p quill-core sync::merge` and reports named cases and counts to prove the fixtures execute. Run `cargo test --workspace` and `cargo clippy --workspace -- -D warnings` for integration. Submit the unpushed candidate to the reviewer.
- Reviewer checks convergence, causal history, fixture independence and scope. After clean review, QA independently traces the Finished-versus-page-turn and note-versus-color fixtures against their expected results and checks the matching test evidence. Report the candidate and verdict through Runner. No live app or cloud checks apply because no runtime path changes.
- Report the PR URL, head, review, QA and CI results. Include `core-review` for the new sync logic. Stop before merge.

## Authorization

Jason approved the Neon trio for M2a. The crew may commit on the named branch, push it, open a non-draft PR against `main` and drive CI green after clean review and QA. No merge, release or later mission is included.
