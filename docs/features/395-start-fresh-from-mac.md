# 395 — Start fresh from this Mac

[Tracking issue](https://github.com/yicheng47/quill/issues/395) · [Library Sync](370-library-sync.md) · [Mission brief](../impls/briefs/395-start-fresh-from-mac.md)

## Motivation

Earlier Quill versions can leave unreadable records and missing originals in iCloud. Both existing recovery paths rely on those files. A reader who trusts this Mac needs to start syncing its library without importing those records, then remove the entire earlier library if they choose.

## Scope

Jason approved option 1A and a full legacy reset on 2026-12-30. The design lives in the private `YeelinksCo/yeelinks_design` repo at `quill/desktop/specs/395-start-fresh-from-mac.pen`, revision `8c536a1`, page `01 · Start fresh from this Mac`. The frames use example counts. Render measured values in English and Chinese.

| Frame | Behavior |
|---|---|
| 1A `EWlae` | Offer **Start fresh from this Mac** as a third choice alongside Merge and Copy, including when recovery is blocked. Mark Merge as recommended. Leave all options unselected until the reader chooses one, then preview only that option. Omit alternative 1B. |
| 02 `j5b9I`, 03 `rHzpO` | Verify local originals independently. Show local counts, identify missing local books and block an empty or incomplete library. Switching mode or refreshing clears earlier choices and consent. Keep the canonical upload disclosure unchecked. |
| 04 `LXUsf`, 05 `Nahmf` | Explain that earlier iCloud-only data will be left out. Require explicit upload confirmation. Show verification in progress. Preserve both copies during setup, cancellation and retry. |
| 06 `heM6q`, 07 `OKt5c` | Once the new upload is verified, the originating Mac offers **Review reset**. Show the full scope including unreadable files, warn about irreversible loss across devices and ask the reader to quit older clients. Focus Cancel. The destructive action names the total file count. Cancel preserves the earlier library and leaves new sync running. |
| 08 `BfkLY`, 09 `nOu8I`, 10 `VkaTJ`, 11 `oGthD` | Confirm completion only after rechecking. Done returns to normal settings. A changed inventory requires fresh review. Prevent duplicate resets during execution. After interruption, show the remaining scope and require renewed confirmation. |

### Data boundaries

This is an explicit exception to the earlier-files recovery choices in #370. Keep the ordinary empty-destination guard, Merge, Copy, existing v2 join, account isolation and single-library rules. Offer this path only when discovery is complete, the account is verified, earlier Quill data exists and there is no current v2 library. A missing bound library, uncertain account, existing upload or incomplete listing cannot qualify as fresh.

Create the normal default library from this Mac's current data. Avoid importing earlier cloud records or replaying stale deletions. Preserve local books, annotations and offline edits. A returning device must not silently resurrect stale records or discard unsynced edits. Revalidate each preview and bind authorization to the account, library and source state in the core. A new device creating a v2 library during the preview invalidates it.

Upload consent never authorizes deletion. Only after verifying publication of this Mac's new library may the reader separately authorize a **full reset of the earlier Quill library**. Include all its books, covers, logs, snapshots, device records, old database files and legacy directories, including placeholders, stale, unreadable and incompatible entries. Identify ownership by the legacy storage layout. A failed content parse does not exempt a legacy file. Stop if enumeration or ownership is uncertain. Protect unrelated files, the container root, all of `Documents/v2/` and the local library. Never expose arbitrary paths for deletion or follow links outside the legacy scope.

Revalidate the account, destination, verified upload and reviewed inventory before deletion. Stop on changes, including later writes from older apps. Never turn confirmation into permission for future automatic cleanup. A partial reset stays incomplete until the remaining legacy data is removed and absence is verified. Preserve the new library across cancellation, failure, restart and retry.

## Implementation phases

1. Extend the Rust sync authority, planner and iCloud backend with independent local preview, verified publication and separately confirmed scoped reset. Cover behavior with isolated backend tests first.
2. Wire the existing desktop bridge and settings flow, including keyboard focus, localization and state recovery. Align the affected earlier-files guidance in #370 with this narrowly scoped exception.
3. Run independent review and the selected live checks on the reviewed candidate before opening the PR.

## Verification

Use synthetic libraries and disposable homes only. Rehearse just the relevant portions of the [regression cases](../tests/regression/README.md) on Mac with the development test backend. Record evidence in `docs/tests/runs/395-start-fresh-from-mac-mac.md`. This is a feature pass, separate from signed iCloud qualification.

| Check | Why and expected result |
|---|---|
| SET-04 | The new choice and dialogs affect Settings. Exercise EN/ZH, light/dark, minimum width, keyboard navigation, default Cancel focus, mode switching and disclosure reset. |
| SYN-06 | A new first-sync path creates the default library. Show no writes before consent, verify upload and join a second profile with readable books and correct notes and progress. |
| SYN-09 | Preview and reset cross an account boundary if state changes. Switch the simulated account, introduce an existing destination and change the inventory between preview and confirmation. Require a new check and preserve data. |
| SYN-10 | Merge and Copy share this entry. Preserve their behavior including copy-back with sync off and no cloud writes. Rehearse a stale device joining without resurrection or silent loss of offline edits. |
| 395-A | A blocked legacy source must allow an independently complete Mac to proceed. Missing local originals and empty libraries block. Interrupt upload and verification, then retry. Earlier files remain untouched until separate reset confirmation. |
| 395-B | Seed old books, covers, records, placeholders and incompatible bytes. Cancel, then confirm a full reset. Check all legacy files and directories disappear, while local, v2 and unrelated file contents survive. |
| 395-C | Interrupt deletion or simulate a late write. Check count and retry behavior, fresh confirmation and absence of false success. Test unsafe paths, unknown ownership and incomplete discovery in isolated core tests. |
