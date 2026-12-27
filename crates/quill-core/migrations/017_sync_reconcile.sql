-- Migration 017 — destination-bound receive receipts, download queue, and
-- reconciliation state (#370 M3c).
--
-- Keeps per-writer verified receive receipts (including incomplete newer
-- generation markers), independent per-book binary download queue with durable
-- retry/cancellation, and reconciliation / `.mcp-notify` recovery watermarks
-- strictly separate from M3a local history (015), M3b publication staging
-- (016), and legacy sync tables.
--
-- Default-inactive on upgrade: all tables start empty and impose zero
-- overhead or traffic while library sync is off. Preserves migrations 001–016
-- and all existing library rows untouched.

CREATE TABLE IF NOT EXISTS sync_writer_receive_state (
  provider                      TEXT NOT NULL,
  account_id                    TEXT NOT NULL,
  library_id                    TEXT NOT NULL,
  writer_id                     TEXT NOT NULL,
  last_applied_generation       INTEGER NOT NULL DEFAULT 0 CHECK (last_applied_generation >= 0),
  last_applied_manifest_key     TEXT,
  last_applied_manifest_digest  TEXT,
  last_applied_manifest_bytes   BLOB,
  precarious_book_ids_json      TEXT NOT NULL DEFAULT '[]',
  highest_seen_generation       INTEGER NOT NULL DEFAULT 0 CHECK (highest_seen_generation >= 0),
  pending_incomplete_generation INTEGER CHECK (pending_incomplete_generation IS NULL OR pending_incomplete_generation >= 1),
  pending_incomplete_reason     TEXT,
  updated_at                    INTEGER NOT NULL,
  PRIMARY KEY (provider, account_id, library_id, writer_id),
  CHECK (highest_seen_generation >= last_applied_generation)
);

CREATE TABLE IF NOT EXISTS sync_download_queue (
  provider        TEXT NOT NULL,
  account_id      TEXT NOT NULL,
  library_id      TEXT NOT NULL,
  book_id         TEXT NOT NULL,
  asset_kind      TEXT NOT NULL CHECK (asset_kind IN ('book_file', 'cover')),
  digest          TEXT NOT NULL,
  byte_length     INTEGER NOT NULL CHECK (byte_length >= 1),
  media_type      TEXT NOT NULL,
  object_key      TEXT NOT NULL,
  status          TEXT NOT NULL DEFAULT 'pending'
                  CHECK (status IN ('pending', 'in_progress', 'failed', 'cancelled')),
  attempt_count   INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
  next_retry_at   INTEGER,
  staged_rel_path TEXT,
  last_error      TEXT,
  created_at      INTEGER NOT NULL,
  updated_at      INTEGER NOT NULL,
  PRIMARY KEY (provider, account_id, library_id, book_id, asset_kind)
);

CREATE INDEX IF NOT EXISTS idx_sync_download_queue_status
  ON sync_download_queue(provider, account_id, library_id, status, next_retry_at, book_id, asset_kind);

CREATE TABLE IF NOT EXISTS sync_reconcile_state (
  provider                 TEXT NOT NULL,
  account_id               TEXT NOT NULL,
  library_id               TEXT NOT NULL,
  last_verified_sync_at    INTEGER,
  last_attempt_at          INTEGER,
  last_trigger             TEXT,
  last_mcp_notify_mtime_ms INTEGER,
  last_mcp_notify_len      INTEGER,
  last_mcp_notify_digest   TEXT,
  last_pruned_writer_id    TEXT,
  last_pruned_generation   INTEGER NOT NULL DEFAULT 0 CHECK (last_pruned_generation >= 0),
  last_error               TEXT,
  updated_at               INTEGER NOT NULL,
  PRIMARY KEY (provider, account_id, library_id)
);
