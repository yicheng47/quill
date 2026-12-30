# #395 — Start fresh from this Mac and reset the earlier iCloud library

## Starting point

Work on the existing branch `feat/395-start-fresh-from-mac` in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-395-start-fresh-from-mac`, based on `origin/main` at `6a6e8b51393a60b8af8a1f2d35d6d9dbfd1f1e07`. The submodule and npm dependencies are initialized.

## Outcome

Implement [#395](https://github.com/yicheng47/quill/issues/395) according to the [approved spec](../../features/395-start-fresh-from-mac.md). Earlier iCloud files can block both current recovery paths. Let a reader explicitly start sync from a verified complete local library, then separately confirm deletion of the entire earlier Quill library after verifying the new upload. Incompatible and unreadable legacy data is in scope. Preserve the new library, the local library, unrelated files and the container itself. No real iCloud operations are authorized.

## Read first

Use the spec for behavior and test scope. For visuals use `quill/desktop/specs/395-start-fresh-from-mac.pen` in private `YeelinksCo/yeelinks_design` at `8c536a1`, available at `/Volumes/samsung/repos/yeelinks/yeelinks_design/.worktrees/feat-395-start-fresh-from-mac/quill/desktop/specs/395-start-fresh-from-mac.pen`. Use 1A `EWlae` and 02–11 as mapped in the spec. Omit 1B. The approved #395 flow supersedes the no-fresh-start language of #370 only for this explicit path.

Start with `crates/quill-core/src/sync/controller.rs` discovery, preview and confirm, `recovery/planner.rs`, `recovery/legacy_source.rs`, `icloud/read_only.rs` and the iCloud backends. Trace the bridge through `src/platform/sync.ts` and `src/components/settings/LibrarySyncSettings.tsx`. Keep the existing empty-destination guard and all unconnected or existing-v2 paths intact.

## Validation and handoff

Coder covers the new Rust operations before wiring the UI. Run focused sync and bridge tests, affected frontend tests, typecheck, lint and required CI checks. Reviewer checks the candidate for data-loss risks including stale authorization, delayed files, account changes, safe deletion scope, restart and second-device joins. Treat the PR as `core-review` and `risk-high`.

After clean review, qa runs the spec’s selected SET-04, SYN-06, SYN-09, SYN-10 and 395-A/B/C checks with computer use on the reviewed candidate. Use only disposable synthetic storage, isolated homes and the dev-only `sync-local-test-backend`. Never touch installed Quill, a personal library or real iCloud. Record per-check evidence, screenshots and retries in `docs/tests/runs/395-start-fresh-from-mac-mac.md`. Report any blocked check explicitly. Keep #370 open.

## Authorization

Jason approved the neon trio to implement, review and live-test #395, commit on this branch, push and open a non-draft PR against main. Drive CI green and stop for Jason's review.
