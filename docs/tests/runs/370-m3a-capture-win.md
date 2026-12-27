# 370 M3a Windows validation

## 2026-12-27 · Candidate and scope

[PR #383](https://github.com/yicheng47/quill/pull/383) at `907f404410d8631072caf563af82253bfc8c1db6` changes the SQLite schema and the shared desktop and MCP write paths. Windows remains local-only. Live validation was blocked before launch and moved to the [M6 qualification run](../../impls/370-library-sync/plan.md#m6--qualify-the-icloud-release-icloud-ready) after the implementation is complete.

[Windows CI](https://github.com/yicheng47/quill/actions/runs/52102912546/job/161107822658) passed all 15 capture tests, including populated migration, restart, rollback, concurrent MCP writes and final-page shutdown. The workspace tests, Clippy, native addon smoke test, TypeScript, lint, Vitest and unpacked bundle validation passed.

The remote QA mission verified the Windows 11 x64 development tools and window discovery. The host had no Quill checkout. No application was built or launched there, no settings or data changed, and no live screenshots were taken.

## Checks carried into M6

Run every active Windows smoke case from the [regression suite](../regression/README.md) against the integrated candidate. Include the remaining full-tier checks below. Use isolated signed builds for file associations, updates and measurements. Record the exact commit, evidence and result of each case in the M6 run.

| Cases | M3a result | What to verify on the integrated candidate |
| --- | --- | --- |
| LIB-01, LIB-02, LIB-03 | Blocked | Import EPUB and PDF files through the picker and drag and drop. |
| RDR-01, RDR-04, RDR-06, RDR-08, RDR-09 | Blocked | Reopen at the final location, verify highlights, multiple windows and reader zoom. |
| AI-01, AI-04 | Blocked | Save vocabulary and verify reader chat with an isolated test provider. |
| SET-03, SET-04 | Blocked | Reveal logs, open and save local settings, and verify language and appearance changes. |
| APP-01, APP-02, APP-03, APP-05 | Blocked | Exercise launch, close, menus and second-instance behavior. |
| Populated upgrade and offline use | Blocked | Upgrade a disposable schema-014 library, preserve rows and identity, and verify zero pending uploads on a never-linked library. Reflow a Finished EPUB and PDF, navigate deliberately, then close or quit after rapid page turns and check both final positions after restart. |
| LIB-04, APP-06, MEAS-01–03 | Blocked | Verify signed file association and upgrade, then record size, memory and startup time. |
