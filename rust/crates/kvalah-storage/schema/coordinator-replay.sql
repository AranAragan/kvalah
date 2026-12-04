-- Additive guards for the legacy nonces relation. Node uses direct INSERT and
-- DELETE statements. The guards preserve the clock floor across backend rollback.
CREATE INDEX IF NOT EXISTS kvalah_replay_expiry_v1 ON nonces(expires_at);
INSERT OR IGNORE INTO meta SELECT 'kvalah.rust.replay.floor', CAST(max(0,coalesce(max(expires_at),0)-241000) AS TEXT) FROM nonces;
INSERT OR IGNORE INTO meta SELECT 'kvalah.rust.replay.count', CAST(count(*) AS TEXT) FROM nonces;
CREATE TRIGGER IF NOT EXISTS kvalah_replay_claim_guard_v1 BEFORE INSERT ON nonces BEGIN
  SELECT CASE WHEN NEW.expires_at-241000 < CAST((SELECT value FROM meta WHERE key='kvalah.rust.replay.floor') AS INTEGER)
    THEN RAISE(ABORT,'replay clock floor')
    WHEN CAST((SELECT value FROM meta WHERE key='kvalah.rust.replay.count') AS INTEGER)>=262144
    THEN RAISE(ABORT,'replay store full') END;
END;
CREATE TRIGGER IF NOT EXISTS kvalah_replay_inserted_v1 AFTER INSERT ON nonces BEGIN
  UPDATE meta SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT) WHERE key='kvalah.rust.replay.count';
  UPDATE meta SET value=CAST(max(CAST(value AS INTEGER),NEW.expires_at-241000) AS TEXT) WHERE key='kvalah.rust.replay.floor';
END;
CREATE TRIGGER IF NOT EXISTS kvalah_replay_expired_v1 AFTER DELETE ON nonces BEGIN
  UPDATE meta SET value=CAST(CAST(value AS INTEGER)-1 AS TEXT) WHERE key='kvalah.rust.replay.count';
  UPDATE meta SET value=CAST(max(CAST(value AS INTEGER),OLD.expires_at+1) AS TEXT) WHERE key='kvalah.rust.replay.floor';
END;
