# 370 M4a — Verify signed iCloud container access

## Starting point

Part of [#370](https://github.com/yicheng47/quill/issues/370). Work on `feat/370-m4a-icloud-signing` in `/Volumes/samsung/repos/yicheng47/quill/.worktrees/feat-370-m4a-icloud-signing`, based on `origin/main` at `31a2c1fcc673bd1be98269675480e2c5a87aaa42`. This task is independent of M2b. Read [AGENTS.md](../../../AGENTS.md), the [M4 constraints](../370-library-sync.md#m4--connect-icloud-on-mac) and the [task split](../370-library-sync/plan.md).

## Goal and limits

Prove the signed Mac app can resolve Quill’s existing iCloud Drive container for a test account while preserving unsigned packaging, helper isolation, offline startup and Windows builds. M1 deliberately removed entitlements and both signed workflows now reject them. Establish access without enabling sync.

- Inspect `build/entitlements.mac*.plist`, `electron-builder.ts`, `electron/packaging/`, the native host and `.github/workflows/{ci.yaml,nightly.yml,release.yml}`. Historical packaging at `7c6a588` is context only. Verify entitlement names and values against the intended distribution profile. Limit privileges to the signed main app and keep the unsigned and developer paths usable without a profile. Preserve checks for helper restrictions, signing and notarization.
- Implement only the minimum isolated opt-in probe needed to establish whether the system ubiquity API resolves `iCloud.com.wycstudios.quill` off the UI thread. Use a test build and return a bounded outcome without account details or paths. Development builds must refuse production container access. Never guess the container path. No startup probe, no library reads or writes, no provider sync engine, settings UI or legacy migration.
- Keep provisioning material out of source control, terminal output and evidence. No credential or CI-secret changes, build publication, release dispatch or use of the installed app. A missing signing or isolated test prerequisite is a specific blocked check. Finish all independent verification and report it accurately.

## Validation and handoff

- The coder tests packaging with and without a profile, exercises the development guard and checks unsigned macOS packaging under the repo workflow. Run typechecks, lint and affected tests for touched TS, relevant Rust checks for native code, and verify Windows CI. Check both signed workflow validations and ensure signing secrets are never needed by pull request CI.
- The reviewer checks isolation, entitlement scope, unsigned fallback and the absence of implicit provider traffic. After clean review, QA verifies the main app and helper signatures, embedded profile and container resolution in a signed test build only in an isolated macOS user or VM with a dedicated test account. Never use Jason’s production account or library. Confirm normal local startup without the probe and no access from dev builds. These are custom M4a checks. Existing SYN-01–04 are retired.
- Record candidate, environment, check results and any missing prerequisite in `docs/tests/runs/370-m4a-icloud-signing-mac.md`. No check can be marked passed from static inspection alone if it requires a signed run. Report any blocked signed checks to the operator with the exact prerequisite and keep the candidate unmerged. Leave #370 open and hand off the tested build facts for M4b.

## Authorization

Under Jason’s delegation for #370 the Neon trio may commit on the named branch, push and open a non-draft PR against `main` after clean review and QA, and drive CI green. Fold the brief into the work. Report the PR, head, review, QA and CI results to the linked operator. The operator handles merge and cleanup. No release or additional missions.

## Scope update (2026-12-27)

Jason decided to complete all feasible local verification in this PR and defer real iCloud container resolution and signed runtime execution to later two-Mac testing on a Mac Studio and MacBook Pro running matching signed nightlies. Real iCloud and signed runtime checks are no longer prerequisites to merging this local-only PR, and must never be marked passed from local or static inspection alone. Keep production transfers disabled, never launch a packaged build in Jason’s macOS account, and keep the deferred two-Mac qualification and release disclosure explicit for M4b and M6. No release is authorized.
