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
