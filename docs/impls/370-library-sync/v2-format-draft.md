# 370 — Draft v2 library wire format and publication contract

[Tracking issue](https://github.com/yicheng47/quill/issues/370) · [Architecture](../370-library-sync.md) · [Implementation plan](plan.md)

> [!NOTE]
> This contract defines both the offline simulator mode (`protection_mode = "unencrypted_test_draft"`) and the interoperable provider-managed production mode (`protection_mode = "provider_managed"`). Real cloud transfers remain unreachable behind explicit consent, pre-upload disclosure, and later signed-build qualification (M5b/M6); `unencrypted_test_draft` stays restricted to the offline simulator and `v2_draft/` byte fixtures remain unchanged.

## Protection mode and versioning

Every manifest and writer-owned metadata chunk carries two mandatory top-level header fields that decoders MUST check before full schema parsing:

| Field | Accepted values | Fail-closed rule |
| --- | --- | --- |
| `format_version` | `2` (exact integer) | Reject any other value with `unsupported_format_version`. Never silently downgrade past a newer writer generation. |
| `protection_mode` | `"unencrypted_test_draft"` (offline simulator only) or `"provider_managed"` (production provider-managed storage) | Reject any other string with `unsupported_protection_mode` and no fallback. Reject any manifest/chunk mode disagreement with `protection_mode_mismatch`. Reject `"unencrypted_test_draft"` outside `OfflineSimulator` and reject `"provider_managed"` inside `OfflineSimulator`. |

Checking `format_version` and `protection_mode` before `deny_unknown_fields` parsing guarantees that a future format version or encrypted protection mode carrying additional header fields still reports `unsupported_format_version` or `unsupported_protection_mode` cleanly rather than a generic parse error. Every writer generation and every destination binding MUST stay strictly single-mode: a `provider_managed` manifest referencing an `unencrypted_test_draft` chunk (or vice versa), or a remote peer publishing `unencrypted_test_draft` into a `provider_managed` destination, pauses sync fail-closed with zero fallback or mode mixing.

**Provider-managed storage contract (`provider_managed`).** Production iCloud Drive sync (and later Google Drive) uses `protection_mode = "provider_managed"` with no Quill-managed encryption key, no Quill client-side ciphertext wrapper, no Quill key recovery, and no end-to-end encryption claim. Clients rely strictly on the chosen cloud provider's transport and storage protections and MUST NOT describe `provider_managed` as end-to-end encrypted. Before enabling `provider_managed` sync or uploading any user data, clients on both macOS and iOS MUST present and record explicit user acknowledgement of pre-upload disclosure ID `quill.sync.provider_managed.no_quill_e2ee.v1`: "Quill does not encrypt your books, covers, notes, or chats before uploading them. Synced library objects are stored directly in your cloud storage provider under provider-managed storage, with no Quill-managed encryption key or end-to-end encryption claim." Any future client-side encryption MUST ship under a new, incompatible, explicitly named `protection_mode` with no fallback or downgrade.

## Object namespace under `v2/libraries/<library-id>/`

All synced objects for one library use portable canonical keys under the relative prefix `v2/libraries/<library-id>/`. Inside Apple's system-resolved `iCloud.com.wycstudios.quill` ubiquity container (shared by macOS M4b and iPhone I2b), portable object keys are stored relative to `Documents/` at `Documents/v2/libraries/<library-id>/...`, while legacy files directly under `Documents/` outside `Documents/v2/libraries/` remain untouched. Paths are strict ASCII, case-stable (lowercase only in every path segment), free of colons (`:`), backslashes (`\`), leading or trailing slashes, duplicate slashes, and `.` / `..` segments, making them portable across APFS, iCloud Drive, Google Drive, NTFS, and POSIX filesystems.

| Object class | Relative object key | Ownership and mutability |
| --- | --- | --- |
| Writer manifest | `v2/libraries/<library-id>/writers/<writer-id>/manifests/<generation:020>.json` | Writer-owned, immutable per `(writer_id, generation)` |
| Catalog chunk | `v2/libraries/<library-id>/writers/<writer-id>/chunks/catalog/sha256-<64-hex>.json` | Writer-owned, immutable, content-addressed |
| Reading state chunk | `v2/libraries/<library-id>/writers/<writer-id>/chunks/reading_state/sha256-<64-hex>.json` | Writer-owned, immutable, content-addressed |
| Annotations chunk | `v2/libraries/<library-id>/writers/<writer-id>/chunks/annotations/sha256-<64-hex>.json` | Writer-owned, immutable, content-addressed |
| Per-book chat history chunk | `v2/libraries/<library-id>/writers/<writer-id>/chunks/chats/sha256-<64-hex>.json` | Writer-owned, immutable, content-addressed |
| Orphan chat messages chunk | `v2/libraries/<library-id>/writers/<writer-id>/chunks/orphan_chats/sha256-<64-hex>.json` | Writer-owned, immutable, content-addressed |
| Shared book or cover blob | `v2/libraries/<library-id>/blobs/sha256-<64-hex>` | Library-shared, immutable, content-addressed raw bytes |

`<generation:020>` is the canonical 20-digit zero-padded base-10 representation of `generation` (`00000000000000000001` through `09223372036854775807`). Unpadded names such as `1.json` or generation `0` are rejected.

Per-book chat chunks use flat content-addressed filenames under `chunks/chats/` while storing the exact `book_id` inside both the manifest's `chunks.chat_histories` map and the chunk JSON envelope. Keeping `book_id` out of filesystem path segments avoids APFS/NTFS case-folding collisions when existing desktop lowercase UUIDs and iOS uppercase UUIDs coexist, and avoids creating one remote directory per book.

## Digest convention and verification

Digests follow Quill's existing SHA-256 convention using a maintained cryptographic library (`sha2` on desktop Rust, `CryptoKit.SHA256` on Apple platforms):

- In JSON payloads (`digest` fields on `ChunkRef`, `BlobRef`, and `ContentRef`), digests are exact 71-byte lowercase strings: `sha256:<64 lowercase hex>`.
- In object keys, the colon is replaced with a hyphen (`sha256-<64 lowercase hex>`) for Windows/macOS path safety.
- Uppercase hex, truncated digests, placeholder strings, or mismatched prefixes are rejected without normalization.
- Readers MUST verify `actual_bytes.len() == expected.byte_length` and `SHA256(actual_bytes) == expected.digest` over the exact raw stored bytes BEFORE JSON decoding or blob installation.

## Domain partitioning and full-view manifests

Each writer generation publishes a complete merged view of that writer's `ReplicaState` split into writer-owned chunks so hot updates never re-upload cold domains:

| Chunk kind | Included M2 domains | Reuse behavior |
| --- | --- | --- |
| `catalog` | `books`, `collections`, `collection_memberships` | Reused unchanged on page turns, annotation edits, and chat turns |
| `reading_state` | `reading_states` | Only metadata chunk rewritten on a normal page turn |
| `annotations` | `highlights`, `bookmarks`, `vocab_words` | Reused unchanged on page turns, catalog edits, and chat turns |
| `chat_history` (one per `book_id`) | `chats` with `chat.book_id == book_id` and `chat_messages` belonging to those chats | Unchanged books' chat chunks are reused verbatim |
| `orphan_chat_messages` | `chat_messages` whose parent `chat_id` is absent from `chats` | Emitted only when unseen-parent chat messages exist; preserves M2 unseen children losslessly |

Empty sections are omitted from the manifest (`null` for singleton chunks, `{}` for `chat_histories`). A present chunk reference MUST decode to a non-empty payload; an empty chunk file fails closed.

Every record preserves its full M2 causal history: surviving multi-value `FieldRegister` candidates (unresolved reading-position conflicts and competing highlight notes), per-field `supersedes` version vectors, `LifecycleState::Deleted` markers with `covered_fields`, `LifecycleState::Alive` markers with carried `suppressed_fields`, and unseen/unparented children.

### Shared blobs, deleted history, and pending remote downloads

`manifest.blobs` lists the exact, deduplicated set of `BlobRef` entries required by currently alive books in `state.project().content_refs`, sorted strictly ascending by `digest`:

- Two alive books sharing identical file or cover bytes share one `BlobRef` and one immutable object under `blobs/sha256-<64-hex>` while keeping independent `BookRecord` IDs, metadata, reading states, and annotations.
- Two books (alive or deleted) declaring the same `digest` with conflicting `byte_length` values fail closed.
- A deleted book keeps its full `BookRecord` and deletion coverage in `catalog`, even if its never-uploaded blob is gone locally and absent from `blobs/`. Because the book is suppressed from `project().content_refs`, its blob is omitted from `manifest.blobs` unless another alive book references the same digest.
- A published remote book awaiting local download remains alive in `catalog` and listed in `manifest.blobs`. When planning a new generation, the publisher satisfies any blob already confirmed remotely from its known-remote inventory without needing local bytes, so an unrelated local edit publishes and confirms without blocking on the download.

## Canonical encoding and ordering

Writers emit compact UTF-8 JSON with no BOM, no trailing newline, no insignificant whitespace, unescaped forward slashes (`/`), and strictly ascending UTF-8/ASCII object keys at every nesting depth (matching Rust `serde_json::to_vec` on alphabetically ordered structs and Swift `JSONEncoder` with `[.sortedKeys, .withoutEscapingSlashes]`):

- Every wire struct MUST be encoded as a JSON object (positional JSON arrays for structs are rejected at every depth), MUST emit all declared fields explicitly (`null` for `None`, `[]` for empty candidate arrays, `{}` for empty maps), and MUST reject both unknown fields and missing declared nullable fields on decode.
- `FieldRegister.candidates` MUST be normalized and ordered strictly descending by `AuthoringPair` (unsigned 16-byte UUID bytes first, then numeric counter), with no duplicate authors and no superseded candidates on the wire.
- `manifest.blobs` MUST be ordered strictly ascending by `digest` with no duplicates.
- Readers hash the exact stored bytes for digest verification rather than re-serializing, so minor valid JSON formatting differences such as control-character escape forms (`\b` vs `\u0008`) never break cross-client verification.

## Portable wire IDs, UTF-8 text, and exact numbers (I1 findings)

To eliminate the Swift/Rust parity hazards discovered during I1 (`quill-ios` PR #44):

1. **Strict ASCII wire IDs validated before map insertion.** Never normalize or silently rewrite any ID:
   - `library_id`: 1–128 bytes matching `[a-z0-9][a-z0-9_-]{0,127}`.
   - `writer_id`: exact 36-byte canonical lowercase hyphenated UUID (`[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}`). Uppercase hex, braces, URNs, and unhyphenated 32-char UUIDs fail closed.
   - Entity IDs and cross-record references (`book_id`, `highlight_id`, `bookmark_id`, `vocab_id`, `collection_id`, `chat_id`, `chat_message_id`): 1–128 bytes matching `[A-Za-z0-9][A-Za-z0-9_-]{0,127}`. This accepts desktop lowercase UUIDs, iOS uppercase `UUID().uuidString` IDs, ULIDs, and all M2 fixtures verbatim while preventing Swift `Dictionary<String, _>` canonical Unicode folding on map keys.
   - `media_type`: 1–128 bytes matching lowercase ASCII `type/subtype` (`[a-z0-9][a-z0-9.+-]*/[a-z0-9][a-z0-9.+-]*`).
   - Lifecycle `covered_fields` / `suppressed_fields` keys: restricted to the exact known synced field names for each entity type, with non-empty version vectors.
2. **Unrestricted UTF-8 user text with byte-exact NFC/NFD preservation.** Titles, authors, descriptions, genres, highlight notes, selected text, bookmark labels, vocabulary terms/definitions/context, chat titles/messages, and EPUB/PDF locators accept any valid UTF-8 and MUST preserve distinct composed (NFC) and decomposed (NFD) byte sequences without normalization. Swift implementations MUST compare and group these strings by raw UTF-8 bytes rather than Swift's default canonical Unicode `String ==`.
3. **Exact integer bounds across Rust, Swift, and SQLite.** The wire format contains zero floating-point fields. Decoders reject fractional numbers (`1.0`), scientific notation (`1e2`), `-0`, and leading zeros. All JSON numbers MUST fit in signed 64-bit integer range (`i64::MIN..=i64::MAX`), and field bounds are enforced strictly:
   - `generation`, `AuthoringPair.counter`, `supersedes` entries, `reviews.writer_increments` entries, `chat_message.order`, and chunk/blob `byte_length`: `1..=9_223_372_036_854_775_807` (`1..=i64::MAX`).
   - `reviews.base_count` and checked `reviews.total`: `0..=i64::MAX`.
   - `created_at` and `next_review_at`: `i64::MIN..=i64::MAX`.
   - `collection.sort_order`: `i32::MIN..=i32::MAX`.
   - `reading_state.progress`: `0..=100` (`finished` requires `100`).
   - Counter allocation, chat message order allocation, review totals, and generation advancement use checked arithmetic and fail without mutating state on overflow.
4. **Strict JSON pre-validation.** Before deserializing into maps, decoders scan the full UTF-8 JSON object with bounded payload size (32 MiB) and container depth (32), rejecting duplicate object keys at EVERY nesting depth after full `\uXXXX` and UTF-16 surrogate-pair decoding, lone surrogates, unescaped control bytes `< 0x20`, and trailing bytes.

## Privacy and fail-closed guarantees

Wire manifests and metadata chunks exclude all local-only and sensitive state: local `file_path` and `cover_path`, device-derived `pages`, app settings, provider account data, installation tokens, `device_uuid`, OAuth tokens, API keys, secrets, and raw SQLite/WAL database files. Because every wire struct uses `deny_unknown_fields` and validates exact object shapes, types, and keys, injecting any private field or placing raw SQLite bytes at a metadata key fails closed before use. Book and cover blob payloads also reject recognizable SQLite database (`SQLite format 3\0`), SQLite WAL, and SQLite rollback-journal headers before staging and during blob verification, even when lengths and digests match.

Reconstruction also fails closed on:

- Any byte-length or SHA-256 digest mismatch between a manifest reference and stored bytes.
- Any cross-library, cross-writer, wrong-kind, wrong-generation, or wrong-`book_id` object.
- Any duplicate `chat_id` or `chat_message_id` across chunks, any chat message inside a per-book chunk whose `chat_id` is absent from that chunk's `chats`, or any `orphan_chat_messages` entry whose `chat_id` exists in `chats`.
- Any discrepancy between `manifest.blobs` and the reconstructed live books' required `content_refs`.
- Cross-writer aggregate wire violations when merging reconstructed writer views: conflicting byte lengths declared for the same shared digest across writers, or a merged vocabulary `reviews.total` exceeding `i64::MAX`.

## Minimal provider object contract

The offline publication simulator (`crates/quill-core/src/sync/publish/`) defines five object-level operations (`SyncObjectProvider`):

- `put_immutable(key, bytes)` — stages new bytes locally (`Staged`), returns `AlreadyStaged` / `AlreadyConfirmed` on idempotent retry of identical bytes, and rejects divergent bytes at any staged or confirmed key with `OccupiedKeyConflict`.
- `confirmation_status(key)` — reports `Missing`, `Staged`, `Confirmed`, or `Failed` with verified `(byte_length, digest)` metadata, keeping local staging strictly distinct from remote confirmation.
- `head(key)` — inspects metadata of a visible remotely confirmed object without downloading its body.
- `get(key)` — reads bytes of a visible remotely confirmed object (`NotFound` when missing, staged-only, or hidden under partial visibility).
- `list_prefix(prefix)` — lists visible remotely confirmed objects in ascending key order.

Publication stages new blobs and metadata chunks before staging the manifest, and declares a generation `Confirmed` only when the manifest AND every newly uploaded blob and chunk report remote `Confirmed` status with exact expected length and digest (even under delayed, failed, repeated, or reordered confirmation). On the reader side, partial visibility (missing chunk for a newer manifest) skips the incomplete generation and retains the newest prior verified complete generation, whereas unsupported format versions, unsupported protection modes, and corrupt/misplaced objects fail closed immediately.

## Checked-in byte fixtures

Versioned byte fixtures live in two sibling directories under `crates/quill-core/src/sync/format_fixtures/` (completely separate from `crates/quill-core/src/sync/fixtures/`, whose Git tree `17ab234b180a4aaf11659f6def6deb8812e9d978` is pinned by I1):

### Offline draft fixtures (`v2_draft/`, byte-identical)

- `cases/01_full_library_and_page_turn_reuse/`: two immutable generations proving full 9-domain preservation, competing notes, and exact chunk/blob reuse across a page turn.
- `cases/02_deleted_book_missing_blob_and_unseen_children/`: deleted book history without its never-uploaded blob, deletion survival, and unparented children including `orphan_chat_messages`.
- `cases/03_unicode_nfc_nfd_and_exact_integers/`: verbatim mixed-case desktop/iOS UUID entity IDs, distinct NFC vs NFD strings across notes/annotations/locators, and exact `i64`/`i32` boundary values.
- `cases/04_two_writer_merge_and_remote_book_reuse/`: two independent writers sharing immutable blobs and merging deterministically.
- `negative/`: raw rejected byte files and `cases.json` covering unsupported format versions, unsupported protection modes, digest/length mismatches, SQLite database and WAL blob headers, positional arrays for structs, missing declared nullable fields, cross-library/cross-writer/misplaced objects, nested and `\uXXXX`-escaped duplicate keys, invalid wire IDs, non-canonical uppercase writer UUIDs, non-positive counters/orders, integer overflow and floats, forbidden private fields, duplicate cross-chunk chat records, raw SQLite header bytes, and manifest blob inventory mismatches.
- Short local filenames under `cases/*/objects/` (mapped to exact canonical `object_key` values in `case.json`) and a scoped `.gitattributes` keep paths well below Windows `MAX_PATH` and preserve exact raw bytes under `core.autocrlf=true`.

### Production `provider_managed` fixtures (`v2_provider_managed/`)

- `cases/01_provider_managed_round_trip/`: two immutable writer generations in `provider_managed` mode covering EPUB, PDF, cover, highlights/notes, bookmarks, vocabulary, collections, chats, and single-page-turn chunk/blob reuse (same schema, canonical sorted keys, and SHA-256 verification rules as `v2_draft`, with `protection_mode = "provider_managed"`).
- `cases/02_two_writer_provider_managed_merge/`: two independent writers (macOS + iPhone) sharing immutable EPUB and cover blobs and merging deterministically in `provider_managed` mode.
- `negative/`: raw rejected payloads verifying cross-mode isolation (`provider_managed` manifest + `unencrypted_test_draft` chunk and vice versa failing closed with `protection_mode_mismatch`), future `"e2ee_v1"` failing closed with `unsupported_protection_mode` and zero fallback, and omitted `protection_mode` failing closed with `malformed_json`.

## Integration notes for iPhone I2 and desktop M5b

1. **Pre-upload disclosure and consent gate (`IcloudConsent`).** Both macOS M5b and iPhone I2b MUST present disclosure `quill.sync.provider_managed.no_quill_e2ee.v1` before creating a `provider_managed` destination or uploading any object, making clear that Quill itself does not encrypt books, covers, notes, or chats and makes no end-to-end encryption claim. Never enable automatic transfers from startup defaults, environment variables, URLs, or development builds.
2. **Container namespace (`Documents/v2/libraries/<library-id>/...`) and staging isolation.** Under the system-resolved `iCloud.com.wycstudios.quill` container, both macOS and iOS store portable `ObjectKey` values (`v2/libraries/<library-id>/...`) relative to `Documents/`, scoping every read, write, and listing strictly beneath `<ubiquity-container>/Documents/v2/libraries/<library-id>/` (observed via `NSMetadataQueryUbiquitousDocumentsScope`) while leaving legacy files directly under `Documents/` outside `Documents/v2/libraries/` completely untouched. Keep canonical library-relative subdirectories (including M5a's `v2/libraries/<library-id>/migrations/sha256-<64-hex>.json`) distinct from writer manifests, shared blobs, and writer pruning. Stage temporary files in app-local non-ubiquitous storage before placing verified immutable objects inside a short `NSFileCoordinator` write off the main/UI thread, rejecting symlinks (including at `Documents`), path aliasing, conflict copies, and different-byte overwrites.
3. **Upload confirmation vs local staging and placeholder downloads.** Never infer cloud upload completion from local file presence. Observe `NSURLUbiquitousItemIsUploadedKey`, `NSURLUbiquitousItemIsUploadingKey`, `NSURLUbiquitousItemUploadingErrorKey`, `NSURLUbiquitousItemDownloadingStatusKey`, and `NSURLUbiquitousItemHasUnresolvedConflictsKey` asynchronously outside file coordination. Request downloads for evicted or `.icloud` placeholder items with bounded concurrency, backoff, low-space protection, and cancellation so a delayed cover never blocks reading EPUB or PDF books, and verify exact byte length and SHA-256 over materialized bytes before acknowledging or installing.
4. **Opaque account identity and sibling-library ambiguity.** Compare Apple `ubiquityIdentityToken` handles exclusively via native Objective-C `isEqual:` (never archived byte equality), persist archived token bytes only in local non-synced secure storage (`secrets.db` on macOS, local Keychain on iOS), observe `NSUbiquityIdentityDidChange` on an active run loop, pause immediately on sign-out or account change, invalidate stale callbacks before commit or UI dispatch, and require explicit confirmation (`AccountSwitchConfirmation` on desktop) before switching accounts. Discover sibling directories under `Documents/v2/libraries/` on every reconciliation pass; report ambiguity (`WorkerState::AmbiguousSiblings` / `SiblingDiscoveryReport`) and never auto-join or advance `last_verified_sync_at` across siblings.
5. **Swift ↔ Rust compatibility check procedure (`quill-ios` I2b).** Pin `crates/quill-core/src/sync/format_fixtures/v2_provider_managed/` from the landed M4b commit, place each object under `<temp-container>/Documents/<object_key>`, verify exact byte lengths and `CryptoKit.SHA256` digests before decoding, confirm `format_version == 2` and `protection_mode == "provider_managed"` on manifests and chunks, assert normalized `ReplicaState` and `ReplicaProjection` parity across `01_provider_managed_round_trip` (including Gen-2 chunk/blob reuse) and `02_two_writer_provider_managed_merge`, verify Swift re-encoded `provider_managed` objects decode identically in Rust, and confirm all 4 `negative/cases.json` payloads fail closed with zero fallback or mode mixing.
6. **M5b worker and event wiring.** Desktop M5b connects the Settings UI and recovery flows to `Core::sync_worker` (`SyncWorker::attach`, `flush_now`, `trigger_manual_retry`, `trigger_repair`, `disconnect`), consumes redacted `sync:status-changed` (`SyncWorkerStatus`) and `sync:library-updated` (`AffectedIdsEventPayload`) events, and exposes zero iCloud controls on Windows.

## Working interoperability decisions and remaining qualification gates

The following decisions govern M4b, M5, and Swift I2 alignment while keeping real transfers gated until M5b/M6 sign-off:

1. **Provider-managed storage mode (`provider_managed`).** The first production release uses explicit user opt-in to `provider_managed` storage without an extra Quill encryption key, with no Quill-managed key recovery, no end-to-end encryption claim, and mandatory pre-upload disclosure (`quill.sync.provider_managed.no_quill_e2ee.v1`) stating that Quill itself does not encrypt uploaded books, covers, notes, or chats. Any future client-side encryption MUST use an incompatible, explicitly identified `protection_mode` with no fallback or downgrade. Production transfers remain unreachable from app UI, renderer commands, environment overrides, and URLs until explicit M5b enablement and M6 two-Mac/device qualification.
2. **Signed 64-bit wire integer ceiling.** All portable stored and wire integers are capped to signed 64-bit range (`i64::MIN..=i64::MAX`, with positive counters, generations, message orders, byte lengths, and checked review totals in `1..=i64::MAX` / `0..=i64::MAX`) so values stay exact across Rust, Swift (`Int64`/`NSNumber`), and SQLite (`INTEGER`).
3. **Raw-byte hashing, semantic cross-client equality, and same-writer retry stability.** Readers MUST always hash exact stored bytes before decoding. Across clients (desktop Rust and Swift iOS), interoperability requires equal normalized semantics — including exact UTF-8 scalar sequences where NFC and NFD remain distinct for user text — without requiring byte-identical JSON re-encoding across different encoders (such as `\b` vs `\u0008`). Retries from the **same writer** MUST reproduce the exact pinned staged bytes across interruptions and restarts.
4. **Verbatim legacy entity IDs and asset validation for M5a/I3.** Retain valid entity IDs matching `[A-Za-z0-9][A-Za-z0-9_-]{0,127}` (covering desktop lowercase UUIDs and iOS uppercase `UUID().uuidString` IDs) verbatim without case-folding or rewriting. Reject incompatible legacy IDs with recoverable preview diagnostics in M5a/I3, hash actual local assets to canonical `sha256:<64 lowercase hex>`, flag empty or unreadable files, and never silently rewrite source data or IDs.
