# 370 — Local-first library sync

[Tracking issue](https://github.com/yicheng47/quill/issues/370) · [Reviewed architecture](../impls/370-library-sync.md) · [Implementation tasks](../impls/370-library-sync/plan.md)

## Motivation

Readers should be able to switch devices without losing a page, note or book. Quill must remain usable offline from first launch. The retired engine could lose a note when a second device changed its color, or mark a book finished while leaving it at 42%.

## Scope

Keep the working library local. Sync is optional and off by default. A reader can connect one destination, preview joining an existing library, retry interrupted transfers and disconnect while keeping downloaded books. Use the reader’s storage directly with no Quill account or subscription. Never send the database, WAL, credentials, private settings or machine-specific paths.

Support iCloud first on Mac and compatible iPhone builds. Keep Windows local-only until Google Drive follows on Mac and Windows. Qualify each phone pairing separately. Legacy recovery must leave the source intact and offer a local-only path.

## One iCloud library per user

One Apple Account has one active Quill library across Mac and iPhone. Quill finds it automatically. The reader reviews changes and confirms sync on each device. A local-only copy and files retained for recovery are never additional sync destinations. Keep library IDs internal.

| What Quill can verify | Required behavior |
| --- | --- |
| The account is new to sync and discovery is complete with no v2 library | Only new iCloud v2 setup uses the exact library ID `default`, rooted at `Documents/v2/libraries/default/` in the account’s container. Use this ID for first legacy conversion too. Each device keeps its own writer ID. |
| Exactly one existing v2 library | Use its existing ID in place, even if created by an older build. Validate it and any saved binding before connecting. Never create a parallel default, rename a folder or rewrite history to change IDs. |
| Account, history, consent or discovery is uncertain | Pause, preserve local work and allow another check. A missing bound library, incomplete upload or placeholder is not proof of a fresh account. Only resume a proven same-account interrupted setup for its original destination. |
| More than one v2 library, including a conflict introduced later by an older build | Block first connection and pause active cloud writes, deletions and pruning. Keep local reading available. Show one localized explanation and a way to recheck. No picker, codes, switching, automatic winner, merge or cleanup. |
| Only files from earlier versions of Quill | Keep the existing recovery and local-only paths. Preserve originals and backups. Copying locally leaves sync off. |

Enforce the rule at the application’s sync authority on every route, including direct requests, migration, restart, retry and reconnect. Keep provider, verified account identity and library ID together. Matching `default` on different accounts never grants access to earlier history or consent. Keep per-device consent unchecked on fresh setup and revalidate the account, destination and current preview before writing. Existing late-write and stale-preview protections still apply.

When two updated devices both see an empty container, they must target the same path. If one discovers the other's upload before confirmation or publication, preserve work and require a fresh review where needed. If both publish before seeing the other, retain both writers and reconcile through normal verified sync. Never assume a global filesystem lock or silently discard a divergent edit. This rule prevents updated clients from intentionally creating competing destinations. It cannot prevent old clients or external tools from creating extra folders.

### Design and validation

The one-library decision supersedes earlier multi-library controls in M5b. See the saved Pencil spec `quill/desktop/specs/370-icloud-sync-experience.pen` in the private design repo. Frames `QHnGr`, `WyirN`, `tlvpW` (overview `sGRRX/F6OnEm`), `YbN0R` and `zskAm` cover discovery and the direct sync preview. An empty Mac and a populated Mac are alternative previews. Keep the existing approval and recovery safeguards. Other proposals on this canvas, including fresh-start and cleanup actions, are outside this change.

Use isolated synthetic storage only for this change. Exercise SET-04 in English and Chinese to check setup, cancellation and retry without ID or picker controls. Rehearse the relevant parts of SYN-06 for first setup, reuse and round-trip, SYN-09 for account changes, collisions, pending work and reconnect, and SYN-10 for the destination chosen by legacy conversion and the write-free copy path. Test two stale empty previews, independent publications before mutual visibility, a sole existing random ID, a duplicate appearing before confirmation and after connection, and two different accounts both using `default`. Confirm the stored paths, preserved records and lack of writes while blocked. Signed runs and SYN-11 device qualification remain separate.

## Implementation phases

- M1 removed legacy desktop sync. M2 proves library changes converge offline. The first slice, M2a, covers reading state and highlight notes and colors.
- M3 captures durable edits and transfers. M4 connects iCloud. M5 adds recovery and user controls. M6 qualifies the iCloud release. M7 adds Google Drive.

## Desktop controls for M5b

Use option A in `quill/desktop/specs/370-library-sync.pen` in the private design repo. The preview stays in Settings → Library Sync so readers can see counts, differences and upload terms together. Use a short dialog for disconnect. These choices apply to the opt-in flow under development. Ordinary builds stay local until qualification.

| Pencil node | Behavior |
| --- | --- |
| `k8WPD7` | Offer one destination on eligible Macs. Opening Settings reads local state only. “Check iCloud” authorizes read-only inspection of the current account. Hide the controls on unsupported platforms. |
| `W0qYu`, `P5hNk` | Show join or create preview with additions in each direction, overlap, missing originals and decisions. Show actual counts. Cancel without binding or changing either library. Recheck account, library and source freshness before applying. |
| `XlEtJ` | For each uncertain edit, show the item and both values. Require an explicit choice from the engine’s allowed options. The sample shows the result of selecting both positions. If no choice is safe, preserve both sources and explain what needs attention. |
| `cSglC`, `Q0nA9r`, `ZVdHx` | Show pending uploads and downloads, last verified sync, manual sync and retry. Download books automatically while space allows. A local write alone never advances the last verified time. |
| `i5QsCB`, `w5CPv`, `px0Ii`, `ebql0` | Detect legacy evidence locally at launch. Offer Later and a persistent recovery entry. Inspect only after explicit action. Preview one-time copy-back with sync off or recovery into the new library. Verify originals, keep a local backup, support restart and preserve older files. |
| `Xmo1b`, `IYcyp` | Pause for offline, account, quota, verification and conflicting iCloud data. Preserve pending work and offer a recheck. Warn about pending work before disconnect. Retain local books and edits and leave iCloud untouched. Use the left side of `IYcyp` for confirmations. Its right side is the unused alternative. |

Before any upload, describe the synced data and show the [storage disclosure](../impls/370-library-sync/v2-format-draft.md) with acknowledgement `quill.sync.provider_managed.no_quill_e2ee.v1`. Quill adds no encryption to books, covers, notes, highlights or chats. These rely on iCloud protection. Deleted files can still consume storage. Private settings and credentials stay local. Start unchecked, require explicit confirmation for this device, account and library and never transfer consent. Local copy-back requires no upload acknowledgement.

Keep the layout usable at the minimum window size and in English, Chinese, light and dark themes. Move focus into dialogs and back to their trigger, support keyboard navigation and name pending, paused and failed states in text. Later reader and library conflict controls belong to M5c.

M5b enforces single-library destination isolation without new storage tables or schema changes. Local sync history (`sync_*` causal records, tombstones, deleted notes, pending dirty revisions, staged work, and non-local migration baselines) is bound to one `(provider, account_id, library_id)` destination. When another destination's history is retained — or ownership and isolation cannot be proved, even with empty dirty queues or across two accounts sharing the same `library_id` — Quill blocks switching before binding, mutation, or publication and never drops old history to make a switch pass. Readers can safely return to the original Apple Account and library or stay disconnected for offline reading; clean switches with no retained foreign history and same-account cancelled-setup retries remain supported. Separate per-destination histories are deferred to a later provider-switching milestone.

## Reader and library controls for M5c

Use the same private Pencil file, `quill/desktop/specs/370-library-sync.pen`. Follow the existing reader and library controls in the running app. These examples show selected states in a single-device window. Omit sync affordances in unsupported builds and when no state requires them.

| Pencil node | Behavior |
| --- | --- |
| `iLbJB`, `Jlsuw` | Use option A. When saved positions differ, show the count in the progress controls. Opening a book uses the projected position. An already open reader stays on its own page. Each choice shows status, progress and chapter or PDF page when known. Use a neutral label when origin is unknown. Opening or dismissing the picker leaves every version intact. Only explicit confirmation resolves the competing positions across devices. |
| `S5JGnz`, `WFiMP` | In the reader and Highlights, show the number of distinct note versions and offer Review. Display all versions including a cleared note. Let the reader use one text or edit a combined draft. Save replaces only versions reviewed. Cancel retains all versions. Preserve a draft on a newer change, prompt to review it and never expose raw identifiers. |
| `J4NL9N`, `oNxIJ` | Represent pending and failed downloads in grid and list views without changing reading progress. Open only verified books. Missing covers use the normal fallback. Show retry, offline, low-space or disconnected guidance as appropriate. Open the file on arrival only if the reader is still waiting for it. Leaving the reader must never pop a new window. |
| `WFiMP` | For a book or highlight retained because of an unseen edit during deletion, explain why and offer Keep or Delete. Show the specific item and consequences before deleting. Cancel keeps the conflict. Reject a stale confirmation if the affected item or its descendants changed. Use the same interaction for other applicable surviving records. |

Keep long notes and lists accessible in narrow windows. Use localized English and Chinese text, keyboard actions, predictable focus return, readable light and dark surfaces and explicit status text. Avoid rendering a note as resolved, or a book as available, before the core confirms it.

Exercise LIB-06, RDR-01, RDR-04 and RDR-06, plus the scenarios in the M5c brief. Verify both sides of a two-library simulation including a new edit during resolution. Record unavailable real iCloud and signed-device checks for M6.

## Verification

For M2a, use two offline replicas and shared fixtures. Finish at 100% without losing the resume location. Preserve independent note and color edits, divergent positions and competing note texts. Repeated delivery in either order must converge. There is no live app check for this isolated merge code.

For the integrated feature, follow the [device matrix](../impls/370-library-sync.md#m6--qualify-the-icloud-release). Verify offline use, EPUB and PDF round trips, edits on disconnected devices, recovery after interruption, account isolation and safe legacy migration before claiming compatibility.
