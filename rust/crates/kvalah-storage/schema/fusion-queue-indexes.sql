DROP INDEX IF EXISTS active_lease_by_slot;
      DROP INDEX IF EXISTS active_run_by_expert;
      CREATE UNIQUE INDEX IF NOT EXISTS fusion_lease_by_round_slot ON leases(run,round,slot) WHERE state IN ('leased','accepted','committed');
      CREATE UNIQUE INDEX active_run_by_expert ON runs(expert) WHERE status IN ('RUNNING','PAUSED','AGGREGATING','EVALUATING','PAUSED_EVALUATION');
