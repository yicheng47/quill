-- Migration 016 — destination-bound durable sync publication state (#370 M3b).
--
-- Keeps destination binding, monotonic per-writer generation allocation,
-- confirmed/abandoned manifest receipts, known remote blob inventory, and at
-- most one in-flight pinned staged generation per destination strictly separate
-- from M3a local history tables (015) and legacy sync tables.
--
-- Default-inactive on upgrade: all tables start empty and impose zero
-- overhead or traffic while library sync is off. Preserves migrations 001–015
-- and all existing library rows untouched.

CREATE TABLE IF NOT EXISTS sync_destinations (
  provider                 TEXT NOT NULL,
  account_id               TEXT NOT NULL,
  library_id               TEXT NOT NULL,
  binding_epoch            INTEGER NOT NULL DEFAULT 1 CHECK (binding_epoch >= 1),
  status                   TEXT NOT NULL DEFAULT 'active'
                           CHECK (status IN (
                             'active',
                             'disconnected',
                             'paused_unsupported',
                             'paused_account_mismatch'
                           )),
  is_active                INTEGER NOT NULL DEFAULT 0 CHECK (is_active IN (0, 1)),
  protection_mode          TEXT NOT NULL,
  pause_reason             TEXT,
  last_synced_state_digest TEXT,
  updated_at               INTEGER NOT NULL,
  PRIMARY KEY (provider, account_id, library_id),
  CHECK (is_active = 0 OR status = 'active')
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_sync_destinations_single_active
  ON sync_destinations(is_active)
  WHERE is_active = 1;

CREATE TABLE IF NOT EXISTS sync_destination_writers (
  provider                       TEXT NOT NULL,
  account_id                     TEXT NOT NULL,
  library_id                     TEXT NOT NULL,
  writer_id                      TEXT NOT NULL,
  last_allocated_generation      INTEGER NOT NULL DEFAULT 0 CHECK (last_allocated_generation >= 0),
  last_confirmed_generation      INTEGER NOT NULL DEFAULT 0 CHECK (last_confirmed_generation >= 0),
  last_confirmed_manifest_key    TEXT,
  last_confirmed_manifest_digest TEXT,
  last_confirmed_manifest_bytes  BLOB,
  updated_at                     INTEGER NOT NULL,
  PRIMARY KEY (provider, account_id, library_id, writer_id),
  CHECK (last_allocated_generation >= last_confirmed_generation)
);

CREATE TABLE IF NOT EXISTS sync_writer_manifest_receipts (
  provider        TEXT NOT NULL,
  account_id      TEXT NOT NULL,
  library_id      TEXT NOT NULL,
  writer_id       TEXT NOT NULL,
  generation      INTEGER NOT NULL CHECK (generation >= 1),
  manifest_key    TEXT NOT NULL,
  manifest_digest TEXT NOT NULL,
  receipt_kind    TEXT NOT NULL CHECK (receipt_kind IN ('self_confirmed', 'remote_merged', 'abandoned')),
  recorded_at     INTEGER NOT NULL,
  PRIMARY KEY (provider, account_id, library_id, writer_id, generation)
);

CREATE TABLE IF NOT EXISTS sync_known_remote_blobs (
  provider     TEXT NOT NULL,
  account_id   TEXT NOT NULL,
  library_id   TEXT NOT NULL,
  digest       TEXT NOT NULL,
  byte_length  INTEGER NOT NULL CHECK (byte_length >= 1),
  object_key   TEXT NOT NULL,
  confirmed_at INTEGER NOT NULL,
  PRIMARY KEY (provider, account_id, library_id, digest)
);

CREATE TABLE IF NOT EXISTS sync_staged_generations (
  provider          TEXT NOT NULL,
  account_id        TEXT NOT NULL,
  library_id        TEXT NOT NULL,
  binding_epoch     INTEGER NOT NULL CHECK (binding_epoch >= 1),
  writer_id         TEXT NOT NULL,
  generation        INTEGER NOT NULL CHECK (generation >= 1),
  manifest_key      TEXT NOT NULL,
  manifest_digest   TEXT NOT NULL,
  manifest_length   INTEGER NOT NULL CHECK (manifest_length >= 1),
  manifest_bytes    BLOB NOT NULL,
  state_fingerprint TEXT NOT NULL,
  status            TEXT NOT NULL DEFAULT 'staged'
                    CHECK (status IN ('staged', 'needs_retry', 'conflicted')),
  created_at        INTEGER NOT NULL,
  updated_at        INTEGER NOT NULL,
  PRIMARY KEY (provider, account_id, library_id)
);

CREATE TABLE IF NOT EXISTS sync_staged_objects (
  provider        TEXT NOT NULL,
  account_id      TEXT NOT NULL,
  library_id      TEXT NOT NULL,
  object_key      TEXT NOT NULL,
  object_kind     TEXT NOT NULL CHECK (object_kind IN ('blob', 'chunk', 'manifest')),
  digest          TEXT NOT NULL,
  byte_length     INTEGER NOT NULL CHECK (byte_length >= 1),
  payload_bytes   BLOB,
  pinned_rel_path TEXT,
  upload_state    TEXT NOT NULL DEFAULT 'not_started'
                  CHECK (upload_state IN ('not_started', 'staged', 'confirmed', 'failed')),
  transfer_id     INTEGER,
  last_error      TEXT,
  updated_at      INTEGER NOT NULL,
  PRIMARY KEY (provider, account_id, library_id, object_key),
  CHECK (
    (object_kind = 'blob'     AND payload_bytes IS NULL     AND pinned_rel_path IS NOT NULL) OR
    (object_kind = 'chunk'    AND payload_bytes IS NOT NULL AND pinned_rel_path IS NULL) OR
    (object_kind = 'manifest' AND payload_bytes IS NULL     AND pinned_rel_path IS NULL)
  )
);

CREATE INDEX IF NOT EXISTS idx_sync_staged_objects_kind
  ON sync_staged_objects(provider, account_id, library_id, object_kind, object_key);

CREATE TABLE IF NOT EXISTS sync_staged_revisions (
  provider                   TEXT NOT NULL,
  account_id                 TEXT NOT NULL,
  library_id                 TEXT NOT NULL,
  domain                     TEXT NOT NULL
                             CHECK (domain IN (
                               'books',
                               'reading_states',
                               'highlights',
                               'bookmarks',
                               'vocab_words',
                               'collections',
                               'collection_memberships',
                               'chats',
                               'chat_messages'
                             )),
  entity_id                  TEXT NOT NULL,
  secondary_id               TEXT NOT NULL DEFAULT '',
  field                      TEXT NOT NULL,
  writer_id                  TEXT NOT NULL,
  counter                    INTEGER NOT NULL CHECK (counter >= 0),
  revision_seq               INTEGER NOT NULL CHECK (revision_seq >= 1),
  included_review_delta      INTEGER NOT NULL DEFAULT 0 CHECK (included_review_delta >= 0),
  reissued_writer_id         TEXT,
  reissued_counter           INTEGER CHECK (reissued_counter IS NULL OR reissued_counter >= 0),
  reissued_revision_seq      INTEGER CHECK (reissued_revision_seq IS NULL OR reissued_revision_seq >= 1),
  had_newer_edit_at_rotation INTEGER NOT NULL DEFAULT 0 CHECK (had_newer_edit_at_rotation IN (0, 1)),
  PRIMARY KEY (provider, account_id, library_id, domain, entity_id, secondary_id, field)
);
