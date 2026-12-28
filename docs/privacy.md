# Privacy Policy

*Last updated: December 28, 2026*

## Overview

Quill is a local-first ebook reader with AI features. Your privacy is simple: your data stays on your device unless you explicitly choose to send it to an AI provider or enable optional cloud storage sync. No Quill account, subscription, or hosted Quill sync server is required.

## Local Data Storage

By default, Quill stores your library, books, covers, highlights, bookmarks, annotations, vocabulary, chat history, settings, and offline dictionaries locally on your device. No personal data is sent to Quill's servers.

## Optional Library Sync (`#370`)

### Current availability and unverified pairings

In current desktop builds on `main` — including ordinary builds, public `nightly` builds, development builds, and all Windows builds — optional cloud sync is **locked off** (`MAC_REAL_ICLOUD_QUALIFIED = false`) and makes zero cloud network or container calls. Live signed Mac ↔ Mac iCloud sync remains **unverified** pending isolated two-Mac signed qualification, and live Mac ↔ iPhone v2 sync is qualified separately and also remains **unverified**. Windows stays local-only until Google Drive sync follows in a later release after iCloud ships.

### Provider-managed storage (no Quill end-to-end encryption)

When optional v2 Library Sync is enabled on a future qualified Mac build (and later Google Drive), Quill stores library objects directly in your own cloud storage provider (your Apple iCloud Drive ubiquity container `iCloud.com.wycstudios.quill` under `Documents/v2/libraries/<library-id>/`, and later your Google Drive) under `protection_mode = "provider_managed"`.

**Quill does not encrypt your books, covers, notes, highlights, bookmarks, vocabulary, collections, or chats before uploading them.** There is no Quill-managed encryption key, no Quill key recovery, and no Quill end-to-end encryption claim. Synced library objects rely solely on your chosen cloud storage provider's transport and storage protections.

### Explicit consent, unlinked startup, and background sync after linking

Library Sync is always off by default. While a library is **unlinked** (before you enable sync, or after you disconnect), launching Quill, opening Settings, or choosing **Later** on a legacy recovery notice performs zero cloud sync inspection and zero cloud sync writes. Inspecting your iCloud account happens only after you explicitly select **Check iCloud** (or choose to inspect legacy recovery), and that inspection is strictly read-only.

Before Quill binds a destination or uploads any data, you must review a preview of additions, overlaps, missing files, and decisions, and explicitly check the unchecked storage disclosure (`quill.sync.provider_managed.no_quill_e2ee.v1`). Your consent record is stored locally in `secrets.db`, bound strictly to your current device identity, provider, account, and library ID. Consent never transfers across devices and is cleared automatically on disconnect, rollback, or local reset. One-time local copy-back of legacy iCloud files requires no upload consent and writes nothing to iCloud.

Once you explicitly link a destination, launching Quill **automatically resumes background sync** for that confirmed destination (and wakes on local edits, remote cloud changes, or standalone MCP writes) until you explicitly disconnect or background passes pause (for example on sign-out, account change, offline state, low disk space, quota exhaustion, or an unsupported remote format). If another sibling library folder appears alongside your bound library under `v2/libraries/`, Quill flags sibling ambiguity, refuses to auto-join or merge the sibling, stops outbound writes and history pruning while keeping pending local edits intact on this Mac, and blocks verified sync completion until the ambiguity is resolved for your connected library or you disconnect.

### What data leaves the device when sync is enabled

If you explicitly opt in and confirm upload consent, Library Sync uploads:

- Imported book binaries (EPUB and PDF files) and extracted cover images as content-addressed shared blobs.
- Book metadata (title, author, description, genre, format, creation timestamp) and reading state (status, progress percentage, EPUB/PDF locators).
- Highlights (ranges, colors, notes, selected text), bookmarks, vocabulary words and spaced-repetition review state, collections and memberships, and per-book AI chat threads and messages.
- Versioned causal sync history, unresolved conflict variants, deletion markers, and (when migrating from legacy iCloud sync) a migration baseline under `migrations/`.

### What Library Sync never uploads

Even when optional Library Sync is enabled, Library Sync never uploads or syncs:

- Raw SQLite databases (`quill.db`), WAL journals (`quill.db-wal`), rollback journals, or `secrets.db`.
- API keys, OAuth tokens, archived Apple ubiquity account tokens, or local consent records (AI API keys and OAuth tokens are used only when you explicitly call your chosen AI provider, never uploaded to cloud sync).
- App settings, per-book reader typography/zoom preferences in `localStorage`, and device-derived page counts (`pages`).
- Machine-specific filesystem paths, `device.json`, the backup-excluded `.sync-install-token`, offline dictionaries, Codex workspace files, or ephemeral inline translations.

### Storage retention, deleted items, and Keep/Delete survival

To prevent stale devices from resurrecting deleted books or notes, Quill retains causal deletion markers inside writer metadata chunks. When one device deletes a book, highlight, or chat while another device makes an unseen concurrent edit to that item or one of its children (such as a highlight, note, bookmark, or chat message), Quill preserves the surviving item and its parent book or ancestor visible until you explicitly resolve the Keep/Delete conflict rather than silently discarding unseen edits. In addition, immutable book and cover blobs under `blobs/` are **not** automatically deleted when you remove a book in the first release, so deleted books and covers can continue to consume cloud storage in your iCloud account.

Each writer publishes numbered immutable manifests referencing reusable domain chunks. Safe pruning of older writer manifests and unreachable superseded chunks runs only when the provider guarantees complete authoritative listings (retaining the latest three confirmed generations plus staged work). Because macOS iCloud Drive listings cannot prove no hidden peer or clone manifest exists (`authoritative_for_pruning = false`), macOS iCloud currently retains superseded writer manifests and metadata chunks rather than risking unsafe deletion.

### Legacy upgrade warning, recovery, and destination isolation

Before replacing an older Mac build that has legacy iCloud Sync enabled in Settings (such as `v1.3.4` or an earlier pre-`#370` M1 nightly) with a current local-only desktop build, open that older build, turn off iCloud Sync, wait for the local copy-back to finish, and verify a book opens before replacing the app. Until signed legacy recovery passes qualification, current local-only builds open only local app data and do not automatically copy legacy files back from iCloud Drive.

On future qualified builds, legacy iCloud recovery inspects older iCloud data read-only, leaves legacy originals untouched, and offers either a one-time **local-only copy-back** (sync off, zero cloud writes) or an opt-in upgrade into a new `v2` library with a verified local rollback backup. Rollback refuses to run if newer local edits have occurred since recovery so recent work is not overwritten.

Each Quill library binds to at most one active cloud destination `(provider, account_id, library_id)`. Local sync history, tombstones, pending revisions, and migration baselines stay bound to that destination. If you disconnect and point Quill at a different Apple Account or a different library while non-local sync history is retained (even with zero pending edits or a matching `library_id`), Quill blocks the switch before writing anything so foreign accounts never receive or mix another library's history. You can reconnect your original account and library with fresh unchecked consent or remain local-only. Disconnecting stops background sync, keeps all local books, edits, and history intact, and leaves cloud files untouched.

## AI Features

AI features (word lookup, translation, passage explanation, chat) use the provider you configure — Codex, OpenAI, Anthropic, Ollama, or another compatible service. When you use these features, the selected text or message is sent directly to that provider's API under their terms of service.

Quill does not relay, store, or analyze that traffic on any intermediary server. The connection is between your device and your chosen AI provider.

## Analytics & Tracking

Quill does not collect analytics, usage data, or telemetry. There are no third-party tracking SDKs.

## Data Deletion

You can delete any of your local data at any time from within the app — highlights, bookmarks, vocabulary, chat history, and imported books can all be removed from their respective screens. If optional Library Sync is enabled in a future qualified build, deleting an item removes it from active views across connected devices unless an unseen concurrent edit on another device triggers Keep/Delete survival (keeping the edited item and its parent visible until you explicitly resolve the conflict), while retaining causal deletion markers and (in the first release) shared cloud blobs as described under Storage retention above; disconnecting leaves existing remote iCloud files untouched so you can manage or delete them directly in iCloud Drive.

## Contact

If you have questions about this privacy policy, open an issue at [github.com/yicheng47/quill](https://github.com/yicheng47/quill/issues) or email [jason3gb@gmail.com](mailto:jason3gb@gmail.com).
