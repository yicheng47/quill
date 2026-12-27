# 370 — Local-first library sync

[Tracking issue](https://github.com/yicheng47/quill/issues/370) · [Reviewed architecture](../impls/370-library-sync.md) · [Implementation tasks](../impls/370-library-sync/plan.md)

## Motivation

Readers should be able to switch devices without losing a page, note or book. Quill must remain usable offline from first launch. The retired engine could lose a note when a second device changed its color, or mark a book finished while leaving it at 42%.

## Scope

Keep the working library local. Sync is optional and off by default. A reader can connect one destination, preview joining an existing library, retry interrupted transfers and disconnect while keeping downloaded books. Use the reader’s storage directly with no Quill account or subscription. Never send the database, WAL, credentials, private settings or machine-specific paths.

Support iCloud first on Mac and compatible iPhone builds. Keep Windows local-only until Google Drive follows on Mac and Windows. Qualify each phone pairing separately. Legacy recovery must leave the source intact and offer a local-only path.

## Implementation phases

- M1 removed legacy desktop sync. M2 proves library changes converge offline. The first slice, M2a, covers reading state and highlight notes and colors.
- M3 captures durable edits and transfers. M4 connects iCloud. M5 adds recovery and user controls. M6 qualifies the iCloud release. M7 adds Google Drive.

M2a has no UI. Before implementing the desktop flows, settle them in `quill/desktop/specs/370-library-sync.pen` in the private design repo and record the approved node IDs here. The [milestone decisions](../impls/370-library-sync.md#decisions-by-milestone) identify the remaining product choices.

## Verification

For M2a, use two offline replicas and shared fixtures. Finish at 100% without losing the resume location. Preserve independent note and color edits, divergent positions and competing note texts. Repeated delivery in either order must converge. There is no live app check for this isolated merge code.

For the integrated feature, follow the [device matrix](../impls/370-library-sync.md#m6--qualify-the-icloud-release). Verify offline use, EPUB and PDF round trips, edits on disconnected devices, recovery after interruption, account isolation and safe legacy migration before claiming compatibility.
