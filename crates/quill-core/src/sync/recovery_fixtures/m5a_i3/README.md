# M5a / I3 Portable Recovery & Migration Baseline Fixtures (#370)

This directory contains portable, synthetic input cases and expected outcomes for `#370` M5a recovery and `quill-ios` I3 cross-platform migration/join interoperability. It lives outside the pinned M2 fixture tree (`crates/quill-core/src/sync/fixtures/`, Git tree `17ab234b180a4aaf11659f6def6deb8812e9d978`) and outside the pinned M3b draft v2 format fixture tree (`crates/quill-core/src/sync/format_fixtures/v2_draft/`, Git tree `06313e054b4ac69b6f58e03052b56bc5d4e55d4f`), leaving both untouched.

> [!NOTE]
> All cases use synthetic, unencrypted test fixtures under `protection_mode = "unencrypted_test_draft"` and `PublicationRuntimeMode::OfflineSimulator`. No real user books, covers, credentials, personal settings, local filesystem paths, raw SQLite database files, or raw `device.json` UUIDs appear in any portable output artifact.

## Layout

- `.gitattributes`: forces binary / `-text` handling on `.bin`, `.epub`, `.pdf`, `.img`, `.json`, and `.jsonl` files so exact byte lengths and `sha256:` digests remain identical under Windows `core.autocrlf=true`.
- `cases/<case-id>/case.json`: manifest describing input files (with exact byte lengths and `sha256:<64 lowercase hex>` digests), simulated local device rows, pending events, scenario parameters, expected `MigrationBaseline` key/digest/bytes, expected preview counts/conflicts/blockers/unresolved items, and expected converged `ReplicaProjection`.
- `cases/<case-id>/legacy/`: read-only synthetic legacy iCloud layout (`logs/<device>.snapshot.json`, `logs/<device>.jsonl`, `books/`, `covers/`, and optional `.icloud` placeholder files).
- `cases/<case-id>/expected/baseline.json`: exact canonical compact UTF-8 JSON bytes for the shared `ObjectKey::MigrationBaseline` object (`v2/libraries/<library-id>/migrations/sha256-<64-hex>.json`).

## Cases

1. `01_legacy_80_vs_stale_20`: First migrator establishes the deterministic `MigrationBaseline` from legacy 80% progress + deleted book + shared highlight; a separate replica with zero shared local state joins holding stale 20% progress, the deleted book, and one genuinely unpublished offline highlight; expects 80%, zero resurrection, exactly one new highlight, unchanged legacy originals, and zero PUTs on repeat join.
2. `02_remote_only_copy_back_epub_pdf`: Upgraded Mac with missing local EPUB/PDF originals plus a post-M1 title edit and post-M1 highlight executes local-only copy-back (`LegacyLocalCopyBack`); expects readable verified EPUB/PDF/cover bytes, preserved post-M1 edits, inactive capture, zero destination binding or remote writes, and unchanged originals.
3. `03_post_m1_edits_and_subsequent_legacy_write`: Verifies that a cross-device post-M1 row-level `books.updated_at` bump refuses to silently overwrite another device's title or higher reading progress (surfacing explicit decisions for both `reading_state` and `title`), and verifies detection of subsequent writes appended by an un-upgraded legacy client after baseline establishment.
4. `04_unresolved_ambiguous_and_incompatible`: Covers evicted `.icloud` book placeholder (unresolved/blocked until materialized), truncated legacy `.jsonl` log (blocked), and incompatible format (`mobi`) + invalid entity ID (`bad/id`) rejected with recoverable diagnostics.
5. `05_ambiguous_keep_both_conflict`: Uncovered local device holding ambiguous reading progress (65% vs 80%) surfaces `AmbiguousFieldDifference` requiring decision and, when resolved with `keep_both_as_conflict`, converges into a real M2 reading-position conflict (`projected = 80%`, `alternates = [65%]`) with zero PUTs on repeat join.

## Independent verification

Every checked-in file can be verified from the shell with `wc -c` and `shasum -a 256` against the `byte_length` and `digest` fields in each `case.json`, and verified end-to-end by `cargo test -p quill-core --lib sync::recovery::fixtures::`.
