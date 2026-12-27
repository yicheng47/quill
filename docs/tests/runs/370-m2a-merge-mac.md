# #370 M2a offline merge QA on macOS

## 2026-12-27

**Verdict.** Passed all selected offline checks. No remaining must-fix QA issues.

**Candidate.** `24950dc4aa5defe7303882e6329513791b46aa22`, tree `d358f029cc3502b20f6c52f6d5c44b51615a25e7`, on `feat/370-library-sync` in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-370-library-sync`. The worktree was clean at verification. macOS 26.6.2 (25G83), arm64.

| Check | Result | Observation |
| --- | --- | --- |
| Finished versus offline page turn | Passed | Both writers start from A:1 at 42%. A:2 finishes at 100% with the original `/6/14` locator. B:1 advances to Reading at 55% with the `/6/18` locator. Both edits supersede A:1. Both complete positions survive, with Finished projected and Reading retained as an alternate. Either delivery order and duplicate deliveries yield the same histories and projection. [Fixture 02](../../../crates/quill-core/src/sync/fixtures/m2a/02_finished_vs_offline_page_turn.json) |
| Finished arriving during an open session | Passed | In both timings, the open session keeps its initial 42% position as the basis for the first turn. For the book that receives Finished before the turn, B:2 and A:3 both supersede A:1. For the book turned before sync, B:1 and A:4 both supersede A:2. Both timings project Finished at 100% and retain Reading at 55%. [Fixture 13](../../../crates/quill-core/src/sync/fixtures/m2a/13_open_session_turn_after_remote_finished.json) |
| Highlight note versus color | Passed | A:3 sets “Litany against fear” and supersedes the prior note A:2. B:1 sets blue and supersedes the prior color A:1. Merging in either order and replaying duplicate deliveries yields the blue highlight with the new note, with one history for each field and no note conflict. [Fixture 07](../../../crates/quill-core/src/sync/fixtures/m2a/07_highlight_note_vs_color.json) |
| Matching Rust test evidence | Passed | The existing test binary listed 24 merge tests, including all three traced fixtures. Each named test executes its fixture, and the harness compares normalized candidates and projections for each order, checks duplicates and repeat merges, and reads back the projection from temporary SQLite. [Named tests](../../../crates/quill-core/src/sync/merge/tests.rs) · [Fixture harness](../../../crates/quill-core/src/sync/merge/fixture.rs) |
| Desktop app and cloud | Skipped | This candidate adds isolated merge logic with no production runtime integration. |

**Evidence.** QA read the named fixtures from the candidate with `git show`, verified the candidate and clean worktree with `git rev-parse HEAD HEAD^{tree}` and `git status --porcelain`, and listed tests with `target/debug/deps/quill_core-725c4404cf5c97d6 sync::merge --list` (exit 0). Runner evidence `01MAV6S76F6T73SJXR9ZJD2NQE` in mission `01MAV5ATPWE0NWMADA87Q6Q8NS` records the coder’s candidate results for `cargo test -p quill-core sync::merge` (24 passed), `cargo test --workspace` (288 passed, one ignored), and `cargo clippy --workspace -- -D warnings` (passed). QA independently traced the fixtures and checked the test registration and assertions using that execution evidence.
