# #370 M3b offline publication QA on macOS

## 2026-12-27

**Verdict.** All selected first-handoff checks passed. No required checks remain unresolved. NO REMAINING MUST-FIX QA ISSUES for the offline candidate.

**Candidate.** `78293db0de8fdc035afa109eeed81576784a15c4`, tree `79d552697a0182efaf220b330bab5f3b8060c2e5`, on `feat/370-m3b-publish` in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-370-m3b-publish`. `git status --short --branch` showed a clean worktree before and after the checks. QA used macOS 26.6.2 (25G83) on arm64, Python 3.9.6, and the coder's prebuilt test binary for that commit. The QA record was added after testing.

| Check | Result | Observations and evidence |
| --- | --- | --- |
| Fixture bytes, membership, and portability | Passed | Independently matched the length and SHA-256 of all 32 positive objects to their case indexes. All six manifests resolved their exact member keys and bytes. The Rust harness reconstructed the expected normalized states and projections, and all 28 negative cases produced their expected errors. All 78 raw payloads matched the committed bytes with Git's `core.autocrlf=true` filters applied. The longest fixture path was 138 characters relative to the repository. Case 03 preserved composed and decomposed UTF-8 in annotations and locators and contained both `Int64` limits as exact integers. [Fixture indexes and raw bytes](../../../crates/quill-core/src/sync/format_fixtures/v2_draft/) |
| Page-turn reuse | Passed | Case 01's two manifests refer to the same seven unchanged objects, including both book blobs, the shared cover, catalog, annotations and both chat chunks. The only new objects were `reading_state_0001_02.json` and `manifest_0001_g2.json`. The simulated provider staged exactly the new reading chunk and manifest and reconstructed the new page with the full library. [Provider trace](../../../crates/quill-core/src/sync/publish/tests.rs#L348) |
| Delayed, failed, repeated, and reordered confirmation | Passed | A failed dependency write left the manifest unstaged. Retrying staged the plan with zero remotely confirmed objects. The manifest confirmed first and the generation stayed pending. A failed blob kept the generation at `NeedsRetry` until the blob confirmed. Repeated confirmations were idempotent. A fresh session using the same plan observed confirmation with zero newly staged bytes. A peer confirming identical bytes also cleared a local blob failure consistently across subsequent polls. [Confirmation trace](../../../crates/quill-core/src/sync/publish/tests.rs#L215) · [Peer trace](../../../crates/quill-core/src/sync/publish/tests.rs#L1151) |
| Partial visibility | Passed | Added this check to distinguish an incomplete newer generation from an unsupported one. With generation 2's manifest visible and its reading chunk hidden, reconstruction selected verified generation 1. Revealing the chunk selected generation 2 and recovered the new position. [Visibility trace](../../../crates/quill-core/src/sync/publish/tests.rs#L753) |
| Competing generation | Passed | Both a write to an occupied generation and a remote writer winning the race after local staging caused a generation conflict. The provider kept the already-confirmed manifest bytes in each case. [Competing generation trace](../../../crates/quill-core/src/sync/publish/tests.rs#L842) |
| Unsupported version and protection mode | Passed | A visible newer manifest with version `3`, or with mode `e2ee_v1`, produced the specific compatibility error even with unknown fields and an older valid generation available. Neither case selected the older generation. [Version trace](../../../crates/quill-core/src/sync/publish/tests.rs#L950) |
| Publication while a remote book awaits download | Passed | Included the explicit mission requirement. The second writer published its local page and highlight edit with the remote EPUB and cover absent from its local inputs. The provider staged only the local book blob and the full manifest still referenced all three live blobs. Reconstructing the merged view recovered both books and the edits. [Remote-book trace](../../../crates/quill-core/src/sync/publish/tests.rs#L455) |
| Desktop app, MCP, provider accounts, and Swift runtime | Skipped | The first handoff exercises synthetic bytes and an offline simulator. Runtime and provider qualification are outside this run. |

**Execution evidence.** `git rev-parse` confirmed the candidate and tree, the I1-pinned `sync/fixtures` tree `17ab234b180a4aaf11659f6def6deb8812e9d978`, and the new `format_fixtures/v2_draft` tree `06313e054b4ac69b6f58e03052b56bc5d4e55d4f`. The independent Python check read the raw objects with `git show <candidate>:<path>`, compared `len` and `hashlib.sha256` with the fixture indexes and manifest references, and compared worktree files and `git -c core.autocrlf=true cat-file --filters <candidate>:<path>` against the committed bytes. It also checked exact positive JSON encoding, negative fixture file coverage, and case-insensitive filename uniqueness and reserved Windows names. The following nine tests from the prebuilt binary passed with zero failures or ignores.

```sh
target/debug/deps/quill_core-2d5210af69414d47 --exact \
  sync::format::tests::checked_in_positive_v2_format_byte_fixtures_verify_exact_bytes_and_states \
  sync::format::tests::checked_in_negative_v2_format_byte_fixtures_fail_closed \
  sync::publish::tests::page_turn_reuses_all_unchanged_book_cover_chat_and_catalog_objects \
  sync::publish::tests::delayed_failed_repeated_and_reordered_confirmation_semantics \
  sync::publish::tests::peer_confirming_identical_blob_reconciles_failed_local_stage_stably \
  sync::publish::tests::partial_visibility_keeps_prior_complete_generation_until_newer_chunk_appears \
  sync::publish::tests::competing_generation_at_same_number_fails_closed_immediately_and_on_concurrent_race \
  sync::publish::tests::unsupported_version_or_protection_mode_fails_closed_without_downgrading \
  sync::publish::tests::published_remote_book_awaiting_local_download_does_not_block_unrelated_edit
```

**Coder evidence.** Runner message `01MAVS63G6QBJ7X440BGJM3YAH` records 81 passing sync-focused tests including all 28 M2 cases, 341 passing workspace tests with one existing ignore, a clean workspace Clippy run with warnings denied, and a clean candidate diff check.

**Remaining M3b work.** Production encryption and key recovery remain decisions before format freeze and I2. The draft also records the migration decisions for legacy IDs, noncanonical digests and zero-byte assets, the `Int64` ceiling, and exact control-character encoding across clients. The next authorized handoff integrates M3a with durable per-destination staging, pinned revisions and bytes, restart observation, abandoned imports, and writer-fork handling. [Format decisions](../../impls/370-library-sync/v2-format-draft.md#decisions-required-before-format-freeze-or-migration) · [Second handoff](../../impls/briefs/370-m3b-publish.md#second-handoff--after-m3a-lands)
