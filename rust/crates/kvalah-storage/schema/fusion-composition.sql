CREATE TABLE IF NOT EXISTS fusion_composition_runs (
    id TEXT PRIMARY KEY,spec TEXT NOT NULL, spec_hash TEXT NOT NULL,state TEXT NOT NULL,created INTEGER NOT NULL,candidate TEXT);
    CREATE TABLE IF NOT EXISTS fusion_composition_stages (
    run TEXT NOT NULL REFERENCES fusion_composition_runs(id),ordinal INTEGER NOT NULL,stage TEXT NOT NULL,state TEXT NOT NULL,
    result TEXT,failure TEXT,PRIMARY KEY(run,ordinal));
