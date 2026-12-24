//! Independently pinned milestones from the native ownership supervisor.
use kvalah_protocol::hash::sha256;
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use std::io;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Anchors {
    pub(super) terminal_sha256: String,
    pub(super) quiescent_sha256: Option<String>,
    pub(super) settled_sha256: Option<String>,
    pub(super) release_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Milestone {
    schema: u8,
    stage: String,
    generation: String,
    request_sha256: String,
    root_pid: u32,
    owner_generation: Option<u64>,
    exit_success: Option<bool>,
    qpc_ns: String,
}

#[derive(Serialize)]
pub(super) struct Observation {
    pub(super) root_pid: u32,
    pub(super) exit_success: bool,
    terminal_qpc_ns: String,
    pub(super) quiescent_qpc_ns: Option<String>,
    owner_generation: Option<u64>,
    settled_qpc_ns: Option<String>,
    release_qpc_ns: Option<String>,
}

impl Observation {
    pub(super) fn terminal_and_drain(&self) -> Option<(u64, u64)> {
        Some((
            self.terminal_qpc_ns.parse().ok()?,
            self.quiescent_qpc_ns.as_deref()?.parse().ok()?,
        ))
    }

    pub(super) fn release(&self) -> Option<(u64, u64, u64)> {
        Some((
            self.owner_generation?,
            self.terminal_qpc_ns.parse().ok()?,
            self.release_qpc_ns.as_deref()?.parse().ok()?,
        ))
    }
}

pub(super) fn review(
    capture: &Directory,
    generation: &str,
    request_sha256: &str,
    anchors: &Anchors,
) -> io::Result<Observation> {
    let invalid = |reason| io::Error::new(io::ErrorKind::InvalidData, reason);
    let order = [
        ("terminal", Some(anchors.terminal_sha256.as_str())),
        ("quiescent", anchors.quiescent_sha256.as_deref()),
        ("settled", anchors.settled_sha256.as_deref()),
        ("release", anchors.release_sha256.as_deref()),
    ];
    let count = order.iter().take_while(|(_, pin)| pin.is_some()).count();
    if order[count..].iter().any(|(_, pin)| pin.is_some()) {
        return Err(invalid("native owner milestones omit a preceding stage"));
    }

    let mut root_pid = None;
    let mut owner_generation = None;
    let mut exit_success = None;
    let mut previous = 0;
    let mut timestamps = [const { None }; 4];
    for (index, (name, pin)) in order.into_iter().take(count).enumerate() {
        let raw = capture
            .read(&format!("owner-{name}.json"), 8192)
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid("anchored native owner milestone is missing"))?;
        if pin.is_none_or(|expected| sha256(&raw).to_string() != expected) {
            return Err(invalid(
                "native owner milestone differs from its external anchor",
            ));
        }
        let stage: Milestone = serde_json::from_slice(&raw)?;
        let observed = stage
            .qpc_ns
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0 && value.to_string() == stage.qpc_ns)
            .ok_or_else(|| invalid("native owner milestone has an invalid QPC timestamp"))?;
        if stage.schema != 1
            || stage.stage != name
            || stage.generation != generation
            || stage.request_sha256 != request_sha256
            || stage.root_pid == 0
            || root_pid.is_some_and(|pid| pid != stage.root_pid)
            || observed < previous
            || stage.exit_success.is_some() != (index == 0)
            || stage.owner_generation.is_some_and(|value| value == 0)
            || stage.owner_generation.is_some() != (index >= 2)
            || owner_generation.is_some_and(|owner| stage.owner_generation != Some(owner))
        {
            return Err(invalid(
                "native owner milestone scope or ordering disagrees",
            ));
        }
        root_pid = Some(stage.root_pid);
        owner_generation = stage.owner_generation;
        exit_success = exit_success.or(stage.exit_success);
        previous = observed;
        timestamps[index] = Some(stage.qpc_ns);
    }
    let [terminal, quiescent, settled, release] = timestamps;
    Ok(Observation {
        root_pid: root_pid.ok_or_else(|| invalid("native terminal owner is missing"))?,
        exit_success: exit_success.ok_or_else(|| invalid("native owner terminal is missing"))?,
        terminal_qpc_ns: terminal
            .ok_or_else(|| invalid("native owner terminal time is missing"))?,
        quiescent_qpc_ns: quiescent,
        owner_generation,
        settled_qpc_ns: settled,
        release_qpc_ns: release,
    })
}
