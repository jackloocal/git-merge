-- ============================================================================
-- GitFlow Manager - authoritative SQLite schema v1 (normative, executable)
-- Minimum engine: SQLite 3.45 (STRICT tables, json_valid, unixepoch()).
-- Connection PRAGMAs applied by the application before any statement here:
--   journal_mode=WAL; synchronous=FULL; foreign_keys=ON; busy_timeout=5000;
--   trusted_schema=OFF; wal_autocheckpoint=1000;
-- This block is the executable schema for docs/04.
-- ============================================================================

BEGIN;

-- ---------------------------------------------------------------------------
-- 0. Meta, app state, settings, applied migrations
-- ---------------------------------------------------------------------------
CREATE TABLE meta (
  key         TEXT PRIMARY KEY NOT NULL,
  value       TEXT NOT NULL,
  updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE TABLE app_state (
  key         TEXT PRIMARY KEY NOT NULL,
  value       TEXT NOT NULL,
  updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE TABLE settings (
  key         TEXT PRIMARY KEY NOT NULL,
  value_json  TEXT NOT NULL CHECK (json_valid(value_json)),
  updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE TABLE schema_migrations (
  version      INTEGER PRIMARY KEY NOT NULL CHECK (version >= 1),
  applied_at   INTEGER NOT NULL DEFAULT (unixepoch()),
  app_version  TEXT NOT NULL,
  duration_ms  INTEGER NOT NULL CHECK (duration_ms >= 0)
) STRICT;

-- ---------------------------------------------------------------------------
-- 1. Git environment snapshots (capability evidence; one row per probe result)
-- ---------------------------------------------------------------------------
CREATE TABLE git_environments (
  id                    INTEGER PRIMARY KEY,
  git_path              TEXT NOT NULL,
  git_executable_sha256 TEXT CHECK (git_executable_sha256 IS NULL OR length(git_executable_sha256) = 64),
  version_major         INTEGER NOT NULL CHECK (version_major >= 0),
  version_minor         INTEGER NOT NULL CHECK (version_minor >= 0),
  version_patch         INTEGER NOT NULL CHECK (version_patch >= 0),
  caps_json             TEXT NOT NULL CHECK (json_valid(caps_json)),
  probed_at             INTEGER NOT NULL,
  UNIQUE (git_path, version_major, version_minor, version_patch)
) STRICT;

-- ---------------------------------------------------------------------------
-- 2. Scan roots
-- ---------------------------------------------------------------------------
CREATE TABLE roots (
  id                    INTEGER PRIMARY KEY,
  path_display          TEXT NOT NULL CHECK (length(path_display) > 0),
  path_key              TEXT NOT NULL CHECK (
                          length(path_key) > 0
                          AND instr(path_key, '/') = 0
                          AND (substr(path_key, -1) <> '\' OR path_key GLOB '[A-Za-z]:\')
                          AND substr(path_key, 1, 4) <> '\\?\'
                        ),
  name                  TEXT NOT NULL CHECK (length(name) > 0),
  scan_depth            INTEGER NOT NULL DEFAULT 4 CHECK (scan_depth BETWEEN 1 AND 16),
  excludes_json         TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(excludes_json)),
  auto_refresh          INTEGER NOT NULL DEFAULT 1 CHECK (auto_refresh IN (0, 1)),
  status                INTEGER NOT NULL DEFAULT 1 CHECK (status IN (1, 2, 3)),
  last_scan_generation  INTEGER NOT NULL DEFAULT 0 CHECK (last_scan_generation >= 0),
  last_complete_generation INTEGER NOT NULL DEFAULT 0 CHECK (last_complete_generation BETWEEN 0 AND last_scan_generation),
  created_at            INTEGER NOT NULL DEFAULT (unixepoch()),
  updated_at            INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE UNIQUE INDEX ux_roots_path_key ON roots(path_key);

-- ---------------------------------------------------------------------------
-- 3. Repo identity anchored to the physical git common directory
-- ---------------------------------------------------------------------------
CREATE TABLE repo_identities (
  repo_key             TEXT PRIMARY KEY NOT NULL,
  volume_serial        TEXT,
  file_id_hex          TEXT,
  common_dir_display   TEXT NOT NULL CHECK (length(common_dir_display) > 0),
  common_dir_key       TEXT NOT NULL CHECK (length(common_dir_key) > 0),
  identity_strength    INTEGER NOT NULL CHECK (identity_strength IN (0, 1)),
  first_seen_at        INTEGER NOT NULL,
  last_verified_at     INTEGER NOT NULL,
  verification_count   INTEGER NOT NULL DEFAULT 1 CHECK (verification_count >= 1),
  CHECK (identity_strength = 0 OR (length(coalesce(volume_serial, '')) > 0
         AND length(coalesce(file_id_hex, '')) = 32 AND file_id_hex NOT GLOB '*[^0-9a-f]*'))
) STRICT;

CREATE INDEX ix_repo_identities_common_dir ON repo_identities(common_dir_key);
CREATE UNIQUE INDEX ux_repo_identities_strong ON repo_identities(volume_serial, file_id_hex, common_dir_key)
WHERE identity_strength = 1;

CREATE TABLE repo_reconciliation (
  repo_key    TEXT NOT NULL REFERENCES repo_identities(repo_key) ON DELETE RESTRICT,
  boot_id     TEXT NOT NULL CHECK (boot_id <> '' AND boot_id <> 'unborn'),
  state       TEXT NOT NULL CHECK (state IN ('complete', 'blocked')),
  checked_at  INTEGER NOT NULL,
  detail_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(detail_json)),
  PRIMARY KEY (repo_key, boot_id)
) STRICT;

-- ---------------------------------------------------------------------------
-- 4. Projects
--    Repo identity deduplicates across archive and aliases. Only active rows
--    occupy the current project path slot; archived paths may overlap.
-- ---------------------------------------------------------------------------
CREATE TABLE projects (
  id                   INTEGER PRIMARY KEY,
  name                 TEXT NOT NULL CHECK (length(name) > 0),
  path_display         TEXT NOT NULL CHECK (length(path_display) > 0),
  path_key             TEXT NOT NULL CHECK (
                         length(path_key) > 0
                         AND instr(path_key, '/') = 0
                         AND (substr(path_key, -1) <> '\' OR path_key GLOB '[A-Za-z]:\')
                         AND substr(path_key, 1, 4) <> '\\?\'
                       ),
  repo_key             TEXT REFERENCES repo_identities(repo_key) ON DELETE RESTRICT,
  identity_strength    INTEGER NOT NULL DEFAULT 0 CHECK (identity_strength IN (0, 1)),
  identity_generation  INTEGER NOT NULL DEFAULT 1 CHECK (identity_generation >= 1),
  repo_kind            INTEGER NOT NULL DEFAULT 1 CHECK (repo_kind IN (1, 2, 3, 4)),
  add_mode             INTEGER NOT NULL CHECK (add_mode IN (1, 2)),
  valid_status         INTEGER NOT NULL DEFAULT 0 CHECK (valid_status IN (0, 1, 2, 3, 4)),
  last_branch          TEXT,
  last_remote          TEXT,
  favorite             INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
  sort_order           INTEGER NOT NULL DEFAULT 0,
  last_opened_at       INTEGER,
  last_seen_at         INTEGER,
  archived_at          INTEGER,
  primary_root_id      INTEGER,
  created_at           INTEGER NOT NULL DEFAULT (unixepoch()),
  updated_at           INTEGER NOT NULL DEFAULT (unixepoch()),
  CHECK ((identity_strength = 1) = (repo_key IS NOT NULL)),
  FOREIGN KEY (primary_root_id, id) REFERENCES root_projects(root_id, project_id)
    DEFERRABLE INITIALLY DEFERRED
) STRICT;

CREATE UNIQUE INDEX ux_projects_repo_key ON projects(repo_key) WHERE repo_key IS NOT NULL;
CREATE UNIQUE INDEX ux_projects_active_path ON projects(path_key) WHERE archived_at IS NULL;
CREATE INDEX ix_projects_path_key ON projects(path_key);
CREATE INDEX ix_projects_status_order ON projects(valid_status, favorite DESC, sort_order);

-- Root <-> project is many-to-many. Project primary_root_id is the only pointer.
-- Link provenance is independent of add_mode; scan generation 0 = not seen by scan.
CREATE TABLE root_projects (
  root_id                     INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
  project_id                  INTEGER NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
  link_source                 TEXT NOT NULL CHECK (link_source IN ('scan', 'manual', 'relocated')),
  first_seen_scan_generation  INTEGER NOT NULL DEFAULT 0 CHECK (first_seen_scan_generation >= 0),
  last_seen_scan_generation   INTEGER NOT NULL DEFAULT 0 CHECK (last_seen_scan_generation >= 0),
  created_at                  INTEGER NOT NULL DEFAULT (unixepoch()),
  PRIMARY KEY (root_id, project_id),
  CHECK (last_seen_scan_generation >= first_seen_scan_generation),
  CHECK (link_source <> 'scan' OR first_seen_scan_generation >= 1)
) STRICT;

CREATE INDEX ix_root_projects_project ON root_projects(project_id);

-- Identity audit: every observed identity check, bound to a generation.
CREATE TABLE identity_checks (
  id                     INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id             INTEGER NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
  identity_generation    INTEGER NOT NULL CHECK (identity_generation >= 1),
  boot_id                TEXT NOT NULL CHECK (boot_id <> '' AND boot_id <> 'unborn'),
  checked_at             INTEGER NOT NULL,
  observed_repo_key      TEXT,
  observed_volume_serial TEXT,
  observed_file_id_hex   TEXT,
  verdict                TEXT NOT NULL CHECK (verdict IN ('match', 'mismatch', 'unverifiable')),
  detail                 TEXT
) STRICT;

CREATE INDEX ix_identity_checks_project ON identity_checks(project_id, identity_generation, boot_id, id DESC);

CREATE TABLE identity_rebinds (
  id              INTEGER PRIMARY KEY,
  project_id      INTEGER NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
  old_generation  INTEGER NOT NULL CHECK (old_generation >= 1),
  new_generation  INTEGER NOT NULL CHECK (new_generation >= 2),
  old_repo_key    TEXT REFERENCES repo_identities(repo_key) ON DELETE RESTRICT,
  new_repo_key    TEXT REFERENCES repo_identities(repo_key) ON DELETE RESTRICT,
  old_path_key    TEXT NOT NULL,
  new_path_key    TEXT NOT NULL,
  new_path_display TEXT NOT NULL,
  reason          TEXT NOT NULL CHECK (reason IN ('relocated', 'identity_replaced', 'identity_recovered')),
  actor           TEXT NOT NULL CHECK (actor IN ('user', 'recovery')),
  created_at      INTEGER NOT NULL,
  UNIQUE (project_id, new_generation),
  CHECK (new_generation = old_generation + 1)
) STRICT;

CREATE INDEX ix_identity_rebinds_project ON identity_rebinds(project_id, created_at DESC);

-- ---------------------------------------------------------------------------
-- 5. Worktrees (worktree identity is always scoped to one repo domain)
-- ---------------------------------------------------------------------------
CREATE TABLE worktrees (
  worktree_key          TEXT PRIMARY KEY NOT NULL,
  repo_key              TEXT NOT NULL REFERENCES repo_identities(repo_key) ON DELETE RESTRICT,
  kind                  TEXT NOT NULL CHECK (kind IN ('main', 'linked', 'owned_temp')),
  path_display          TEXT NOT NULL,
  path_key              TEXT NOT NULL,
  gitdir_file_id_hex    TEXT,
  toplevel_file_id_hex  TEXT,
  generation            INTEGER NOT NULL DEFAULT 1 CHECK (generation >= 1),
  state                 TEXT NOT NULL CHECK (state IN ('observed', 'owned', 'retired', 'missing')),
  last_verified_at      INTEGER NOT NULL,
  created_at            INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE UNIQUE INDEX ux_worktrees_live_path ON worktrees(path_key) WHERE state IN ('observed', 'owned');
CREATE INDEX ix_worktrees_repo ON worktrees(repo_key, state);

-- ---------------------------------------------------------------------------
-- 6. Project cache (rebuildable; never authoritative for Git state)
-- ---------------------------------------------------------------------------
CREATE TABLE project_cache (
  project_id          INTEGER PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
  ahead               INTEGER CHECK (ahead IS NULL OR ahead >= 0),
  behind              INTEGER CHECK (behind IS NULL OR behind >= 0),
  local_branch_count  INTEGER CHECK (local_branch_count IS NULL OR local_branch_count >= 0),
  remote_branch_count INTEGER CHECK (remote_branch_count IS NULL OR remote_branch_count >= 0),
  dirty_files         INTEGER,
  head_oid            TEXT,
  last_commit_sha     TEXT,
  last_commit_msg     TEXT,
  last_commit_at      INTEGER,
  remotes_json        TEXT CHECK (remotes_json IS NULL OR json_valid(remotes_json)),
  refreshed_at        INTEGER,
  cache_generation    INTEGER NOT NULL DEFAULT 0 CHECK (cache_generation >= 0)
) STRICT;

-- ---------------------------------------------------------------------------
-- 7. Scan runs (generation is monotonic per root)
-- ---------------------------------------------------------------------------
CREATE TABLE scan_runs (
  id                 INTEGER PRIMARY KEY,
  root_id            INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
  generation         INTEGER NOT NULL CHECK (generation >= 1),
  trigger            TEXT NOT NULL CHECK (trigger IN ('startup', 'manual', 'incremental', 'add_root')),
  started_at         INTEGER NOT NULL,
  finished_at        INTEGER,
  outcome            TEXT NOT NULL DEFAULT 'running' CHECK (outcome IN ('running', 'completed', 'cancelled', 'capped', 'failed')),
  dirs_visited       INTEGER NOT NULL DEFAULT 0 CHECK (dirs_visited >= 0),
  repos_found        INTEGER NOT NULL DEFAULT 0 CHECK (repos_found >= 0),
  repos_new          INTEGER NOT NULL DEFAULT 0 CHECK (repos_new >= 0),
  repos_updated      INTEGER NOT NULL DEFAULT 0 CHECK (repos_updated >= 0),
  entries_limit_hit  INTEGER NOT NULL DEFAULT 0 CHECK (entries_limit_hit IN (0, 1)),
  error_code         TEXT,
  UNIQUE (root_id, generation),
  CHECK ((outcome = 'running') = (finished_at IS NULL)),
  CHECK (finished_at IS NULL OR finished_at >= started_at),
  CHECK (outcome <> 'completed' OR (entries_limit_hit = 0 AND error_code IS NULL))
) STRICT;

CREATE INDEX ix_scan_runs_root ON scan_runs(root_id, started_at DESC);

-- ---------------------------------------------------------------------------
-- 8. Operation history
-- ---------------------------------------------------------------------------
CREATE TABLE operations (
  id            INTEGER PRIMARY KEY,
  project_id    INTEGER REFERENCES projects(id) ON DELETE SET NULL,
  project_name  TEXT NOT NULL,
  repo_key      TEXT,
  op_type       TEXT NOT NULL CHECK (op_type IN (
                  'merge', 'quick_merge', 'batch_merge', 'branch_delete',
                  'remote_branch_delete', 'fetch', 'push', 'scan', 'relocate', 'recover')),
  source_ref    TEXT,
  target_ref    TEXT,
  remote_name   TEXT,
  status        TEXT NOT NULL CHECK (status IN (
                  'running', 'success', 'failed', 'conflict', 'partial', 'cancelled', 'needs_review')),
  error_code    TEXT,
  error_msg     TEXT,
  tx_id         TEXT,
  log_relpath   TEXT,
  detail_json   TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(detail_json)),
  started_at    INTEGER NOT NULL,
  finished_at   INTEGER,
  CHECK (finished_at IS NULL OR finished_at >= started_at)
) STRICT;

CREATE INDEX ix_operations_project_time ON operations(project_id, started_at DESC);
CREATE INDEX ix_operations_time ON operations(started_at DESC);

-- ---------------------------------------------------------------------------
-- 9. Transactions
--    Phase authority: docs/02 section 4. This table only enforces that table.
--    NeedsReview is non-terminal; recovery scans every phase <> 'Closed'.
-- ---------------------------------------------------------------------------
CREATE TABLE transactions (
  id                   TEXT PRIMARY KEY NOT NULL,
  project_id           INTEGER REFERENCES projects(id) ON DELETE SET NULL,
  op_id                INTEGER REFERENCES operations(id) ON DELETE SET NULL,
  batch_id             TEXT REFERENCES batches(id) ON DELETE SET NULL,
  attempt_no           INTEGER NOT NULL DEFAULT 0 CHECK (attempt_no >= 0),
  kind                 TEXT NOT NULL DEFAULT 'merge' CHECK (kind IN ('merge', 'delete_local', 'delete_remote')),
  project_identity_generation INTEGER NOT NULL DEFAULT 1 CHECK (project_identity_generation >= 1),
  repo_key             TEXT REFERENCES repo_identities(repo_key) ON DELETE RESTRICT,
  worktree_key         TEXT REFERENCES worktrees(worktree_key) ON DELETE SET NULL,
  phase                TEXT NOT NULL CHECK (phase IN (
                         'Created', 'Checking', 'Fetching', 'Computing', 'ResultReady',
                         'EffectReady', 'IntentCommitted', 'Recording', 'Stopping',
                         'Cleaning', 'Closed', 'NeedsReview')),
  baseline_kind        TEXT CHECK (baseline_kind IN ('RemoteBaseline', 'LocalBaseline')),
  source_ref           TEXT NOT NULL,
  target_ref           TEXT NOT NULL,
  remote_name          TEXT,
  local_target_old     TEXT,
  remote_expected_old  TEXT,
  remote_endpoint_hash TEXT CHECK (remote_endpoint_hash IS NULL OR length(remote_endpoint_hash) = 64),
  result_oid           TEXT,
  result_ref           TEXT,
  remote_effect        TEXT NOT NULL DEFAULT 'NotDispatched' CHECK (remote_effect IN (
                         'NotDispatched', 'AckAccepted', 'AckRejected', 'Unknown')),
  remote_observation   TEXT NOT NULL DEFAULT 'NotChecked' CHECK (remote_observation IN (
                         'EqualDesired', 'EqualExpected', 'Other', 'Absent', 'Unreachable', 'NotChecked')),
  local_outcome        TEXT NOT NULL DEFAULT 'NotRequested' CHECK (local_outcome IN (
                         'NotRequested', 'Applied', 'Pending')),
  cleanup_state        TEXT NOT NULL DEFAULT 'Pending' CHECK (cleanup_state IN (
                         'Pending', 'Clean', 'Retained')),
  capabilities_id      INTEGER REFERENCES git_environments(id) ON DELETE SET NULL,
  detail_json          TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(detail_json)),
  created_at           INTEGER NOT NULL,
  updated_at           INTEGER NOT NULL
) STRICT;

CREATE INDEX ix_transactions_phase ON transactions(phase);
CREATE INDEX ix_transactions_project ON transactions(project_id, created_at DESC);
CREATE INDEX ix_transactions_repo ON transactions(repo_key, created_at DESC);
CREATE INDEX ix_transactions_batch ON transactions(batch_id) WHERE batch_id IS NOT NULL;
CREATE UNIQUE INDEX ux_transactions_result_ref ON transactions(result_ref) WHERE result_ref IS NOT NULL;

-- ---------------------------------------------------------------------------
-- 10. Attempts
--     attempt identity and intent are immutable; intent is durable before
--     launch_state may become 'launched'. Outcomes live in a separate table.
-- ---------------------------------------------------------------------------
CREATE TABLE attempts (
  id                  TEXT PRIMARY KEY NOT NULL,
  tx_id               TEXT NOT NULL REFERENCES transactions(id) ON DELETE CASCADE,
  attempt_no          INTEGER NOT NULL CHECK (attempt_no >= 1),
  kind                TEXT NOT NULL CHECK (kind IN (
                        'prepare', 'push', 'delete_local', 'delete_remote', 'local_apply')),
  project_id          INTEGER REFERENCES projects(id) ON DELETE SET NULL,
  project_name        TEXT NOT NULL,
  repo_key            TEXT NOT NULL REFERENCES repo_identities(repo_key) ON DELETE RESTRICT,
  worktree_key        TEXT REFERENCES worktrees(worktree_key) ON DELETE SET NULL,
  boot_id             TEXT NOT NULL,
  intent_json         TEXT NOT NULL CHECK (json_valid(intent_json)),
  intent_sha256       TEXT NOT NULL CHECK (length(intent_sha256) = 64),
  requested_at        INTEGER NOT NULL,
  intent_committed_at INTEGER,
  launch_state        TEXT NOT NULL DEFAULT 'not_launched'
                        CHECK (launch_state IN ('not_launched', 'launched', 'launch_failed')),
  launched_at         INTEGER,
  UNIQUE (tx_id, attempt_no),
  CHECK ((launch_state = 'launched') = (launched_at IS NOT NULL)),
  CHECK (launch_state <> 'launched' OR intent_committed_at IS NOT NULL),
  CHECK (intent_committed_at IS NULL OR intent_committed_at >= requested_at),
  CHECK (launched_at IS NULL OR launched_at >= requested_at)
) STRICT;

CREATE INDEX ix_attempts_repo ON attempts(repo_key, launched_at);
CREATE INDEX ix_attempts_tx ON attempts(tx_id, attempt_no DESC);

CREATE TABLE attempt_outcomes (
  attempt_id     TEXT PRIMARY KEY REFERENCES attempts(id) ON DELETE CASCADE,
  revision       INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1),
  effect_evidence TEXT NOT NULL CHECK (effect_evidence IN (
                    'no_dispatch', 'porcelain_accepted', 'porcelain_rejected',
                    'dispatch_uncertain', 'local_applied', 'local_pending')),
  remote_effect  TEXT NOT NULL CHECK (remote_effect IN (
                   'NotDispatched', 'AckAccepted', 'AckRejected', 'Unknown')),
  local_outcome  TEXT NOT NULL CHECK (local_outcome IN ('NotRequested', 'Applied', 'Pending')),
  cleanup_state  TEXT NOT NULL CHECK (cleanup_state IN ('Pending', 'Clean', 'Retained')),
  result_oid     TEXT,
  error_code     TEXT,
  detail_json    TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(detail_json)),
  recorded_at    INTEGER NOT NULL,
  is_final       INTEGER NOT NULL DEFAULT 0 CHECK (is_final IN (0, 1)),
  -- An unconfirmed remote effect can never be presented as an applied result.
  CHECK (remote_effect = CASE effect_evidence
    WHEN 'porcelain_accepted' THEN 'AckAccepted' WHEN 'porcelain_rejected' THEN 'AckRejected'
    WHEN 'dispatch_uncertain' THEN 'Unknown' ELSE 'NotDispatched' END),
  CHECK (local_outcome = CASE effect_evidence
    WHEN 'local_applied' THEN 'Applied' WHEN 'local_pending' THEN 'Pending'
    ELSE 'NotRequested' END),
  CHECK (effect_evidence NOT IN ('no_dispatch', 'dispatch_uncertain', 'local_pending')
         OR (json_type(detail_json, '$.reason') IS 'text' AND length(json_extract(detail_json, '$.reason')) > 0))
) STRICT;

-- Append-only observations. They never authorize retry or local apply.
CREATE TABLE remote_observations (
  id            INTEGER PRIMARY KEY,
  attempt_id    TEXT NOT NULL REFERENCES attempts(id) ON DELETE CASCADE,
  observed_at   INTEGER NOT NULL,
  remote_name   TEXT,
  ref_name      TEXT NOT NULL,
  endpoint_hash TEXT CHECK (endpoint_hash IS NULL OR length(endpoint_hash) = 64),
  observation   TEXT NOT NULL CHECK (observation IN (
                  'EqualDesired', 'EqualExpected', 'Other', 'Absent', 'Unreachable', 'NotChecked')),
  observed_oid  TEXT,
  source        TEXT NOT NULL DEFAULT 'ls_remote' CHECK (source IN ('ls_remote', 'push_porcelain')),
  raw_sha256    TEXT CHECK (raw_sha256 IS NULL OR length(raw_sha256) = 64),
  porcelain_result TEXT CHECK (porcelain_result IN ('accepted', 'rejected')),
  CHECK (porcelain_result IS NULL OR (source = 'push_porcelain' AND raw_sha256 IS NOT NULL))
) STRICT;

CREATE INDEX ix_remote_observations_attempt ON remote_observations(attempt_id, observed_at);

-- Preflight evidence per attempt. 'unknown' must be treated as reject by callers.
CREATE TABLE preflight_results (
  attempt_id  TEXT NOT NULL REFERENCES attempts(id) ON DELETE CASCADE,
  check_code  TEXT NOT NULL CHECK (check_code IN (
                'git_env', 'repo_identity', 'op_in_progress', 'lock_files', 'strict_clean',
                'detached_head', 'worktree_occupancy', 'shallow_repo', 'target_policy',
                'source_policy', 'extension_trust', 'endpoint_gate', 'capability', 'disk_space')),
  outcome     TEXT NOT NULL CHECK (outcome IN ('pass', 'reject', 'unknown')),
  detail      TEXT,
  checked_at  INTEGER NOT NULL,
  PRIMARY KEY (attempt_id, check_code)
) STRICT;

-- ---------------------------------------------------------------------------
-- 11. Batches - persisted all-member anchored barrier.
--     ReadyToCommit freezes the plan; only explicit Committing enables serial intent.
-- ---------------------------------------------------------------------------
CREATE TABLE batches (
  id                TEXT PRIMARY KEY NOT NULL,
  op_id             INTEGER REFERENCES operations(id) ON DELETE SET NULL,
  state             TEXT NOT NULL CHECK (state IN (
                      'Preparing', 'ReadyToCommit', 'Committing', 'Stopping', 'Closed', 'NeedsReview')),
  mode              TEXT NOT NULL CHECK (mode IN ('Push', 'Local')),
  members_total     INTEGER NOT NULL CHECK (members_total >= 1),
  members_ready     INTEGER NOT NULL DEFAULT 0 CHECK (members_ready >= 0),
  barrier_tx        TEXT REFERENCES transactions(id) ON DELETE RESTRICT,
  gate_created_at   INTEGER,
  gate_boot_id      TEXT,
  commit_boot_id    TEXT,
  commit_confirmed_at INTEGER,
  created_at        INTEGER NOT NULL,
  updated_at        INTEGER NOT NULL,
  closed_at         INTEGER,
  detail_json       TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(detail_json)),
  CHECK (members_ready <= members_total),
  CHECK ((barrier_tx IS NULL) = (gate_created_at IS NULL)),
  CHECK ((barrier_tx IS NULL) = (gate_boot_id IS NULL)),
  CHECK ((commit_confirmed_at IS NULL) = (commit_boot_id IS NULL)),
  CHECK (commit_boot_id IS NULL OR (gate_boot_id IS NOT NULL AND commit_boot_id = gate_boot_id
                                  AND commit_confirmed_at >= gate_created_at)),
  CHECK (state <> 'Preparing' OR (barrier_tx IS NULL AND commit_boot_id IS NULL)),
  CHECK (state NOT IN ('ReadyToCommit', 'Committing') OR (barrier_tx IS NOT NULL AND members_ready = members_total)),
  CHECK (state <> 'ReadyToCommit' OR commit_boot_id IS NULL),
  CHECK (state <> 'Committing' OR commit_boot_id IS NOT NULL)
) STRICT;

CREATE INDEX ix_batches_state ON batches(state);

CREATE TABLE batch_members (
  batch_id      TEXT NOT NULL REFERENCES batches(id) ON DELETE CASCADE,
  seq           INTEGER NOT NULL CHECK (seq >= 1),
  tx_id         TEXT NOT NULL REFERENCES transactions(id) ON DELETE RESTRICT,
  project_id    INTEGER REFERENCES projects(id) ON DELETE SET NULL,
  project_name  TEXT NOT NULL,
  repo_key      TEXT NOT NULL REFERENCES repo_identities(repo_key) ON DELETE RESTRICT,
  result_oid    TEXT,
  member_state  TEXT NOT NULL CHECK (member_state IN (
                  'NotStarted', 'Prepared', 'Failed', 'Cancelled',
                  'Acked', 'Rejected', 'Unknown', 'RemoteNoOp',
                  'LocalApplied', 'LocalAlreadyEqual', 'LocalPending')),
  prepared_at   INTEGER,
  settled_at    INTEGER,
  continue_allowed INTEGER NOT NULL DEFAULT 0 CHECK (continue_allowed IN (0, 1)),
  no_write_evidence_json TEXT CHECK (no_write_evidence_json IS NULL OR json_valid(no_write_evidence_json)),
  detail_json   TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(detail_json)),
  PRIMARY KEY (batch_id, seq),
  UNIQUE (batch_id, tx_id),
  UNIQUE (batch_id, repo_key),
  CHECK (member_state <> 'Prepared' OR prepared_at IS NOT NULL),
  CHECK ((member_state IN ('NotStarted', 'Prepared')) = (settled_at IS NULL)),
  CHECK (continue_allowed = 0 OR member_state IN ('Acked','RemoteNoOp','LocalApplied','LocalAlreadyEqual','LocalPending')),
  CHECK (no_write_evidence_json IS NULL OR member_state IN ('RemoteNoOp','LocalAlreadyEqual','LocalPending')),
  CHECK (settled_at IS NULL OR prepared_at IS NULL OR settled_at >= prepared_at)
) STRICT;

-- ---------------------------------------------------------------------------
-- 11b. Repo write leases (in-process slots remain authoritative; this table
--      makes the holder crash-visible so recovery never adopts a stale lease).
-- ---------------------------------------------------------------------------
CREATE TABLE repo_leases (
  id              INTEGER PRIMARY KEY,
  repo_key        TEXT NOT NULL REFERENCES repo_identities(repo_key) ON DELETE RESTRICT,
  holder_boot_id  TEXT NOT NULL,
  holder_job_id   TEXT NOT NULL,
  lease_kind      TEXT NOT NULL CHECK (lease_kind IN ('local_exclusive', 'remote_write', 'prepare_read')),
  state           TEXT NOT NULL CHECK (state IN ('held', 'released', 'stale')),
  acquired_at     INTEGER NOT NULL,
  heartbeat_at    INTEGER NOT NULL,
  released_at     INTEGER,
  CHECK (state <> 'released' OR released_at IS NOT NULL),
  CHECK (released_at IS NULL OR released_at >= acquired_at),
  CHECK (heartbeat_at >= acquired_at)
) STRICT;

CREATE UNIQUE INDEX ux_repo_leases_one_held ON repo_leases(repo_key) WHERE state = 'held';
CREATE INDEX ix_repo_leases_boot ON repo_leases(holder_boot_id, state);
CREATE INDEX ix_repo_leases_repo ON repo_leases(repo_key, acquired_at DESC);

-- ---------------------------------------------------------------------------
-- 12. Trusted remote endpoints (user-confirmed; empty list = no remote writes)
-- ---------------------------------------------------------------------------
CREATE TABLE trusted_endpoints (
  endpoint_key           TEXT PRIMARY KEY NOT NULL,
  scheme                 TEXT NOT NULL CHECK (scheme IN ('ssh', 'https', 'git')),
  host                   TEXT NOT NULL,
  canonical_url_redacted TEXT NOT NULL,
  trust_version          INTEGER NOT NULL DEFAULT 1 CHECK (trust_version >= 1),
  confirmed_at           INTEGER NOT NULL,
  note                   TEXT
) STRICT;

-- ---------------------------------------------------------------------------
-- 13. Durable request log: a stable request_id makes ACK replay idempotent.
--     A completed request is immutable: replay returns the stored result.
-- ---------------------------------------------------------------------------
CREATE TABLE request_log (
  request_id      TEXT PRIMARY KEY NOT NULL,
  kind            TEXT NOT NULL,
  payload_sha256  TEXT NOT NULL CHECK (length(payload_sha256) = 64),
  result_json     TEXT CHECK (result_json IS NULL OR json_valid(result_json)),
  created_at      INTEGER NOT NULL,
  completed_at    INTEGER,
  CHECK (completed_at IS NULL OR completed_at >= created_at)
) STRICT;

-- ---------------------------------------------------------------------------
-- 14. Database generations, retained files, backups
--     Restore never attaches an old WAL to a new database: every generation
--     records its own file set, and the WAL/SHM of a retired generation are
--     retained in place beside that generation's database file only.
-- ---------------------------------------------------------------------------
CREATE TABLE db_generations (
  generation         INTEGER PRIMARY KEY CHECK (generation >= 1),
  kind               TEXT NOT NULL CHECK (kind IN ('live', 'backup', 'restored', 'migrated')),
  parent_generation  INTEGER REFERENCES db_generations(generation) ON DELETE RESTRICT,
  db_sha256          TEXT CHECK (db_sha256 IS NULL OR length(db_sha256) = 64),
  size_bytes         INTEGER NOT NULL DEFAULT 0 CHECK (size_bytes >= 0),
  app_version        TEXT NOT NULL,
  schema_version     INTEGER NOT NULL CHECK (schema_version >= 1),
  integrity_result   TEXT NOT NULL CHECK (integrity_result IN ('ok', 'failed', 'not_checked')),
  created_at         INTEGER NOT NULL,
  sealed_at          INTEGER,
  CHECK (kind NOT IN ('backup', 'restored', 'migrated') OR parent_generation IS NOT NULL),
  CHECK (parent_generation IS NULL OR parent_generation < generation),
  CHECK (sealed_at IS NULL OR sealed_at >= created_at),
  CHECK (kind <> 'backup' OR integrity_result <> 'ok' OR db_sha256 IS NOT NULL)
) STRICT;

CREATE TABLE db_generation_files (
  generation     INTEGER NOT NULL REFERENCES db_generations(generation) ON DELETE RESTRICT,
  role           TEXT NOT NULL CHECK (role IN ('db', 'wal', 'shm', 'staging_db')),
  path_display   TEXT NOT NULL,
  sha256         TEXT CHECK (sha256 IS NULL OR length(sha256) = 64),
  size_bytes     INTEGER CHECK (size_bytes IS NULL OR size_bytes >= 0),
  retained       INTEGER NOT NULL DEFAULT 1 CHECK (retained IN (0, 1)),
  created_at     INTEGER NOT NULL DEFAULT (unixepoch()),
  PRIMARY KEY (generation, role),
  CHECK (role <> 'shm' OR sha256 IS NULL)
) STRICT;

CREATE TABLE backups (
  id                INTEGER PRIMARY KEY,
  generation        INTEGER NOT NULL UNIQUE REFERENCES db_generations(generation) ON DELETE RESTRICT,
  path_display      TEXT NOT NULL,
  staging_relpath   TEXT NOT NULL,
  manifest_relpath  TEXT NOT NULL,
  size_bytes        INTEGER NOT NULL CHECK (size_bytes >= 0),
  sha256            TEXT NOT NULL CHECK (length(sha256) = 64),
  reason            TEXT NOT NULL CHECK (reason IN ('daily', 'pre_upgrade', 'pre_restore', 'manual')),
  source_generation INTEGER NOT NULL REFERENCES db_generations(generation) ON DELETE RESTRICT,
  created_at        INTEGER NOT NULL,
  verified_at       INTEGER,
  published_at      INTEGER,
  integrity_result  TEXT NOT NULL CHECK (integrity_result IN ('ok', 'failed', 'not_checked')),
  published         INTEGER NOT NULL DEFAULT 0 CHECK (published IN (0, 1)),
  CHECK (published = 0 OR integrity_result = 'ok'),
  CHECK (published = 0 OR (verified_at IS NOT NULL AND published_at IS NOT NULL AND published_at >= verified_at))
) STRICT;

CREATE INDEX ix_backups_reason_time ON backups(reason, created_at DESC);

-- ---------------------------------------------------------------------------
-- 15. Recovery reports
-- ---------------------------------------------------------------------------
CREATE TABLE recovery_reports (
  id           INTEGER PRIMARY KEY,
  boot_id      TEXT NOT NULL,
  started_at   INTEGER NOT NULL,
  finished_at  INTEGER,
  outcome      TEXT NOT NULL CHECK (outcome IN ('running', 'clean', 'repaired', 'needs_review', 'failed')),
  items_json   TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(items_json)),
  detail       TEXT,
  CHECK (finished_at IS NULL OR finished_at >= started_at)
) STRICT;

-- ---------------------------------------------------------------------------
-- 16. Seeds
-- ---------------------------------------------------------------------------
INSERT INTO meta(key, value) VALUES
  ('schema_version', '1'),
  ('active_generation', '1'),
  ('boot_id', 'unborn'),
  ('last_clean_shutdown', '1'),
  ('instance_id', lower(hex(randomblob(16))));

INSERT INTO schema_migrations (version, applied_at, app_version, duration_ms)
VALUES (1, unixepoch(), '0.0.0-schema', 0);

INSERT INTO db_generations
  (generation, kind, parent_generation, db_sha256, size_bytes, app_version, schema_version, integrity_result, created_at)
VALUES
  (1, 'live', NULL, NULL, 0, '0.0.0-schema', 1, 'not_checked', unixepoch());

-- ---------------------------------------------------------------------------
-- 17. Views
-- ---------------------------------------------------------------------------
CREATE VIEW v_project_root_links AS
SELECT p.id AS project_id, p.name AS project_name,
       rp.root_id, r.name AS root_name, (p.primary_root_id = rp.root_id) AS is_lead, rp.link_source
FROM projects p
JOIN root_projects rp ON rp.project_id = p.id
JOIN roots r ON r.id = rp.root_id;

CREATE VIEW v_attempt_latest AS
SELECT a.id AS attempt_id, a.tx_id, a.attempt_no, a.kind, a.repo_key,
       o.revision, o.remote_effect, o.local_outcome, o.cleanup_state, o.is_final
FROM attempts a
LEFT JOIN attempt_outcomes o ON o.attempt_id = a.id;

CREATE VIEW v_batch_gate AS
SELECT b.id, b.state, b.mode, b.members_total, b.barrier_tx, b.gate_created_at,
       (SELECT COUNT(*) FROM batch_members m WHERE m.batch_id = b.id) AS member_rows,
       (SELECT COUNT(*) FROM batch_members m WHERE m.batch_id = b.id AND m.member_state = 'Prepared') AS prepared_rows
FROM batches b;

-- Browse is not a write authorization. Latest means append order, not wall clock.
CREATE VIEW v_project_write_gate AS
SELECT p.id AS project_id, p.name, p.path_display, p.valid_status,
       (p.archived_at IS NULL AND p.valid_status = 1 AND p.identity_strength = 1
        AND i.identity_strength IS 1 AND b.value <> 'unborn' AND b.value <> ''
        AND c.verdict IS 'match' AND c.observed_repo_key IS p.repo_key
        AND c.observed_volume_serial IS i.volume_serial AND c.observed_file_id_hex IS i.file_id_hex
        AND r.state IS 'complete') AS write_eligible
FROM projects p
JOIN meta b ON b.key = 'boot_id'
LEFT JOIN repo_identities i ON i.repo_key = p.repo_key
LEFT JOIN identity_checks c ON c.id = (
  SELECT id FROM identity_checks
  WHERE project_id = p.id AND identity_generation = p.identity_generation AND boot_id = b.value
  ORDER BY id DESC LIMIT 1
)
LEFT JOIN repo_reconciliation r ON r.repo_key = p.repo_key AND r.boot_id = b.value;

-- Unfinished work: every non-Closed transaction, including NeedsReview and
-- rows whose cleanup has not completed.
CREATE VIEW v_open_work AS
SELECT t.id AS tx_id, t.project_id, t.phase, t.remote_effect,
       t.local_outcome, t.cleanup_state, t.updated_at
FROM transactions t
WHERE t.phase <> 'Closed' OR t.cleanup_state <> 'Clean';

-- ---------------------------------------------------------------------------
-- 18. Primary root: first link assigns; direct pointer swap requires a link.
-- ---------------------------------------------------------------------------
CREATE TRIGGER trg_root_projects_assign_primary
AFTER INSERT ON root_projects
BEGIN
  UPDATE projects SET primary_root_id = NEW.root_id
  WHERE id = NEW.project_id AND primary_root_id IS NULL;
END;

CREATE TRIGGER trg_root_projects_link_identity_immutable
BEFORE UPDATE OF project_id, root_id ON root_projects
WHEN NEW.root_id IS NOT OLD.root_id OR NEW.project_id IS NOT OLD.project_id
BEGIN
  SELECT RAISE(ABORT, 'root_projects: link identity cannot change');
END;

CREATE TRIGGER trg_root_projects_reassign_primary
AFTER DELETE ON root_projects
BEGIN
  UPDATE projects SET primary_root_id = (
    SELECT min(root_id) FROM root_projects WHERE project_id = OLD.project_id
  ) WHERE id = OLD.project_id AND primary_root_id = OLD.root_id;
END;

CREATE TRIGGER trg_projects_primary_requires_link
BEFORE UPDATE OF primary_root_id ON projects
WHEN (NEW.primary_root_id IS NULL AND EXISTS (
        SELECT 1 FROM root_projects WHERE project_id = NEW.id))
  OR (NEW.primary_root_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM root_projects WHERE project_id = NEW.id AND root_id = NEW.primary_root_id))
BEGIN
  SELECT RAISE(ABORT, 'projects: primary root must be an existing linked root');
END;

-- ---------------------------------------------------------------------------
-- 19. Archive retains IDs; inserting a rebind record atomically applies it.
-- ---------------------------------------------------------------------------
CREATE TRIGGER trg_projects_initial_identity
BEFORE INSERT ON projects
WHEN NEW.primary_root_id IS NOT NULL OR NEW.identity_generation <> 1
  OR (NEW.repo_key IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM repo_identities WHERE repo_key = NEW.repo_key AND identity_strength = 1))
BEGIN
  SELECT RAISE(ABORT, 'projects: invalid initial identity or primary root');
END;

CREATE TRIGGER trg_projects_no_delete
BEFORE DELETE ON projects
BEGIN
  SELECT RAISE(ABORT, 'projects: archive; never delete project history');
END;

CREATE TRIGGER trg_repo_identity_immutable
BEFORE UPDATE OF repo_key, volume_serial, file_id_hex, common_dir_key, identity_strength ON repo_identities
WHEN NEW.repo_key IS NOT OLD.repo_key OR NEW.volume_serial IS NOT OLD.volume_serial
  OR NEW.file_id_hex IS NOT OLD.file_id_hex OR NEW.common_dir_key IS NOT OLD.common_dir_key
  OR NEW.identity_strength IS NOT OLD.identity_strength
BEGIN
  SELECT RAISE(ABORT, 'repo_identities: identity facts are immutable');
END;

CREATE TRIGGER trg_projects_identity_requires_rebind
BEFORE UPDATE OF id, identity_generation, path_key, repo_key ON projects
WHEN NEW.id <> OLD.id OR (
  (NEW.identity_generation <> OLD.identity_generation OR NEW.path_key <> OLD.path_key
   OR NEW.repo_key IS NOT OLD.repo_key)
  AND NOT EXISTS (SELECT 1 FROM identity_rebinds r
    WHERE r.project_id = OLD.id AND r.old_generation = OLD.identity_generation
      AND r.new_generation = NEW.identity_generation AND r.old_repo_key IS OLD.repo_key
      AND r.new_repo_key IS NEW.repo_key AND r.old_path_key = OLD.path_key AND r.new_path_key = NEW.path_key
      AND r.new_path_display = NEW.path_display AND NEW.valid_status = 0))
BEGIN
  SELECT RAISE(ABORT, 'projects: identity change requires a matching rebind');
END;

CREATE TRIGGER trg_identity_rebinds_apply
AFTER INSERT ON identity_rebinds
BEGIN
  SELECT RAISE(ABORT, 'identity_rebinds: stale, archived or invalid source/destination')
  WHERE NOT EXISTS (SELECT 1 FROM projects p
    WHERE p.id = NEW.project_id AND p.archived_at IS NULL AND p.identity_generation = NEW.old_generation
      AND p.repo_key IS NEW.old_repo_key AND p.path_key = NEW.old_path_key)
    OR (NEW.new_repo_key IS NOT NULL AND NOT EXISTS (
      SELECT 1 FROM repo_identities WHERE repo_key = NEW.new_repo_key AND identity_strength = 1));
  UPDATE projects SET identity_generation = NEW.new_generation, path_key = NEW.new_path_key,
    path_display = NEW.new_path_display, repo_key = NEW.new_repo_key,
    identity_strength = (NEW.new_repo_key IS NOT NULL), valid_status = 0, updated_at = NEW.created_at
  WHERE id = NEW.project_id;
  DELETE FROM project_cache WHERE project_id = NEW.project_id;
END;

CREATE TRIGGER trg_identity_rebinds_no_update BEFORE UPDATE ON identity_rebinds
BEGIN SELECT RAISE(ABORT, 'identity_rebinds: append-only'); END;
CREATE TRIGGER trg_identity_rebinds_no_delete BEFORE DELETE ON identity_rebinds
BEGIN SELECT RAISE(ABORT, 'identity_rebinds: append-only'); END;

CREATE TRIGGER trg_identity_checks_current_boot
BEFORE INSERT ON identity_checks
WHEN NOT EXISTS (SELECT 1 FROM projects p JOIN meta b ON b.key = 'boot_id'
  WHERE p.id = NEW.project_id AND p.identity_generation = NEW.identity_generation AND b.value = NEW.boot_id)
BEGIN
  SELECT RAISE(ABORT, 'identity_checks: stale boot or generation');
END;

-- ---------------------------------------------------------------------------
-- 20. Triggers: transaction phase transitions exactly as docs/02 section 4.
--     Closed is terminal. NeedsReview is not terminal.
-- ---------------------------------------------------------------------------
CREATE TRIGGER trg_transactions_phase_legal
BEFORE UPDATE OF phase ON transactions
WHEN NEW.phase <> OLD.phase AND NOT (
     (OLD.phase = 'Created'         AND NEW.phase IN ('Checking', 'Stopping'))
  OR (OLD.phase = 'Checking'        AND (NEW.phase IN ('Fetching', 'Stopping', 'NeedsReview')
                                      OR (NEW.phase = 'EffectReady' AND OLD.kind IN ('delete_local', 'delete_remote'))))
  OR (OLD.phase = 'Fetching'        AND NEW.phase IN ('Computing', 'Stopping', 'NeedsReview'))
  OR (OLD.phase = 'Computing'       AND NEW.phase IN ('ResultReady', 'Stopping', 'NeedsReview'))
  OR (OLD.phase = 'ResultReady'     AND NEW.phase IN ('EffectReady', 'Stopping', 'NeedsReview'))
  OR (OLD.phase = 'EffectReady'     AND NEW.phase IN ('IntentCommitted', 'Cleaning', 'Stopping', 'NeedsReview'))
  OR (OLD.phase = 'IntentCommitted' AND NEW.phase IN ('Recording', 'NeedsReview'))
  OR (OLD.phase = 'Recording'       AND NEW.phase IN ('EffectReady', 'Cleaning', 'NeedsReview'))
  OR (OLD.phase = 'Stopping'        AND NEW.phase IN ('Cleaning', 'NeedsReview'))
  OR (OLD.phase = 'Cleaning'        AND NEW.phase IN ('Closed', 'NeedsReview'))
  OR (OLD.phase = 'NeedsReview'     AND (NEW.phase IN ('Cleaning', 'Closed')
                                      OR (NEW.phase = 'EffectReady' AND OLD.batch_id IS NULL
                                          AND OLD.remote_effect NOT IN ('Unknown', 'AckRejected'))))
)
BEGIN
  SELECT RAISE(ABORT, 'transactions: illegal phase transition');
END;

-- ---------------------------------------------------------------------------
-- 21. Triggers: attempts are immutable; launch state only moves forward.
-- ---------------------------------------------------------------------------
CREATE TRIGGER trg_attempts_identity_immutable
BEFORE UPDATE OF id, tx_id, attempt_no, kind, project_id, project_name, repo_key,
                 worktree_key, boot_id, intent_json, intent_sha256, requested_at, intent_committed_at
ON attempts
WHEN NEW.id IS NOT OLD.id
  OR NEW.tx_id IS NOT OLD.tx_id
  OR NEW.attempt_no IS NOT OLD.attempt_no
  OR NEW.kind IS NOT OLD.kind
  OR NEW.project_id IS NOT OLD.project_id
  OR NEW.project_name IS NOT OLD.project_name
  OR NEW.repo_key IS NOT OLD.repo_key
  OR NEW.worktree_key IS NOT OLD.worktree_key
  OR NEW.boot_id IS NOT OLD.boot_id
  OR NEW.intent_json IS NOT OLD.intent_json
  OR NEW.intent_sha256 IS NOT OLD.intent_sha256
  OR NEW.requested_at IS NOT OLD.requested_at
  OR NEW.intent_committed_at IS NOT OLD.intent_committed_at
BEGIN
  SELECT RAISE(ABORT, 'attempts: identity and intent are immutable');
END;

CREATE TRIGGER trg_attempts_launch_monotonic
BEFORE UPDATE OF launch_state ON attempts
WHEN NOT (
     NEW.launch_state = OLD.launch_state
  OR (OLD.launch_state = 'not_launched' AND NEW.launch_state IN ('launched', 'launch_failed'))
)
BEGIN
  SELECT RAISE(ABORT, 'attempts: launch_state cannot move backwards');
END;

CREATE TRIGGER trg_attempts_no_delete_after_launch
BEFORE DELETE ON attempts
WHEN OLD.intent_committed_at IS NOT NULL OR OLD.launch_state <> 'not_launched'
  OR EXISTS (SELECT 1 FROM attempt_outcomes o WHERE o.attempt_id = OLD.id)
BEGIN
  SELECT RAISE(ABORT, 'attempts: launched or recorded attempts are retained');
END;

-- ---------------------------------------------------------------------------
-- 22. Triggers: outcomes are revised, never rewritten in place; final freezes.
-- ---------------------------------------------------------------------------
CREATE TRIGGER trg_attempt_outcomes_revision_step
BEFORE UPDATE ON attempt_outcomes
WHEN NEW.revision <> OLD.revision + 1
BEGIN
  SELECT RAISE(ABORT, 'attempt_outcomes: revision must increase by exactly 1');
END;

CREATE TRIGGER trg_attempt_outcomes_final_immutable
BEFORE UPDATE ON attempt_outcomes
WHEN OLD.is_final = 1
BEGIN
  SELECT RAISE(ABORT, 'attempt_outcomes: final outcome is immutable');
END;

CREATE TRIGGER trg_attempt_outcomes_attempt_immutable
BEFORE UPDATE OF attempt_id ON attempt_outcomes
WHEN NEW.attempt_id IS NOT OLD.attempt_id
BEGIN
  SELECT RAISE(ABORT, 'attempt_outcomes: attempt_id is immutable');
END;

-- ---------------------------------------------------------------------------
-- 23. Triggers: remote observations and identity checks are append-only.
-- ---------------------------------------------------------------------------
CREATE TRIGGER trg_remote_observations_no_update
BEFORE UPDATE ON remote_observations
BEGIN
  SELECT RAISE(ABORT, 'remote_observations: append-only');
END;

CREATE TRIGGER trg_remote_observations_no_delete
BEFORE DELETE ON remote_observations
BEGIN
  SELECT RAISE(ABORT, 'remote_observations: append-only');
END;

CREATE TRIGGER trg_identity_checks_no_update
BEFORE UPDATE ON identity_checks
BEGIN
  SELECT RAISE(ABORT, 'identity_checks: append-only');
END;

CREATE TRIGGER trg_identity_checks_no_delete
BEFORE DELETE ON identity_checks
BEGIN
  SELECT RAISE(ABORT, 'identity_checks: append-only');
END;

-- ---------------------------------------------------------------------------
-- 24. Batch plan freeze and the one eligible serial member.
-- ---------------------------------------------------------------------------
CREATE VIEW v_batch_next_effect AS
SELECT b.id AS batch_id, m.tx_id, b.mode, b.commit_boot_id
FROM batches b JOIN batch_members m ON m.batch_id = b.id
JOIN meta boot ON boot.key = 'boot_id' AND boot.value = b.commit_boot_id
WHERE b.state = 'Committing' AND m.member_state = 'Prepared'
  AND NOT EXISTS (SELECT 1 FROM batch_members prior
    WHERE prior.batch_id = b.id AND prior.seq < m.seq AND prior.continue_allowed = 0);

CREATE TRIGGER trg_batches_initial_state
BEFORE INSERT ON batches WHEN NEW.state <> 'Preparing'
BEGIN SELECT RAISE(ABORT, 'batches: initial state must be Preparing'); END;

CREATE TRIGGER trg_batches_transition_legal
BEFORE UPDATE OF state ON batches
WHEN NEW.state <> OLD.state AND NOT (
     (OLD.state = 'Preparing'     AND NEW.state IN ('ReadyToCommit', 'Stopping'))
  OR (OLD.state = 'ReadyToCommit' AND NEW.state IN ('Committing', 'Stopping'))
  OR (OLD.state = 'Committing'   AND NEW.state IN ('Stopping', 'Closed'))
  OR (OLD.state = 'Stopping'     AND NEW.state IN ('Closed', 'NeedsReview'))
  OR (OLD.state = 'NeedsReview'  AND NEW.state IN ('Stopping', 'Closed'))
)
BEGIN SELECT RAISE(ABORT, 'batches: illegal batch state transition'); END;

CREATE TRIGGER trg_batches_gate_plan
BEFORE UPDATE OF state ON batches WHEN OLD.state = 'Preparing' AND NEW.state = 'ReadyToCommit'
BEGIN
  SELECT RAISE(ABORT, 'batch gate: requires current boot and complete prepared plan')
  WHERE NEW.gate_boot_id IS NOT (SELECT value FROM meta WHERE key = 'boot_id')
    OR NEW.gate_boot_id IN ('', 'unborn')
    OR (SELECT count(*) FROM batch_members WHERE batch_id = NEW.id) <> NEW.members_total
    OR NOT EXISTS (SELECT 1 FROM batch_members WHERE batch_id = NEW.id AND tx_id = NEW.barrier_tx)
    OR EXISTS (SELECT 1 FROM batch_members m JOIN transactions t ON t.id = m.tx_id
      WHERE m.batch_id = NEW.id AND (m.seq > NEW.members_total OR m.member_state <> 'Prepared'
        OR t.phase <> 'EffectReady' OR t.batch_id IS NOT NEW.id OR t.repo_key IS NOT m.repo_key
        OR t.project_id IS NOT m.project_id OR m.project_id IS NULL OR m.result_oid IS NOT t.result_oid
        OR (t.kind = 'merge' AND (coalesce(t.result_oid, '') = '' OR t.result_ref IS NOT ('refs/gfm/result/' || t.id)))
        OR (t.kind = 'delete_remote' AND (NEW.mode <> 'Push' OR coalesce(t.remote_expected_old, '') = ''))
        OR (t.kind = 'delete_local' AND (NEW.mode <> 'Local' OR coalesce(t.local_target_old, '') = ''))
        OR EXISTS (SELECT 1 FROM attempts a WHERE a.tx_id = t.id AND a.kind <> 'prepare')));
END;

CREATE TRIGGER trg_batches_plan_frozen
BEFORE UPDATE ON batches
WHEN NEW.id IS NOT OLD.id OR (OLD.state <> 'Preparing' AND (
       NEW.mode IS NOT OLD.mode OR NEW.members_total IS NOT OLD.members_total
       OR NEW.members_ready IS NOT OLD.members_ready OR NEW.barrier_tx IS NOT OLD.barrier_tx
       OR NEW.gate_created_at IS NOT OLD.gate_created_at OR NEW.gate_boot_id IS NOT OLD.gate_boot_id))
  OR ((NEW.commit_boot_id IS NOT OLD.commit_boot_id OR NEW.commit_confirmed_at IS NOT OLD.commit_confirmed_at)
      AND NOT (OLD.state = 'ReadyToCommit' AND NEW.state = 'Committing'))
  OR ((NEW.barrier_tx IS NOT OLD.barrier_tx OR NEW.gate_created_at IS NOT OLD.gate_created_at
       OR NEW.gate_boot_id IS NOT OLD.gate_boot_id)
      AND NOT (OLD.state = 'Preparing' AND NEW.state = 'ReadyToCommit'))
BEGIN SELECT RAISE(ABORT, 'batches: plan and gate evidence are frozen'); END;

CREATE TRIGGER trg_batches_confirm_current_boot
BEFORE UPDATE OF state ON batches
WHEN OLD.state = 'ReadyToCommit' AND NEW.state = 'Committing' AND (
  NEW.commit_boot_id IS NOT (SELECT value FROM meta WHERE key = 'boot_id')
  OR NEW.commit_boot_id IS NOT OLD.gate_boot_id
  OR EXISTS (SELECT 1 FROM batch_members m JOIN transactions t ON t.id = m.tx_id
             WHERE m.batch_id = NEW.id AND (m.member_state <> 'Prepared' OR t.phase <> 'EffectReady')))
BEGIN SELECT RAISE(ABORT, 'batches: confirmation only in the boot that froze the plan'); END;

CREATE TRIGGER trg_batches_finish
BEFORE UPDATE OF state ON batches WHEN NEW.state <> OLD.state AND NEW.state IN ('Closed', 'NeedsReview')
  AND EXISTS (SELECT 1 FROM batch_members m WHERE m.batch_id = NEW.id AND
    (m.settled_at IS NULL OR (OLD.state = 'Committing' AND m.continue_allowed = 0)))
BEGIN SELECT RAISE(ABORT, 'batches: settle all members and stop before partial close'); END;

CREATE TRIGGER trg_batch_members_initial
BEFORE INSERT ON batch_members
WHEN NOT EXISTS (SELECT 1 FROM batches WHERE id = NEW.batch_id AND state = 'Preparing')
  OR NEW.member_state NOT IN ('NotStarted', 'Prepared')
  OR NOT EXISTS (SELECT 1 FROM transactions WHERE id = NEW.tx_id AND batch_id = NEW.batch_id
                 AND project_id IS NEW.project_id AND repo_key = NEW.repo_key)
BEGIN SELECT RAISE(ABORT, 'batch_members: require preparing batch and matching member transaction'); END;

CREATE TRIGGER trg_batch_members_identity_frozen
BEFORE UPDATE ON batch_members
WHEN NEW.batch_id IS NOT OLD.batch_id OR NEW.seq IS NOT OLD.seq OR NEW.tx_id IS NOT OLD.tx_id
  OR NEW.project_id IS NOT OLD.project_id OR NEW.project_name IS NOT OLD.project_name OR NEW.repo_key IS NOT OLD.repo_key
  OR ((NEW.result_oid IS NOT OLD.result_oid OR NEW.prepared_at IS NOT OLD.prepared_at)
      AND EXISTS (SELECT 1 FROM batches WHERE id = OLD.batch_id AND state <> 'Preparing'))
  OR (OLD.settled_at IS NOT NULL AND (NEW.settled_at IS NOT OLD.settled_at OR NEW.member_state IS NOT OLD.member_state
       OR NEW.continue_allowed IS NOT OLD.continue_allowed OR NEW.no_write_evidence_json IS NOT OLD.no_write_evidence_json))
  OR (OLD.member_state = 'Prepared' AND NEW.member_state = 'NotStarted')
  OR (NEW.member_state = 'Prepared' AND OLD.member_state <> 'Prepared'
      AND EXISTS (SELECT 1 FROM batches WHERE id = OLD.batch_id AND state <> 'Preparing'))
BEGIN SELECT RAISE(ABORT, 'batch_members: identity, frozen plan and settlement cannot be rewritten'); END;

CREATE TRIGGER trg_batch_members_no_delete_after_gate
BEFORE DELETE ON batch_members
WHEN EXISTS (SELECT 1 FROM batches WHERE id = OLD.batch_id AND state <> 'Preparing')
BEGIN SELECT RAISE(ABORT, 'batch_members: member set frozen after the gate'); END;

CREATE TRIGGER trg_transactions_identity_frozen
BEFORE UPDATE ON transactions
WHEN NEW.id IS NOT OLD.id OR NEW.kind IS NOT OLD.kind OR NEW.batch_id IS NOT OLD.batch_id
  OR NEW.project_id IS NOT OLD.project_id OR NEW.project_identity_generation IS NOT OLD.project_identity_generation
  OR NEW.repo_key IS NOT OLD.repo_key
  OR (NEW.attempt_no IS NOT OLD.attempt_no AND (OLD.phase <> 'EffectReady' OR NEW.phase <> 'EffectReady'
      OR NEW.attempt_no <> OLD.attempt_no + 1 OR EXISTS (SELECT 1 FROM attempts
        WHERE tx_id = OLD.id AND attempt_no = OLD.attempt_no AND kind <> 'prepare'
          AND NOT EXISTS (SELECT 1 FROM attempt_outcomes WHERE attempt_id = attempts.id AND is_final = 1))))
  OR (EXISTS (SELECT 1 FROM batches WHERE id = OLD.batch_id AND barrier_tx IS NOT NULL) AND (
      NEW.worktree_key IS NOT OLD.worktree_key OR NEW.baseline_kind IS NOT OLD.baseline_kind
      OR NEW.local_target_old IS NOT OLD.local_target_old OR NEW.remote_expected_old IS NOT OLD.remote_expected_old
      OR NEW.remote_endpoint_hash IS NOT OLD.remote_endpoint_hash OR NEW.remote_name IS NOT OLD.remote_name
      OR NEW.source_ref IS NOT OLD.source_ref OR NEW.target_ref IS NOT OLD.target_ref
      OR NEW.result_oid IS NOT OLD.result_oid OR NEW.result_ref IS NOT OLD.result_ref
      OR NEW.capabilities_id IS NOT OLD.capabilities_id))
BEGIN SELECT RAISE(ABORT, 'transactions: identity, attempt order and frozen batch plan are immutable'); END;

CREATE TRIGGER trg_transactions_initial_phase
BEFORE INSERT ON transactions WHEN NEW.phase <> 'Created' OR NEW.attempt_no <> 0
  OR NEW.remote_effect <> 'NotDispatched' OR NEW.local_outcome <> 'NotRequested'
BEGIN SELECT RAISE(ABORT, 'transactions: initial state must be Created'); END;

-- ---------------------------------------------------------------------------
-- 25. An effect needs a same-boot current intent and a dispatch admission.
-- ---------------------------------------------------------------------------
CREATE VIEW v_current_effect_attempt AS
SELECT a.id, a.tx_id, a.kind, a.boot_id, t.phase, t.batch_id
FROM attempts a
JOIN transactions t ON t.id = a.tx_id AND t.attempt_no = a.attempt_no
JOIN projects p ON p.id = t.project_id AND p.identity_generation = t.project_identity_generation
JOIN v_project_write_gate g ON g.project_id = p.id AND g.write_eligible = 1
JOIN meta b ON b.key = 'boot_id' AND b.value = a.boot_id
WHERE a.intent_committed_at IS NOT NULL
  AND a.project_id = t.project_id AND a.repo_key = t.repo_key AND a.repo_key = p.repo_key
  AND a.worktree_key IS t.worktree_key
  AND (a.worktree_key IS NULL OR EXISTS (SELECT 1 FROM worktrees w
       WHERE w.worktree_key = a.worktree_key AND w.repo_key = a.repo_key
         AND w.state IN ('observed', 'owned')))
  AND ((t.kind = 'merge' AND a.kind IN ('push', 'local_apply'))
       OR t.kind = a.kind AND a.kind IN ('delete_local', 'delete_remote'))
  AND t.remote_effect NOT IN ('AckRejected', 'Unknown')
  AND (a.kind <> 'push' OR t.remote_effect = 'NotDispatched')
  AND (t.batch_id IS NOT NULL OR t.kind <> 'merge' OR a.kind <> 'local_apply'
       OR (t.remote_effect = 'AckAccepted' OR (t.remote_effect = 'NotDispatched' AND t.baseline_kind = 'LocalBaseline')))
  AND (t.batch_id IS NULL OR EXISTS (SELECT 1 FROM v_batch_next_effect n
       WHERE n.batch_id = t.batch_id AND n.tx_id = t.id AND n.commit_boot_id = a.boot_id
         AND ((n.mode = 'Push' AND a.kind IN ('push', 'delete_remote'))
              OR (n.mode = 'Local' AND a.kind IN ('local_apply', 'delete_local')))));

CREATE TRIGGER trg_attempts_initial_launch
BEFORE INSERT ON attempts WHEN NEW.launch_state <> 'not_launched' OR NEW.launched_at IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'attempts: insert unlaunched; dispatch by guarded transition'); END;

CREATE TRIGGER trg_attempts_effect_intent_admission
AFTER INSERT ON attempts WHEN NEW.kind <> 'prepare'
BEGIN
  SELECT RAISE(ABORT, 'attempts: effect needs fresh current intent and authorized mode/order')
  WHERE NOT EXISTS (SELECT 1 FROM v_current_effect_attempt WHERE id = NEW.id AND phase = 'EffectReady')
    OR EXISTS (SELECT 1 FROM attempts a JOIN transactions t ON t.id = a.tx_id
      WHERE a.tx_id = NEW.tx_id AND a.id <> NEW.id AND a.kind <> 'prepare'
        AND (t.batch_id IS NOT NULL OR a.kind = NEW.kind));
END;

CREATE TRIGGER trg_transactions_intent_requires_durable_attempt
BEFORE UPDATE OF phase ON transactions WHEN OLD.phase <> NEW.phase AND NEW.phase = 'IntentCommitted'
 AND NOT EXISTS (SELECT 1 FROM v_current_effect_attempt v JOIN attempts a ON a.id = v.id
   WHERE v.tx_id = NEW.id AND a.launch_state = 'not_launched'
     AND NOT EXISTS (SELECT 1 FROM attempt_outcomes WHERE attempt_id = a.id))
BEGIN SELECT RAISE(ABORT, 'transactions: IntentCommitted requires the current durable effect attempt'); END;

CREATE TRIGGER trg_attempts_launch_admission
BEFORE UPDATE OF launch_state, launched_at ON attempts
BEGIN
  SELECT RAISE(ABORT, 'attempts: launch timestamp is immutable')
  WHERE OLD.launch_state <> 'not_launched' AND NEW.launched_at IS NOT OLD.launched_at;
  SELECT RAISE(ABORT, 'attempts: dispatch requires current intent, batch order and passing preflight')
  WHERE OLD.launch_state = 'not_launched' AND NEW.launch_state = 'launched' AND (
    NOT EXISTS (SELECT 1 FROM v_current_effect_attempt WHERE id = NEW.id AND phase = 'IntentCommitted')
    OR EXISTS (SELECT 1 FROM attempt_outcomes WHERE attempt_id = NEW.id)
    OR EXISTS (SELECT 1 FROM preflight_results WHERE attempt_id = NEW.id AND outcome <> 'pass')
    OR (SELECT count(*) FROM preflight_results WHERE attempt_id = NEW.id AND outcome = 'pass'
        AND check_code IN ('git_env','repo_identity','strict_clean','worktree_occupancy','capability')) <> 5
    OR (NEW.kind IN ('push','delete_remote') AND NOT EXISTS (SELECT 1 FROM preflight_results
        WHERE attempt_id = NEW.id AND check_code = 'endpoint_gate' AND outcome = 'pass')));
END;

CREATE TRIGGER trg_transactions_recording_evidence
BEFORE UPDATE OF phase ON transactions WHEN OLD.phase <> NEW.phase AND NEW.phase = 'Recording'
 AND NOT EXISTS (SELECT 1 FROM attempts a LEFT JOIN attempt_outcomes o ON o.attempt_id = a.id
   WHERE a.tx_id = NEW.id AND a.attempt_no = NEW.attempt_no AND a.kind <> 'prepare'
     AND a.intent_committed_at IS NOT NULL AND (a.launch_state = 'launched' OR o.is_final = 1))
BEGIN SELECT RAISE(ABORT, 'transactions: Recording needs launch or explicit durable-intent classification'); END;

CREATE TRIGGER trg_transactions_recording_exit_evidence
BEFORE UPDATE OF phase ON transactions WHEN OLD.phase = 'Recording' AND NEW.phase IN ('EffectReady', 'Cleaning')
 AND NOT EXISTS (SELECT 1 FROM attempts a JOIN attempt_outcomes o ON o.attempt_id = a.id
   WHERE a.tx_id = NEW.id AND a.attempt_no = NEW.attempt_no AND o.is_final = 1
     AND (NEW.phase <> 'EffectReady' OR (NEW.batch_id IS NULL AND o.remote_effect = 'AckAccepted')))
BEGIN SELECT RAISE(ABORT, 'transactions: record final evidence before cleanup or subsequent effect'); END;

-- ---------------------------------------------------------------------------
-- 26. Validate classification; observations cannot promote ACK or Unknown.
-- ---------------------------------------------------------------------------
CREATE TRIGGER trg_attempt_outcomes_evidence_insert
BEFORE INSERT ON attempt_outcomes
BEGIN
  SELECT RAISE(ABORT, 'attempt_outcomes: classification requires a durable effect intent')
  WHERE NOT EXISTS (SELECT 1 FROM attempts a JOIN transactions t ON t.id = a.tx_id
    WHERE a.id = NEW.attempt_id AND a.intent_committed_at IS NOT NULL AND a.kind <> 'prepare'
      AND t.phase IN ('IntentCommitted','Recording','NeedsReview') AND a.attempt_no = t.attempt_no
      AND (NEW.effect_evidence NOT IN ('local_applied','local_pending') OR a.kind IN ('local_apply','delete_local'))
      AND (NEW.effect_evidence <> 'local_applied' OR a.launch_state = 'launched')
      AND (NEW.effect_evidence <> 'dispatch_uncertain' OR a.kind IN ('push','delete_remote'))
      AND (NEW.effect_evidence NOT IN ('porcelain_accepted','porcelain_rejected') OR (
        a.kind IN ('push','delete_remote') AND a.launch_state = 'launched'
        AND EXISTS (SELECT 1 FROM remote_observations r WHERE r.attempt_id = a.id
          AND r.ref_name = t.target_ref AND r.endpoint_hash = t.remote_endpoint_hash
          AND r.porcelain_result = CASE NEW.effect_evidence WHEN 'porcelain_accepted' THEN 'accepted' ELSE 'rejected' END))));
END;

CREATE TRIGGER trg_attempt_outcomes_effect_immutable
BEFORE UPDATE OF effect_evidence, remote_effect, local_outcome ON attempt_outcomes
WHEN NEW.effect_evidence <> OLD.effect_evidence OR NEW.remote_effect <> OLD.remote_effect
  OR NEW.local_outcome <> OLD.local_outcome
BEGIN SELECT RAISE(ABORT, 'attempt_outcomes: classification is immutable; record observation separately'); END;

CREATE TRIGGER trg_attempt_outcomes_no_delete BEFORE DELETE ON attempt_outcomes
BEGIN SELECT RAISE(ABORT, 'attempt_outcomes: retain evidence'); END;

CREATE TRIGGER trg_transactions_no_effect_without_evidence
BEFORE UPDATE OF remote_effect, local_outcome ON transactions
BEGIN
  SELECT RAISE(ABORT, 'transactions: remote effect cannot change without matching final evidence')
  WHERE NEW.remote_effect <> OLD.remote_effect AND (OLD.remote_effect <> 'NotDispatched' OR NOT EXISTS (
    SELECT 1 FROM attempts a JOIN attempt_outcomes o ON o.attempt_id = a.id
    WHERE a.tx_id = OLD.id AND a.attempt_no = OLD.attempt_no AND o.is_final = 1 AND o.remote_effect = NEW.remote_effect));
  SELECT RAISE(ABORT, 'transactions: local application needs matching final evidence and no Unknown')
  WHERE (NEW.local_outcome = 'Applied' AND NEW.remote_effect IN ('Unknown','AckRejected'))
    OR (OLD.local_outcome = 'Applied' AND NEW.local_outcome <> 'Applied')
    OR (NEW.local_outcome = 'Applied' AND OLD.local_outcome <> 'Applied' AND NOT EXISTS (
      SELECT 1 FROM attempts a JOIN attempt_outcomes o ON o.attempt_id = a.id
      WHERE a.tx_id = OLD.id AND a.attempt_no = OLD.attempt_no AND o.is_final = 1 AND o.local_outcome = 'Applied'));
END;

CREATE TRIGGER trg_attempt_outcomes_project_final_insert
AFTER INSERT ON attempt_outcomes WHEN NEW.is_final = 1
BEGIN
  UPDATE transactions SET remote_effect = CASE NEW.remote_effect WHEN 'NotDispatched' THEN remote_effect ELSE NEW.remote_effect END,
    local_outcome = CASE NEW.local_outcome WHEN 'NotRequested' THEN local_outcome ELSE NEW.local_outcome END
  WHERE id = (SELECT tx_id FROM attempts WHERE id = NEW.attempt_id);
END;

CREATE TRIGGER trg_attempt_outcomes_project_final_update
AFTER UPDATE OF is_final ON attempt_outcomes WHEN OLD.is_final = 0 AND NEW.is_final = 1
BEGIN
  UPDATE transactions SET remote_effect = CASE NEW.remote_effect WHEN 'NotDispatched' THEN remote_effect ELSE NEW.remote_effect END,
    local_outcome = CASE NEW.local_outcome WHEN 'NotRequested' THEN local_outcome ELSE NEW.local_outcome END
  WHERE id = (SELECT tx_id FROM attempts WHERE id = NEW.attempt_id);
END;

-- ---------------------------------------------------------------------------
-- 27. Settlement is backed by a final outcome or explicit no-write evidence.
-- ---------------------------------------------------------------------------
CREATE TRIGGER trg_batch_members_settlement
BEFORE UPDATE OF member_state, settled_at, continue_allowed, no_write_evidence_json ON batch_members
WHEN NEW.member_state <> OLD.member_state AND NEW.settled_at IS NOT NULL
BEGIN
  SELECT RAISE(ABORT, 'batch_members: only the current member can authorize continuation')
  WHERE NEW.continue_allowed = 1 AND NOT EXISTS (
    SELECT 1 FROM v_batch_next_effect WHERE batch_id = NEW.batch_id AND tx_id = NEW.tx_id);

  SELECT RAISE(ABORT, 'batch_members: settlement requires final effect or qualified no-write evidence')
  WHERE NOT EXISTS (
    SELECT 1 FROM batches b JOIN transactions t ON t.id = NEW.tx_id
    JOIN attempts a ON a.tx_id = t.id AND a.attempt_no = t.attempt_no
    JOIN attempt_outcomes o ON o.attempt_id = a.id
    WHERE b.id = NEW.batch_id AND b.state IN ('Committing','Stopping','NeedsReview') AND o.is_final = 1
      AND NEW.no_write_evidence_json IS NULL
      AND ((b.mode = 'Push' AND a.kind IN ('push','delete_remote'))
        OR (b.mode = 'Local' AND a.kind IN ('local_apply','delete_local')))
      AND NEW.member_state = CASE o.effect_evidence
        WHEN 'porcelain_accepted' THEN 'Acked' WHEN 'porcelain_rejected' THEN 'Rejected'
        WHEN 'dispatch_uncertain' THEN 'Unknown' WHEN 'local_applied' THEN 'LocalApplied'
        WHEN 'local_pending' THEN 'LocalPending' ELSE 'Failed' END
      AND (NEW.continue_allowed = 0 OR (NEW.member_state IN ('Acked','LocalApplied')
        AND (t.cleanup_state = 'Clean' OR (NEW.member_state = 'Acked' AND t.kind = 'merge'
          AND t.cleanup_state = 'Retained' AND json_extract(NEW.detail_json, '$.retained_reason') = 'local_pending'))))
  ) AND NOT EXISTS (
    SELECT 1 FROM v_batch_next_effect n JOIN transactions t ON t.id = n.tx_id
    JOIN projects p ON p.id = t.project_id AND p.identity_generation = t.project_identity_generation
      AND p.repo_key = t.repo_key
    JOIN v_project_write_gate g ON g.project_id = p.id AND g.write_eligible = 1
    WHERE n.batch_id = NEW.batch_id AND n.tx_id = NEW.tx_id AND t.kind = 'merge'
      AND t.remote_effect = 'NotDispatched' AND t.local_outcome <> 'Applied'
      AND NOT EXISTS (SELECT 1 FROM attempts WHERE tx_id = t.id AND kind <> 'prepare')
      AND json_extract(NEW.no_write_evidence_json, '$.boot_id') = n.commit_boot_id
      AND json_extract(NEW.no_write_evidence_json, '$.ref_name') = t.target_ref
      AND json_extract(NEW.no_write_evidence_json, '$.qualified') = 1
      AND ((n.mode = 'Push' AND NEW.member_state = 'RemoteNoOp'
        AND t.result_oid = t.remote_expected_old
        AND json_extract(NEW.no_write_evidence_json, '$.endpoint_hash') = t.remote_endpoint_hash
        AND json_extract(NEW.no_write_evidence_json, '$.observed_oid') = t.result_oid
        AND (t.cleanup_state = 'Clean' OR (t.cleanup_state = 'Retained'
          AND json_extract(NEW.detail_json, '$.retained_reason') = 'local_pending')))
      OR (n.mode = 'Local' AND NEW.member_state = 'LocalAlreadyEqual'
        AND t.result_oid = t.local_target_old
        AND json_extract(NEW.no_write_evidence_json, '$.observed_oid') = t.result_oid
        AND t.cleanup_state = 'Clean')
      OR (n.mode = 'Local' AND NEW.member_state = 'LocalPending' AND t.cleanup_state = 'Retained'
        AND json_extract(NEW.no_write_evidence_json, '$.reason') IN ('no_exclusivity','checked_out_clean')))
  ) AND NOT (NEW.member_state IN ('Cancelled','Failed','LocalPending') AND NEW.continue_allowed = 0
    AND NEW.no_write_evidence_json IS NULL AND NOT EXISTS (
    SELECT 1 FROM attempts WHERE tx_id = NEW.tx_id AND kind <> 'prepare') AND EXISTS (
      SELECT 1 FROM batches WHERE id = NEW.batch_id AND state IN ('Preparing','Stopping','NeedsReview')
        AND (NEW.member_state <> 'LocalPending' OR mode = 'Local')));
END;

CREATE TRIGGER trg_batch_members_project_no_write_observation
AFTER UPDATE OF member_state ON batch_members WHEN NEW.member_state <> OLD.member_state
  AND NEW.no_write_evidence_json IS NOT NULL
BEGIN
  UPDATE transactions SET
    remote_observation = CASE NEW.member_state WHEN 'RemoteNoOp' THEN 'EqualDesired' ELSE remote_observation END,
    local_outcome = CASE NEW.member_state WHEN 'LocalPending' THEN 'Pending' ELSE local_outcome END
  WHERE id = NEW.tx_id;
END;

-- ---------------------------------------------------------------------------
-- 28. Triggers: request_log is ack-once; a completed request is immutable.
-- ---------------------------------------------------------------------------
CREATE TRIGGER trg_request_log_payload_immutable
BEFORE UPDATE OF request_id, kind, payload_sha256, created_at ON request_log
WHEN NEW.request_id IS NOT OLD.request_id
  OR NEW.kind IS NOT OLD.kind
  OR NEW.payload_sha256 IS NOT OLD.payload_sha256
  OR NEW.created_at IS NOT OLD.created_at
BEGIN
  SELECT RAISE(ABORT, 'request_log: request identity and payload are immutable');
END;

CREATE TRIGGER trg_request_log_no_replay_mutation
BEFORE UPDATE ON request_log
WHEN OLD.completed_at IS NOT NULL
 AND (NEW.request_id IS NOT OLD.request_id
   OR NEW.kind IS NOT OLD.kind
   OR NEW.payload_sha256 IS NOT OLD.payload_sha256
   OR NEW.result_json IS NOT OLD.result_json
   OR NEW.created_at IS NOT OLD.created_at
   OR NEW.completed_at IS NOT OLD.completed_at)
BEGIN
  SELECT RAISE(ABORT, 'request_log: completed request is immutable');
END;

-- ---------------------------------------------------------------------------
-- 29. Triggers: generation identity, archival, and scan admission.
-- ---------------------------------------------------------------------------
CREATE TRIGGER trg_projects_archive_invalidate
AFTER UPDATE OF archived_at ON projects WHEN NEW.archived_at IS NOT OLD.archived_at
BEGIN
  UPDATE projects SET valid_status = 0 WHERE id = NEW.id;
  UPDATE repo_reconciliation SET state = 'blocked'
  WHERE repo_key = NEW.repo_key AND boot_id = (SELECT value FROM meta WHERE key = 'boot_id');
END;

CREATE TRIGGER trg_scan_runs_current_generation
BEFORE INSERT ON scan_runs
WHEN NEW.outcome <> 'running' OR NOT EXISTS (
  SELECT 1 FROM roots WHERE id = NEW.root_id AND last_scan_generation = NEW.generation)
BEGIN SELECT RAISE(ABORT, 'scan_runs: allocate current root generation first'); END;

CREATE TRIGGER trg_scan_runs_transition
BEFORE UPDATE ON scan_runs
WHEN NEW.id IS NOT OLD.id OR NEW.root_id IS NOT OLD.root_id OR NEW.generation IS NOT OLD.generation
  OR OLD.outcome <> 'running'
  OR (NEW.outcome = 'completed' AND NOT EXISTS (SELECT 1 FROM roots WHERE id = NEW.root_id
                                               AND last_scan_generation = NEW.generation))
BEGIN SELECT RAISE(ABORT, 'scan_runs: completed requires current generation; terminal rows are immutable'); END;

CREATE TRIGGER trg_request_log_completed_no_delete
BEFORE DELETE ON request_log WHEN OLD.completed_at IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'request_log: completed request is retained'); END;

CREATE TRIGGER trg_db_generations_identity_immutable
BEFORE UPDATE ON db_generations
WHEN NEW.generation IS NOT OLD.generation
  OR NEW.kind IS NOT OLD.kind
  OR NEW.parent_generation IS NOT OLD.parent_generation
  OR NEW.app_version IS NOT OLD.app_version
  OR NEW.schema_version IS NOT OLD.schema_version
  OR NEW.created_at IS NOT OLD.created_at
BEGIN
  SELECT RAISE(ABORT, 'db_generations: generation identity is immutable');
END;

-- ---------------------------------------------------------------------------
-- 30. Schema version
-- ---------------------------------------------------------------------------
PRAGMA user_version = 1;

COMMIT;
