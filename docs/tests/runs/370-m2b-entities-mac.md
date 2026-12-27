# #370 M2b offline merge QA on macOS

## 2026-12-27

**Verdict.** All five selected fixture tests passed. No required checks remain unresolved. No remaining must-fix QA issues.

**Candidate.** `d594bb6ec306fba930709aac092a54e852a42acb`, tree `cdc583910e9b115925ffa6553254e4662a0fbfad`, on `feat/370-m2b-entities` in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-370-m2b-entities`. The worktree was clean when tested. macOS 26.6.2 (25G83), arm64, with the coder's prebuilt Rust test binary and `rustc 1.97.1` installed.

| Check | Result | Observations and evidence |
| --- | --- | --- |
| Delete versus new annotation | Passed | The book deletion at Mac A counter 17 covers the observed book version. Its companion markers suppress `hl-old` and `bm-old`, including when the iPhone delivers its stale copies. Mac B's unseen `hl-new` keeps `book-dune` and its EPUB and cover references visible, with the surviving highlight identified as the cause. In the separate PDF case, Mac B's concurrent note survives the highlight deletion and the projection attributes survival to that note. [Fixture 07](../../../crates/quill-core/src/sync/fixtures/m2b/07_delete_book_vs_new_annotation_survives.json) |
| Keep, child deletion, and informed delete | Passed | Both books survive the offline highlights long enough for Mac A to issue Keep after receiving Mac B's changes. Mac B then observes Keep and deletes the new highlights. `book-kept` stays visible with both content references and all highlights suppressed. A later delete on Mac A covers the Keep version of `book-kept-then-deleted`. That book and its references disappear from the projection, and the normalized state retains the deletion coverage. [Fixture 08](../../../crates/quill-core/src/sync/fixtures/m2b/08_keep_outlives_child_deletion_then_informed_delete.json) |
| Collection removal and observed re-add | Passed | For `col-concurrent`, Mac B re-adds after seeing its own removal but before observing Mac A's. Both concurrent candidates remain in history and the book stays out of the collection. For `col-readd`, Mac B receives Mac A's removal before re-adding and supersedes it. The book appears once. The independent rename and order updates both survive. Collections tied on order and creation time sort by ID. [Fixture 04](../../../crates/quill-core/src/sync/fixtures/m2b/04_collections_metadata_order_and_membership_remove_readd.json) |
| Offline vocabulary reviews | Passed | The EPUB term starts with one review. Both offline increments survive, yielding three reviews, and Mac B's greater writer UUID selects the complete `mastered` schedule at `1700900000000`. For the PDF term, Mac B's two increments and the iPhone's one yield three, with the iPhone's complete `learning` schedule at `1700250000000`. Duplicate and repeat deliveries leave the counts and schedule histories unchanged. The EPUB and PDF locators are preserved. [Fixture 03](../../../crates/quill-core/src/sync/fixtures/m2b/03_vocab_two_offline_reviews_and_locators.json) |
| Delayed chat reply and tied messages | Passed | The iPhone receives the prompt before replying. Its reply has an earlier wall-clock timestamp but logical order 2, so it follows the order-1 prompt and supplies the preview. In the tied thread, `msg-t2-alpha` and `msg-t2-zeta` both have order 2. ID order puts `msg-t2-zeta` last and its text supplies the preview. The independent title and pinned edits both survive. [Fixture 05](../../../crates/quill-core/src/sync/fixtures/m2b/05_chat_metadata_delayed_reply_and_tied_messages.json) |
| Desktop app and cloud | Skipped | This slice runs offline inside the merge harness. Desktop, cloud and Swift runtime qualification are outside this run. |

**Execution evidence.** QA checked the SHA and tree with `git rev-parse` and the worktree with `git status`. QA independently read the JSON inputs, histories, and projections for fixtures 03, 04, 05, 07, and 08, then ran the five matching tests from the prebuilt binary. Exit 0, five passed, zero failed and zero ignored. For each case the harness compares normalized state and projections across forward and reverse delivery, duplicates, peer convergence, no-op reconciliation, late joins, and temporary SQLite readback. [Named tests](../../../crates/quill-core/src/sync/merge/tests.rs#L947) · [Fixture harness](../../../crates/quill-core/src/sync/merge/fixture.rs#L1646)

```sh
target/debug/deps/quill_core-725c4404cf5c97d6 --exact \
  sync::merge::tests::m2b_fixture_03_vocab_two_offline_reviews_and_locators \
  sync::merge::tests::m2b_fixture_04_collections_metadata_order_and_membership_remove_readd \
  sync::merge::tests::m2b_fixture_05_chat_metadata_delayed_reply_and_tied_messages \
  sync::merge::tests::m2b_fixture_07_delete_book_vs_new_annotation_survives \
  sync::merge::tests::m2b_fixture_08_keep_outlives_child_deletion_then_informed_delete
```

**Coder evidence.** Runner message `01MAVCHWMNW2ZZBYB5Y54EZE87` in mission `01MAVA1VJXKQ912S2NP3BAP3EW` records `cargo test -p quill-core sync::merge` (47 passed), `cargo test --workspace` (311 passed, one ignored), and `cargo clippy --workspace -- -D warnings` (passed).

**I1 fixture revision.** The M2b schema-v2 JSON set has tree `0231e0ca0e02179b62a6ac3248ea688eb67db4d3` at the verified candidate. The complete M2a and M2b fixture tree is `17ab234b180a4aaf11659f6def6deb8812e9d978`. Pin I1 to the published desktop commit carrying those trees. [M2b fixtures](../../../crates/quill-core/src/sync/fixtures/m2b/)
