-- Migration 015 — local-first sync history tables (#370 M3a).
--
-- Keeps local replica identity, monotonic counter allocation, incremental
-- per-entity causal registers (reusing `sync::merge` records), deletion
-- coverage, and unpublished dirty revisions in SQLite, strictly separate from
-- future destination-bound transfer tables (M3b+).
--
-- Preserves all existing library rows, shipped migrations 001–014, device.json,
-- and legacy sync tables (_replay_state, _tombstones, _pending_publish).

CREATE TABLE IF NOT EXISTS sync_local_state (
  id                INTEGER PRIMARY KEY CHECK (id = 1),
  writer_id         TEXT NOT NULL,
  counter           INTEGER NOT NULL DEFAULT 0 CHECK (counter >= 0),
  revision_seq      INTEGER NOT NULL DEFAULT 0 CHECK (revision_seq >= 0),
  install_token     TEXT NOT NULL,
  capture_state     TEXT NOT NULL DEFAULT 'inactive'
                    CHECK (capture_state IN ('inactive', 'capturing', 'active', 'disconnected')),
  writer_generation INTEGER NOT NULL DEFAULT 1 CHECK (writer_generation >= 1),
  updated_at        INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_books (
  id          TEXT PRIMARY KEY,
  record_json TEXT NOT NULL,
  is_deleted  INTEGER NOT NULL DEFAULT 0 CHECK (is_deleted IN (0, 1)),
  updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_reading_states (
  book_id     TEXT PRIMARY KEY,
  record_json TEXT NOT NULL,
  updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_highlights (
  id          TEXT PRIMARY KEY,
  book_id     TEXT NOT NULL,
  record_json TEXT NOT NULL,
  updated_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sync_highlights_book_id
  ON sync_highlights(book_id, id);

CREATE TABLE IF NOT EXISTS sync_bookmarks (
  id          TEXT PRIMARY KEY,
  book_id     TEXT NOT NULL,
  record_json TEXT NOT NULL,
  updated_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sync_bookmarks_book_id
  ON sync_bookmarks(book_id, id);

CREATE TABLE IF NOT EXISTS sync_vocab_words (
  id          TEXT PRIMARY KEY,
  book_id     TEXT NOT NULL,
  record_json TEXT NOT NULL,
  updated_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sync_vocab_words_book_id
  ON sync_vocab_words(book_id, id);

CREATE TABLE IF NOT EXISTS sync_collections (
  id          TEXT PRIMARY KEY,
  record_json TEXT NOT NULL,
  updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_collection_memberships (
  collection_id TEXT NOT NULL,
  book_id       TEXT NOT NULL,
  record_json   TEXT NOT NULL,
  updated_at    INTEGER NOT NULL,
  PRIMARY KEY (collection_id, book_id)
);

CREATE INDEX IF NOT EXISTS idx_sync_memberships_book_id
  ON sync_collection_memberships(book_id, collection_id);

CREATE TABLE IF NOT EXISTS sync_chats (
  id          TEXT PRIMARY KEY,
  book_id     TEXT NOT NULL,
  record_json TEXT NOT NULL,
  updated_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sync_chats_book_id
  ON sync_chats(book_id, id);

CREATE TABLE IF NOT EXISTS sync_chat_messages (
  id          TEXT PRIMARY KEY,
  chat_id     TEXT NOT NULL,
  msg_order   INTEGER NOT NULL CHECK (msg_order >= 1),
  record_json TEXT NOT NULL,
  updated_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sync_chat_messages_chat_id
  ON sync_chat_messages(chat_id, msg_order, id);

CREATE TABLE IF NOT EXISTS sync_dirty_revisions (
  domain                   TEXT NOT NULL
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
  entity_id                TEXT NOT NULL,
  secondary_id             TEXT NOT NULL DEFAULT '',
  field                    TEXT NOT NULL,
  writer_id                TEXT NOT NULL,
  counter                  INTEGER NOT NULL CHECK (counter >= 0),
  revision_seq             INTEGER NOT NULL CHECK (revision_seq >= 1),
  base_supersedes_json     TEXT NOT NULL DEFAULT '{}',
  unpublished_review_delta INTEGER NOT NULL DEFAULT 0 CHECK (unpublished_review_delta >= 0),
  updated_at               INTEGER NOT NULL,
  PRIMARY KEY (domain, entity_id, secondary_id, field)
);

CREATE INDEX IF NOT EXISTS idx_sync_dirty_revisions_seq
  ON sync_dirty_revisions(revision_seq);
