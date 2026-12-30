# 370 — Simplified desktop iCloud sync UI plan

[Feature spec](../../features/370-library-sync.md#simplified-desktop-icloud-sync-ux) · [Parent plan](plan.md) · Design: `quill/desktop/specs/370-icloud-sync.pen` (`YeelinksCo/yeelinks_design`, commit `69b0a7f`)

## Goal

Align desktop Settings → Library Sync, confirmation dialogs, and M5c reader/library touchpoints with the signed-off 12-frame design (`01`–`12` on Page `01 · Simplified iCloud Sync`) without changing any Rust sync engine, planner, controller, or SQLite migration code.

## Zero-Rust-change invariant

Keep `crates/quill-core/src/sync/` (including `planner.rs`, `controller.rs`, `worker.rs`, migrations `001`–`018`, and `commands/sync.rs`) untouched unless a genuine frontend blocker proves otherwise. Every simplification below runs cleanly over the existing IPC contract in `src/platform/sync.ts`.

## Workstreams

### 1. Settings → Library Sync (`src/components/settings/LibrarySyncSettings.tsx`)

1. **Idle state (`01 · Sync is off`):** Refine the provider card (`iCloud Drive`, `Off · N books on this Mac`, `Check iCloud…`), add the concise 3-row `HOW IT WORKS` expectations card (`One library across your devices`, `Always readable offline`, `Review before anything uploads`), and keep the local-only footnote plus persistent recovery re-entry banner when `recovery.needsAttention` is true.
2. **Unified preview & automatic keep-both defaults (`02 · Review & start syncing`):**
   - For `join_existing_v2` and `legacy_migrate_to_v2`, partition required conflicts (`requiresDecision && allowedChoices.length > 0`) into:
     - **Auto keep-both eligible:** `domain === "reading_state"` or highlight-note conflicts (`domain === "highlights"` and `field === "note"`) where `allowedChoices.includes("keep_both_as_conflict")`. Automatically submit `"keep_both_as_conflict"` in `decisions` on confirm without forcing manual radio clicks.
     - **Exceptional explicit conflicts:** all other required conflicts (book metadata, highlight color, vocab schedule, collections, chats, `DeletedInBaselineWithLocalEdit`, and **every** required conflict under `legacy_local_copy_back`). Render these inline with explicit required choices; `AnchorMismatch` remains blocked via `canCommit: false`.
   - When auto keep-both items exist (or when overlapping books exist in `join_existing_v2` / `legacy_migrate_to_v2`), show the calm `Reading positions and notes keep both versions` reassurance card (`B0caF`), never claiming "nothing will be overwritten".
   - Keep real preview counts, stale-preview refresh, account-switch banner, suppressed-deletion and older-client notes, and the exact verbatim `quill.sync.provider_managed.no_quill_e2ee.v1` disclosure (`W2FvM`) starting unchecked on every upload preview.
3. **One-pane legacy mode selection + preview (`03 · Earlier Quill files` & `04 · Earlier files — Blocked`):**
   - When `checkIcloudLibrary` returns `outcome: "choose_recovery_mode"`, keep mode selection (`Merge & turn on iCloud Sync` recommended vs `Copy to this Mac only`) and the live preview in one unified pane rather than hopping between separate stages.
   - Automatically call `previewLibrarySync` for the selected mode using the saved `inspectionHandle` (defaulting to `legacy_migrate_to_v2`), showing a calm inline loading state while the preview resolves. Switching between the two radio cards cancels/clears prior decisions and disclosure acknowledgement and requests a fresh preview for the chosen scenario (falling back to a fresh read-only check if the handle expired).
   - Hide upload disclosure and send `acknowledgedDisclosureId: null` whenever `legacy_local_copy_back` is selected.
   - Keep `04 · Earlier files — Blocked` unified for missing/evicted originals, metadata/cover blockers, and multiple incompatible baselines (explicit candidate re-preview). Label the waiting-file action `Download waiting files` (`materializeEvicted: true`). Never expose a fresh-start bypass.
   - Always refresh local status after any failed `confirmLibrarySync` call (`controller.rs` can commit locally before upload confirmation fails).
4. **Connected, paused, retry & dialogs (`05`–`08`):**
   - Keep `05 · Connected — Up to date` visually serene when `state === "up_to_date"` and `failedDownloads.length === 0`; show failed-book `Retry` rows clearly under their own attention/retry section so green `Up to date` never collides with a failed download.
   - Keep `06 · Connected — Paused / Attention` distinct across `signed_out`, `account_changed` (`Check iCloud` → same-account `Resume sync` or `Switch Apple Account…`), and `requiresFreshSetup` (`Disconnect…` → fresh preview), preserving nullable `Last verified` and plain System Settings guidance.
   - Keep all remaining `LibrarySyncState` and recovery cards (`07`): `syncing`, `pending_confirmation` (waiting copy + `Retry`, distinct from `Sync now`), `paused_offline`, `paused_low_space`, `paused_quota`, `paused_siblings` (recheck only, no picker), `paused_unsupported` (separate update-required card), `paused_unavailable` / `paused_verification` / `error` (actionable cause copy), interrupted recovery (`Resume` / `Restore` / `Cancel` gated by allowed flags), copy-complete, verified backup restore, and stale-restore refusal.
   - Update `08` modal copy so `Disconnect this Mac?` labels pending uploads accurately as pending upload items after refreshing status, and `Switch Apple Account?` clarifies that checking is read-only and starting sync requires fresh approval (staying disabled when `hasUnresolvedStage` is true).

### 2. M5c Library & Reader refinements (`09`–`12`)

- `src/components/BookWaitingView.tsx` (`09`): Add a calm indeterminate progress bar while `availability === "downloading"`, preserving Retry / Offline / Low-space / Disconnected states and waiting-only auto-open.
- `src/components/ReadingPositionPicker.tsx` (`10`) & `src/components/HighlightNoteConflictEditor.tsx` (`11`): Verify alignment with the signed-off design (user-opened, N variants, unknown origins, cleared notes, stale draft preservation); make only targeted visual/copy polish if needed without regressing M5c invariants.
- `src/components/SurvivalReview.tsx` (`12`): Confirm copy matches `EntitySurvivalView` accurately (no invented editing-Mac attribution or separate note count) and preserves two-step `Delete…` → explicit affected-descendant confirmation with stale-token invalidation.

### 3. Localization (`src/i18n/en.json` & `src/i18n/zh.json`)

- Keep all user-facing strings localized in both `en.json` and `zh.json`.
- Keep the exact verbatim `quill.sync.provider_managed.no_quill_e2ee.v1` disclosure keys untouched (straight apostrophe in `iCloud's`).

## Verification

- **Automated:** `make typecheck`, `make lint`, `npm test` (including updated/expanded `LibrarySyncSettings.test.tsx`, `LibrarySyncRecoveryDialog.test.tsx`, `SettingsView.test.tsx`, and `M5cSyncUI.test.tsx`). Confirm `git diff crates/` is empty.
- **Live QA (QA role only, isolated disposable HOME + `sync-local-test-backend`, no real iCloud/installed app):**
  - `SET-04` (EN & ZH, Dawn & Ember): Off screen, unified preview, cancel, language switch.
  - `SYN-06` / `SYN-10`: Empty/join preview with auto-kept reading position & note conflicts vs explicit inline metadata/deleted exception; one-pane legacy merge vs local copy-back (verifying zero upload consent on copy-back, blocked evicted download retry, and stale-preview reset).
  - `SYN-07` / `SYN-08`: Connected healthy state, failed-book inline retry, indeterminate `BookWaitingView`, `ReadingPositionPicker`, `HighlightNoteConflictEditor`, `SurvivalReview` two-step delete.
  - `SYN-09`: Paused states (`offline`, `low_space`, `quota`, `siblings`, `unsupported`, `account_changed` / `signed_out` / `switch_account` / `requiresFreshSetup`) and `Disconnect` with refreshed pending upload-item counts.
