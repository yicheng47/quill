-- Migration 018 — durable library recovery runs and migration baselines (#370 M5a).
--
-- Keeps recovery staging/rollback journal rows and verified shared migration
-- baseline provenance strictly separate from M3a local history (015), M3b
-- publication state (016), M3c reconciliation state (017), and legacy sync
-- tables (010–011).
--
-- Default-inactive on upgrade: both tables start empty and impose zero
-- overhead or provider traffic while recovery and library sync are unused.
-- Preserves migrations 001–017 and all existing library rows untouched.

CREATE TABLE IF NOT EXISTS sync_recovery_runs (
  run_id                TEXT PRIMARY KEY,
  scenario              TEXT NOT NULL
                        CHECK (scenario IN (
                          'empty_destination',
                          'join_existing_v2',
                          'legacy_local_copy_back',
                          'legacy_migrate_to_v2'
                        )),
  phase                 TEXT NOT NULL
                        CHECK (phase IN (
                          'staging',
                          'rollback_verified',
                          'applying_files',
                          'db_committed',
                          'publishing',
                          'completed',
                          'rolling_back',
                          'rolled_back',
                          'cancelled',
                          'failed'
                        )),
  provider              TEXT,
  account_id            TEXT,
  library_id            TEXT,
  baseline_id           TEXT,
  preview_fingerprint   TEXT NOT NULL,
  publish_approved      INTEGER NOT NULL DEFAULT 0 CHECK (publish_approved IN (0, 1)),
  approved_binding_epoch INTEGER,
  post_commit_db_fingerprint TEXT,
  post_commit_files_fingerprint TEXT,
  rollback_rel_dir      TEXT,
  rollback_manifest_sha TEXT,
  last_error            TEXT,
  created_at            INTEGER NOT NULL,
  updated_at            INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sync_recovery_runs_phase
  ON sync_recovery_runs(phase, updated_at);

CREATE TABLE IF NOT EXISTS sync_migration_baselines (
  library_id              TEXT NOT NULL,
  baseline_id             TEXT NOT NULL,
  baseline_object_key     TEXT,
  baseline_writer_id      TEXT NOT NULL,
  baseline_state_digest   TEXT NOT NULL,
  source_coverage_digest  TEXT NOT NULL,
  baseline_json           TEXT NOT NULL,
  origin_kind             TEXT NOT NULL
                          CHECK (origin_kind IN ('established', 'joined', 'local_copy_back')),
  applied_run_id          TEXT NOT NULL,
  created_at              INTEGER NOT NULL,
  updated_at              INTEGER NOT NULL,
  PRIMARY KEY (library_id, baseline_id)
);
