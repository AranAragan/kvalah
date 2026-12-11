CREATE TABLE IF NOT EXISTS fusion_evaluation_runs_v1 (
      id TEXT PRIMARY KEY, device TEXT NOT NULL, config TEXT NOT NULL, status TEXT NOT NULL,
      created INTEGER NOT NULL, assignment TEXT, updated INTEGER NOT NULL, reason TEXT, result TEXT
    );
    CREATE INDEX IF NOT EXISTS fusion_evaluation_runs_by_device_v1 ON fusion_evaluation_runs_v1(device,status,created);
    CREATE TABLE IF NOT EXISTS fusion_evaluation_leases_v1 (
      id TEXT PRIMARY KEY, run TEXT NOT NULL REFERENCES fusion_evaluation_runs_v1(id), device TEXT NOT NULL,
      session TEXT NOT NULL, status TEXT NOT NULL, expiry INTEGER NOT NULL, deadline INTEGER NOT NULL,
      envelope TEXT NOT NULL, progress TEXT, receipt_sha256 TEXT, receipt TEXT
    );
    CREATE UNIQUE INDEX IF NOT EXISTS fusion_evaluation_one_lease_v1 ON fusion_evaluation_leases_v1(device) WHERE status='LEASED';
    CREATE INDEX IF NOT EXISTS fusion_evaluation_leases_by_run_v1 ON fusion_evaluation_leases_v1(run);
    CREATE TABLE IF NOT EXISTS fusion_evaluation_calibrations_v1 (
      id TEXT PRIMARY KEY, profile_key TEXT NOT NULL, device TEXT NOT NULL, envelope TEXT NOT NULL, created INTEGER NOT NULL,
      trusted_at INTEGER, assignment TEXT NOT NULL REFERENCES fusion_evaluation_leases_v1(id)
    );
    CREATE INDEX IF NOT EXISTS fusion_evaluation_calibration_profile_v1 ON fusion_evaluation_calibrations_v1(profile_key,created);
    CREATE TABLE IF NOT EXISTS fusion_remote_test_results_v1 (
      run TEXT PRIMARY KEY REFERENCES fusion_evaluation_runs_v1(id), result TEXT NOT NULL
    );
