CREATE TABLE IF NOT EXISTS fusion_step_telemetry_v1 (assignment TEXT NOT NULL,step INTEGER NOT NULL,record TEXT NOT NULL,PRIMARY KEY(assignment,step));
    CREATE TABLE IF NOT EXISTS fusion_training_receipts_v1 (assignment TEXT PRIMARY KEY,sha256 TEXT NOT NULL,envelope TEXT NOT NULL,public_key TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS fusion_training_calibration_signatures_v1 (id TEXT PRIMARY KEY,envelope TEXT NOT NULL,public_key TEXT NOT NULL);
