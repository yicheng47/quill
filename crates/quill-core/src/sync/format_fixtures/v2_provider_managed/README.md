# Production `provider_managed` v2 format byte fixtures (#370 M4b)

This directory contains checked-in synthetic byte fixtures for the interoperable `provider_managed` protection mode under the `v2/libraries/<library-id>/` wire format (`format_version = 2`, `protection_mode = "provider_managed"`). Inside the system-resolved `iCloud.com.wycstudios.quill` ubiquity container, these portable `v2/libraries/<library-id>/...` object keys are stored relative to `Documents/` at `Documents/v2/libraries/<library-id>/...`. This directory is a sibling of `v2_draft/` (which remains byte-identical for offline simulator tests) and lives outside `crates/quill-core/src/sync/fixtures/`, whose Git tree (`17ab234b180a4aaf11659f6def6deb8812e9d978`) is pinned by `quill-ios` I1 and remains untouched.

## Mode contract and pre-upload disclosure

`provider_managed` uses the cloud provider's native transport and storage security (such as iCloud Drive under `iCloud.com.wycstudios.quill/Documents/v2/libraries/<library-id>/...`) with no Quill-managed encryption key, no Quill client-side ciphertext wrapper, and no end-to-end encryption claim. Implementations must never claim end-to-end encryption for `provider_managed`, never fall back between protection modes, and never mix `provider_managed` and `unencrypted_test_draft` manifests or chunks in the same writer generation or destination.

Before enabling `provider_managed` sync or uploading any user data, clients on both macOS and iOS must obtain explicit user acknowledgement of disclosure ID `quill.sync.provider_managed.no_quill_e2ee.v1`: "Quill does not encrypt your books, covers, highlights, notes, or chats before uploading them to your chosen cloud provider. Your library relies on your cloud provider's storage security rather than Quill end-to-end encryption."

## Layout

- `cases/<case-id>/objects/<short-file>`: exact raw canonical UTF-8 JSON manifests, writer-owned metadata chunks, and synthetic immutable blobs (`.bin`) stored under short Windows-safe local filenames.
- `cases/<case-id>/case.json`: maps each short local `file` to its canonical `v2/libraries/<library-id>/...` `object_key` (relative to `Documents/` in iCloud Drive), exact byte length, exact `sha256:<64 lowercase hex>` digest, expected normalized `ReplicaState`, and expected `ReplicaProjection` per writer generation (plus merged library state for multi-writer cases).
- `negative/files/`: exact cross-mode (`provider_managed` manifest + `unencrypted_test_draft` chunk and vice versa), unsupported future mode (`e2ee_v1` with no fallback), and missing `protection_mode` raw byte payloads.
- `negative/cases.json`: expected fail-closed error tag and invocation inputs for each negative case.
- `.gitattributes`: marks `.bin` blobs `binary` and raw fixture byte files `-text` so exact byte lengths and SHA-256 digests stay invariant under `core.autocrlf=true` on Windows.

## Independent byte verification and Swift ↔ Rust compatibility check

Every checked-in object file under `cases/*/objects/` can be verified independently from the shell with `wc -c` and `shasum -a 256` against the `file`, `byte_length`, and `digest` entries in each `case.json`, and verified in Rust by `cargo test -p quill-core sync::format`.

For Swift (`quill-ios` I2b) ↔ Rust compatibility checks once M4b lands:

1. Pin the fixture directory `crates/quill-core/src/sync/format_fixtures/v2_provider_managed/` from the landed M4b commit into `quill-ios`.
2. For each positive case (`01_provider_managed_round_trip`, `02_two_writer_provider_managed_merge`), place every object file at `<temp-container>/Documents/<object_key>`, verify `Data.count == byte_length` and `CryptoKit.SHA256.hash(data:)` matches `digest` verbatim before decoding, decode each generation's manifest and chunks, confirm `format_version == 2` and `protection_mode == "provider_managed"` on every envelope, reconstruct each writer's normalized `ReplicaState` and `ReplicaProjection` (plus merged state for case `02`), and assert exact semantic equality against `case.json`.
3. Re-encode each writer generation from `expected_state` in Swift with `JSONEncoder` (`[.sortedKeys, .withoutEscapingSlashes]`) using `protection_mode = "provider_managed"`, verify the re-encoded bytes decode identically back into `expected_state` and `expected_projection` in both Swift and Rust, and confirm generation 2 reuses the exact catalog, annotations, chat, and blob keys from generation 1.
4. Run every entry in `negative/cases.json` through the Swift decoder and assert each fails closed with the exact expected error class (`protection_mode_mismatch`, `unsupported_protection_mode`, or `malformed_json`) with zero fallback or mode mixing.
