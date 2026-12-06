CREATE TABLE IF NOT EXISTS fusion_assignment_controls_v1 (
    id TEXT PRIMARY KEY, device TEXT NOT NULL, kind TEXT NOT NULL, state TEXT NOT NULL, revision INTEGER NOT NULL,
    hold_until INTEGER, reason TEXT, changed_at INTEGER NOT NULL
  );
