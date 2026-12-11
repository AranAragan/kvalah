CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY,value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS experts(id TEXT PRIMARY KEY,spec TEXT NOT NULL,status TEXT NOT NULL,version INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS checkpoints(expert TEXT NOT NULL REFERENCES experts(id),version INTEGER NOT NULL,hash TEXT NOT NULL,
      frozen TEXT NOT NULL,parent TEXT,metrics TEXT,created INTEGER NOT NULL,PRIMARY KEY(expert,version));
    CREATE TABLE IF NOT EXISTS expert_validation(expert TEXT NOT NULL,version INTEGER NOT NULL,metrics TEXT NOT NULL,passed INTEGER NOT NULL,
      PRIMARY KEY(expert,version),FOREIGN KEY(expert,version) REFERENCES checkpoints(expert,version));
    CREATE TABLE IF NOT EXISTS fusion_accepted_progress_v1 (expert TEXT NOT NULL,version INTEGER NOT NULL,epoch INTEGER NOT NULL,cursor INTEGER NOT NULL,
      PRIMARY KEY(expert,version),FOREIGN KEY(expert,version) REFERENCES checkpoints(expert,version));
    CREATE TABLE IF NOT EXISTS expert_branches_v1 (expert TEXT PRIMARY KEY REFERENCES experts(id),origin TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS expert_measurements_v1 (id TEXT PRIMARY KEY,expert TEXT NOT NULL,version INTEGER NOT NULL,measurement TEXT NOT NULL,
      created INTEGER NOT NULL,FOREIGN KEY(expert,version) REFERENCES checkpoints(expert,version));
    CREATE TABLE IF NOT EXISTS fusion_expert_test_measurements_v1 (id TEXT PRIMARY KEY,expert TEXT NOT NULL,version INTEGER NOT NULL,evidence TEXT NOT NULL,
      created INTEGER NOT NULL,FOREIGN KEY(expert,version) REFERENCES checkpoints(expert,version));
    CREATE TABLE IF NOT EXISTS expert_events(id INTEGER PRIMARY KEY,expert TEXT NOT NULL, status TEXT NOT NULL,created INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS compositions(hash TEXT PRIMARY KEY,envelope TEXT NOT NULL,status TEXT NOT NULL,parent TEXT,created INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS assessments(hash TEXT PRIMARY KEY REFERENCES compositions(hash),metrics TEXT NOT NULL,passed INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS weight_files(hash TEXT PRIMARY KEY,bytes INTEGER NOT NULL,layout TEXT NOT NULL);
