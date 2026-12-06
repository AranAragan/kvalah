CREATE TABLE IF NOT EXISTS kvalah_coordinator_heartbeat_v1 (
  device_id TEXT PRIMARY KEY REFERENCES devices(id),
  session_id TEXT NOT NULL,
  signed_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS kvalah_coordinator_plan_v1 (
  experiment_id TEXT NOT NULL REFERENCES experiments(id),
  idx INTEGER NOT NULL,
  attempt INTEGER NOT NULL,
  digest TEXT NOT NULL,
  plan TEXT NOT NULL,
  PRIMARY KEY(experiment_id,idx,attempt)
);
CREATE TABLE IF NOT EXISTS kvalah_coordinator_cursor_v1 (
  experiment_id TEXT PRIMARY KEY REFERENCES experiments(id),
  cursor_epoch INTEGER NOT NULL,
  cursor_index INTEGER NOT NULL,
  finish_after_round INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS kvalah_coordinator_task_session_v1 (
  task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),
  session_id TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS kvalah_coordinator_task_owner_v1 ON tasks(device_id,state,lease_expires_at);
CREATE INDEX IF NOT EXISTS kvalah_coordinator_active_experiment_v1 ON experiments(state,created_at,id);
CREATE TABLE IF NOT EXISTS kvalah_storage_replicas_v1 (
  artifact TEXT NOT NULL REFERENCES artifacts(sha256),
  layout_digest TEXT NOT NULL,
  layout TEXT NOT NULL,
  PRIMARY KEY(artifact,layout_digest)
);
CREATE TABLE IF NOT EXISTS kvalah_storage_jobs_v1 (
  id TEXT PRIMARY KEY,
  device_id TEXT NOT NULL REFERENCES devices(id),
  artifact TEXT NOT NULL,
  layout_digest TEXT NOT NULL,
  binding TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('pending','active','cancelled','expired','completed')),
  deadline INTEGER NOT NULL,
  first_lease INTEGER NOT NULL DEFAULT 0,
  lease_expires INTEGER NOT NULL DEFAULT 0,
  grant_ms INTEGER NOT NULL,
  lease_ms INTEGER NOT NULL,
  session_id TEXT,
  generation INTEGER NOT NULL DEFAULT 0,
  sequence INTEGER NOT NULL DEFAULT 0,
  finished_at INTEGER,
  FOREIGN KEY(artifact,layout_digest) REFERENCES kvalah_storage_replicas_v1(artifact,layout_digest)
);
CREATE UNIQUE INDEX IF NOT EXISTS kvalah_storage_active_owner_v2
  ON kvalah_storage_jobs_v1(device_id) WHERE state='active';
CREATE INDEX IF NOT EXISTS kvalah_storage_queue_v2
  ON kvalah_storage_jobs_v1(device_id,state);
DROP INDEX IF EXISTS kvalah_storage_live_owner_v1;
