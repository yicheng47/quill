# 370 — Simplify desktop iCloud sync UI

## Starting point

Work only in `/Users/jason/repos/yicheng47/quill/.worktrees/feat-370-simplified-icloud-ui` on branch `feat/370-simplified-icloud-ui` from `origin/main` at `06742b2`. This tracks [Quill #370](https://github.com/yicheng47/quill/issues/370).

## Problem and outcome

The current `LibrarySyncSettings.tsx` flow still exposes an upfront conflict-picker wizard for every ambiguous reading-position or highlight-note diff, splits legacy recovery into a separate mode-picker screen before preview, and visually crowds connected/error states. The signed-off 12-frame Pencil spec in `YeelinksCo/yeelinks_design` at `quill/desktop/specs/370-icloud-sync.pen` (commit `69b0a7f`, Page `01 · Simplified iCloud Sync`, frames `A2evc`, `y6bhYG`, `DcERv`, `IP9vt`, `tRSZc`, `XffgE`, `D63vLX`, `wR2sf`, `DnVA8`, `hGK3Q`, `IJdB9`, `fwNNv`, plus component `W2FvM`) simplifies the desktop UX with **zero Rust core changes**. Where design copy and shipped safety contracts diverge, the feature spec and Rust core invariants win.

## Read first

- [AGENTS.md](../../../AGENTS.md)
- [Simplified UX spec](../../features/370-library-sync.md#simplified-desktop-icloud-sync-ux)
- [Implementation plan](../370-library-sync/simplified-icloud-ui-plan.md)
- Inspect `file:///Users/jason/repos/yeelinks/yeelinks_design/quill/desktop/specs/370-icloud-sync.pen` read-only via Pencil MCP (leave `yeelinks_design` untouched).
- Source files: `src/components/settings/LibrarySyncSettings.tsx`, `src/components/settings/LibrarySyncSettings.test.tsx`, `src/components/LibrarySyncRecoveryDialog.tsx`, `src/components/BookWaitingView.tsx`, `src/components/ReadingPositionPicker.tsx`, `src/components/HighlightNoteConflictEditor.tsx`, `src/components/SurvivalReview.tsx`, `src/components/M5cSyncUI.test.tsx`, `src/platform/sync.ts`, `src/i18n/en.json`, `src/i18n/zh.json`.

## Deliverables and boundaries

1. **No Rust changes.** Keep `crates/` untouched; all simplifications run on top of existing `src/platform/sync.ts` commands and fail-closed backend validation.
2. **Unified preview & auto keep-both defaults (`01`, `02`):** Add the concise `HOW IT WORKS` expectations card on `01 · Sync is off` (preserving persistent recovery banner when needed). On `join_existing_v2` and `legacy_migrate_to_v2`, automatically supply `"keep_both_as_conflict"` in `confirmLibrarySync` for required ambiguous reading-position and highlight-note conflicts that allow it, displaying the calm reassurance card (`B0caF`) instead of forcing manual radio choices. Still render explicit inline choices whenever exceptional required conflicts exist (book metadata, highlight color, vocab schedule, collections, chats, `DeletedInBaselineWithLocalEdit`, and **all** required conflicts on `legacy_local_copy_back`). Keep `AnchorMismatch` blocked and keep exact verbatim `quill.sync.provider_managed.no_quill_e2ee.v1` disclosure (`en.json` / `zh.json`) unchecked before every upload.
3. **One-pane legacy mode + preview (`03`, `04`):** Combine legacy mode selection (`Merge & turn on iCloud Sync` recommended vs `Copy to this Mac only`) with its live preview in one pane using the active `inspectionHandle`. Clear prior decisions and disclosure consent when switching modes, on stale/consumed handles, or on refresh; refresh status on any failed confirm; hide disclosure and pass `acknowledgedDisclosureId: null` on `legacy_local_copy_back`. Keep `04` unified with `Download waiting files` (`materializeEvicted: true`), explicit candidate re-preview for multiple incompatible baselines, and zero fresh-start bypass.
4. **Connected, paused, retry & dialogs (`05`–`08`):** Keep healthy `Up to date` visually clean and separate from inline failed-book `Retry` cards. Preserve all `LibrarySyncState` and recovery cards (`pending_confirmation` with waiting copy + `Retry`, `paused_offline`, `paused_low_space`, `paused_quota`, `paused_siblings` without picker, separate `paused_unsupported`, `paused_unavailable` / `paused_verification` / `error`, interrupted recovery gated by `canResume`/`canRollback`/`canCancel`, copy-complete, verified backup restore, stale-restore refusal, and distinct `paused_account_mismatch` paths using plain System Settings guidance). Refresh status before opening `Disconnect this Mac?` (using pending upload-item wording), keep `Switch Apple Account?` read-only check copy and unresolved-staging disable guard, and keep `Looking for your books?` (`Later` retains Settings banner).
5. **M5c polish (`09`–`12`):** Add a clean indeterminate progress indicator to `BookWaitingView` while downloading (`09`) without adding fake byte percentages; confirm `10`–`12` copy/alignment with existing M5c components without weakening stale-token, N-variant, or two-step `Delete…` descendant confirmation invariants.
6. **i18n & themes:** Keep `en.json` and `zh.json` in sync and verify Dawn light, Ember dark, keyboard focus, and minimum window width.

## Validation and handoffs

- **Coder:** Update/add unit and component tests covering auto keep-both submission vs explicit inline exceptions, `legacy_local_copy_back` requiring all choices with zero disclosure, one-pane legacy switching + stale-handle reset, failed-confirm status refresh, pending upload-item disconnect copy, and `BookWaitingView` indeterminate state. Run `make typecheck`, `make lint`, and `npm test`; confirm `git diff crates/` is empty. Never launch the app.
- **Reviewer:** Review the actual diff and commit for data-safety regressions (never auto-defaulting non-keep-both conflicts or `legacy_local_copy_back`, preserving verbatim disclosure and stale-handle/account guards) and verify zero Rust core modifications. Add `reviewed` and comment with the reviewed commit SHA once clean.
- **QA (after clean review):** Launch the development app (`make dev`) in this worktree with an isolated disposable `HOME` and the existing dev-only `sync-local-test-backend` synthetic harness (never real iCloud or installed Quill). Run selected checks with concrete evidence and screenshots recorded in `docs/tests/runs/370-simplified-icloud-ui-mac.md`:
  - `SET-04` (EN/ZH, Dawn/Ember) — idle screen, unified preview, cancel, language switch.
  - `SYN-06` / `SYN-10` — join preview with auto-kept position/note + explicit inline metadata/deleted exception; one-pane legacy merge vs local copy-back (no disclosure on copy-back, waiting-files download, stale-preview refresh).
  - `SYN-07` / `SYN-08` — clean healthy connected state, failed-book retry, indeterminate `BookWaitingView`, position picker, note conflict editor, two-step `SurvivalReview` delete.
  - `SYN-09` — paused states (`offline`, `low_space`, `quota`, `siblings`, `unsupported`, `account_changed` / `signed_out` / `switch_account` / `requiresFreshSetup`) and `Disconnect` with refreshed pending upload-item counts.

## Authorization

Jason approved the **neon trio** (`coder`, `reviewer`, `qa`) for this mission. The crew may commit on `feat/370-simplified-icloud-ui` (folding the initial spec/plan/brief commit cleanly into implementation history), push, and open a non-draft PR against `main` labeled `risk-medium` (add `core-review` only if any core path changes, which is not expected), keeping `#370` open and driving CI green, then stop for Jason to review and merge. Do not merge, cut a release, or touch `yeelinks_design`.
