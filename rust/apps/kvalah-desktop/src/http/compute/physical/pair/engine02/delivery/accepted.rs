use super::*;
use kvalah_coordinator::paired::engine01::adam::BYTES;
use kvalah_coordinator::paired::engine01::sync_continue::{self, AcceptedCheckpoint};

const FORMAT: &str = "kvalah.en.accepted-a0/1";
const MAX_ACCEPTED: u64 = 2 * FRAME as u64;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: String,
    accepted_at: u64,
    seal: Signed,
}

fn entry(cohort: &str) -> io::Result<String> {
    check(hex(cohort, 64))?;
    Ok(format!("engine-accepted-{cohort}.json"))
}

impl Record {
    fn verify(&self, signer: &str, cohort: &str) -> io::Result<AcceptedCheckpoint> {
        check(self.format == FORMAT && self.accepted_at > 0)?;
        let manifest: Value = self.seal.verify(signer, false)?;
        let parent = manifest["parent"].as_str().ok_or_else(invalid)?;
        sync_continue::require_first_parent(parent)?;
        let child = manifest["child"].as_str().ok_or_else(invalid)?;
        let bytes = STANDARD
            .decode(manifest["weights"].as_str().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let (values, tail) = bytes.as_chunks::<4>();
        check(
            manifest["version"] == sync_continue::FIRST
                && manifest["cohort"] == cohort
                && manifest["generation"].as_u64().is_some_and(|id| id > 0)
                && manifest["dtype"] == "f32le"
                && manifest["shape"] == json!([4, 896, 8])
                && bytes.len() == BYTES
                && tail.is_empty()
                && values.iter().all(|&v| f32::from_le_bytes(v).is_finite())
                && child != parent
                && child == lab::digest(&bytes),
        )?;
        let roles = manifest["roles"].as_array().ok_or_else(invalid)?;
        check(roles.len() == 3)?;
        let mut participants = Vec::with_capacity(3);
        for (slot, role) in roles.iter().enumerate() {
            let member = role["member"].as_str().ok_or_else(invalid)?;
            check(
                role["slot"] == slot
                    && hex(member, 64)
                    && member != signer
                    && !participants.iter().any(|previous| previous == member),
            )?;
            participants.push(member.to_owned());
        }
        Ok(AcceptedCheckpoint {
            round: 1,
            checkpoint: lab::digest(&encode(&self.seal)?),
            cohort: cohort.to_owned(),
            child: child.to_owned(),
            participants: participants.try_into().map_err(|_| invalid())?,
            accepted_at: self.accepted_at,
            // The aggregate checkpoint has no accepted participant-local Adam state.
            moments: Vec::new(),
        })
    }
}

pub(in super::super) fn read(
    host: &Directory,
    signer: &str,
    cohort: &str,
) -> io::Result<AcceptedCheckpoint> {
    let record = host
        .read(&entry(cohort)?, MAX_ACCEPTED)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("Coordinator-accepted A0 checkpoint is absent"))?;
    serde_json::from_slice::<Record>(&record)?.verify(signer, cohort)
}

/// The one producer is the Coordinator's live A0 reduction, after independently
/// validating every part and reopening the Coordinator-signed seal.
pub(super) fn publish(host: &Directory, signer: &str, cohort: &str, raw: &[u8]) -> io::Result<()> {
    let record = Record {
        format: FORMAT.into(),
        accepted_at: now()?,
        seal: serde_json::from_slice(raw)?,
    };
    let new = record.verify(signer, cohort)?;
    check(new.checkpoint == lab::digest(raw))?;
    let key = entry(cohort)?;
    let lock = host
        .lock_file("engine-checkpoint.lock")
        .map_err(io::Error::other)?;
    lock.try_lock().map_err(io::Error::other)?;
    if host
        .read(&key, MAX_ACCEPTED)
        .map_err(io::Error::other)?
        .is_some()
    {
        return check(read(host, signer, cohort)?.checkpoint == new.checkpoint);
    }
    host.create(&key, &encode(&record)?)
        .map_err(io::Error::other)
}
