//! Signed evidence from the existing authority, without opening a session or claiming work.
use super::*;
use crate::enrollment::Device;
use kvalah_core::{DeviceId, Sha256Digest};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    challenge: Sha256Digest,
    plan: Sha256Digest,
}

fn present(db: &Connection, sql: &str, device: &str) -> Result<bool> {
    db.query_row(sql, [device], |r| r.get(0)).map_err(sql_error)
}

fn table(db: &Connection, name: &str) -> Result<bool> {
    present(
        db,
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
        name,
    )
}

impl Coordinator {
    pub(crate) async fn profile_boundary(&self, device: DeviceId, input: Value) -> Result<Value> {
        let input: Request = serde_json::from_value(input)
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid profile boundary request"))?;
        let identity = self.identity.clone();
        let now = self.now();
        self.store
            .transaction_with_context(Store::Coordinator, Store::Fusion, move |coord, fusion| {
                let row = Device::get(coord, &device, false)?;
                let id = device.as_str();
                let mut blocked = Vec::new();
                if present(coord, "SELECT EXISTS(SELECT 1 FROM tasks WHERE device_id=? AND state IN ('leased','submitted'))", id)? {
                    blocked.push("legacy_lease");
                }
                if present(coord, "SELECT EXISTS(SELECT 1 FROM updates u LEFT JOIN tasks t ON t.task_id=u.task_id
                           LEFT JOIN assignments a ON a.id=t.assignment_id
                           LEFT JOIN rounds r ON r.experiment_id=a.experiment_id AND r.idx=a.round_idx AND r.attempt=a.round_attempt
                           WHERE u.device_id=? AND (u.state IN ('declared','uploaded') OR
                           (u.state='accepted' AND (r.state IS NULL OR r.state NOT IN ('COMMITTED','FAILED','CANCELLED')))))", id)? {
                    blocked.push("legacy_update");
                }
                if present(coord, "SELECT EXISTS(SELECT 1 FROM kvalah_storage_jobs_v1 WHERE device_id=?
                           AND (state='active' OR (state='pending' AND first_lease>0)))", id)? {
                    blocked.push("storage_lease");
                }
                if table(fusion, "leases")? && present(fusion, "SELECT EXISTS(SELECT 1 FROM leases
                           WHERE device=? AND state IN ('leased','accepted'))", id)? {
                    blocked.push("fusion_lease");
                }
                if table(fusion, "fusion_evaluation_leases_v1")? && present(fusion,
                    "SELECT EXISTS(SELECT 1 FROM fusion_evaluation_leases_v1 WHERE device=? AND status='LEASED')", id)? {
                    blocked.push("evaluation_lease");
                }
                if table(fusion, "kvalah_rust_fusion_grants_v1")? && present(fusion,
                    "SELECT EXISTS(SELECT 1 FROM kvalah_rust_fusion_grants_v1 WHERE device=?)", id)? {
                    blocked.push("legacy_fusion_grant");
                }
                let public = PublicIdentity::from_spki_b64(&row.key)?;
                let record = json!({
                    "format":"kvalah-compute-profile-boundary/1",
                    "device":device, "key_digest":public.digest(),
                    "project":identity.project, "coordinator_key":identity.public,
                    "challenge":input.challenge, "plan":input.plan, "observed_at":now,
                    "blocked":blocked
                });
                Ok(json!({"signature":identity.sign(&record)?, "record":record}))
            })?
            .resolve().await
    }
}
