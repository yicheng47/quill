# Draft v2 offline format byte fixtures (#370 M3b)

This directory contains checked-in synthetic byte fixtures for the draft `v2/libraries/<library-id>/` wire format (`protection_mode = "unencrypted_test_draft"`). It lives outside `crates/quill-core/src/sync/fixtures/`, whose Git tree (`17ab234b180a4aaf11659f6def6deb8812e9d978`) is pinned by `quill-ios` I1 and must remain untouched.

> [!NOTE]
> These fixtures use synthetic, unencrypted test bytes for offline interoperability testing only. Production encryption and key recovery must be settled before freezing the format or handing a final fixture revision to `quill-ios` I2.

## Layout

- `cases/<case-id>/objects/<short-file>`: exact raw canonical UTF-8 JSON manifests, writer-owned metadata chunks, and synthetic immutable blobs (`.bin`) stored under short Windows-safe local filenames.
- `cases/<case-id>/case.json`: maps each short local `file` to its canonical `v2/libraries/<library-id>/...` `object_key`, exact byte length, exact `sha256:<64 lowercase hex>` digest, expected normalized `ReplicaState`, and expected `ReplicaProjection` per writer generation (plus merged library state for multi-writer cases).
- `negative/files/`: exact malformed, tampered, cross-library, cross-writer, duplicate-key, positional-array, omitted-nullable, out-of-bounds, forbidden-field, SQLite-blob, and unsupported-version raw byte payloads.
- `negative/cases.json`: expected fail-closed error tag and invocation inputs for each negative case.
- `.gitattributes`: marks `.bin` blobs `binary` and raw fixture byte files `-text` so exact byte lengths and SHA-256 digests stay invariant under `core.autocrlf=true` on Windows.

## Independent byte verification

Every checked-in object file under `cases/*/objects/` can be verified independently from the shell with `wc -c` and `shasum -a 256` against the `file`, `byte_length`, and `digest` entries in each `case.json`, and verified end-to-end by `cargo test -p quill-core sync::format`.
