CREATE TABLE IF NOT EXISTS runs (id TEXT PRIMARY KEY, expert TEXT NOT NULL, config TEXT NOT NULL, status TEXT NOT NULL, created INTEGER NOT NULL,
      checkpoint TEXT, failure TEXT);
    CREATE TABLE IF NOT EXISTS leases (id TEXT PRIMARY KEY, run TEXT NOT NULL REFERENCES runs(id), slot INTEGER NOT NULL, device TEXT NOT NULL,
      expiry INTEGER NOT NULL, state TEXT NOT NULL, manifest TEXT NOT NULL, progress TEXT, result TEXT, round INTEGER NOT NULL DEFAULT 1);
    CREATE UNIQUE INDEX IF NOT EXISTS active_lease_by_device ON leases(device) WHERE state='leased';
    CREATE TABLE IF NOT EXISTS train_positions (expert TEXT PRIMARY KEY REFERENCES experts(id), epoch INTEGER NOT NULL, cursor INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS fusion_accepted_progress_v1 (expert TEXT NOT NULL,version INTEGER NOT NULL,epoch INTEGER NOT NULL,cursor INTEGER NOT NULL,
      PRIMARY KEY(expert,version),FOREIGN KEY(expert,version) REFERENCES checkpoints(expert,version));
    CREATE TABLE IF NOT EXISTS fusion_decisions (run TEXT NOT NULL, round INTEGER NOT NULL, device TEXT NOT NULL,
      code TEXT NOT NULL, at INTEGER NOT NULL, detail TEXT NOT NULL, PRIMARY KEY(run,round,device));
    CREATE TABLE IF NOT EXISTS fusion_memory_profiles (key TEXT PRIMARY KEY, device TEXT NOT NULL, at INTEGER NOT NULL, peak INTEGER NOT NULL, profile TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS fusion_memory_calibrations_v1 (id TEXT PRIMARY KEY, profile_key TEXT NOT NULL, device TEXT NOT NULL,
      expires INTEGER NOT NULL, record TEXT NOT NULL, trusted_at INTEGER);
    CREATE TABLE IF NOT EXISTS fusion_round_contracts_v1 (id TEXT PRIMARY KEY, run TEXT NOT NULL REFERENCES runs(id),
      sha256 TEXT NOT NULL, expires INTEGER NOT NULL, record TEXT NOT NULL);
