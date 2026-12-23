use kvalah_protocol::hash::sha256;
use serde::Deserialize;
use serde_json::json;
use std::{
    env,
    fs::File,
    io::{self, Read},
    path::Path,
};

#[derive(Deserialize)]
struct Matrix {
    source: String,
    platform: String,
    arch: String,
    status: String,
    drained: Drain,
}

#[derive(Deserialize)]
struct Drain {
    engine: String,
    label: String,
    status: String,
    #[serde(rename = "ackMs")]
    ack_ms: f64,
    rust: Recovery,
    result: Round,
}

#[derive(Deserialize)]
struct Round {
    round: String,
    executor: String,
    checkpoint_sha256: String,
}

#[derive(Deserialize)]
struct Recovery {
    payload_sha256: String,
    versions: Vec<Worker>,
    continuity: Vec<Checkpoint>,
    drain_proof: Trace,
}

#[derive(Deserialize)]
struct Worker {
    injected_fault: Option<String>,
    optimizer_steps: u64,
    training_invocations: u64,
    committed: u64,
    chunks: u64,
}

#[derive(Deserialize)]
struct Journal {
    key: String,
    task_id: String,
    payload_sha256: String,
    state: String,
    update_id: Option<String>,
}

#[derive(Deserialize)]
struct Checkpoint {
    point: String,
    sha256: String,
    #[serde(flatten)]
    journal: Journal,
}

#[derive(Deserialize)]
struct Trace {
    transitions: Vec<Transition>,
}

#[derive(Deserialize)]
struct Transition {
    point: String,
    ready: bool,
    phase: String,
    elapsed_ms: u64,
    files: Vec<Outbox>,
    coordinator: Option<Contribution>,
}

#[derive(Deserialize)]
struct Outbox {
    current: Journal,
    previous: Option<Journal>,
}

#[derive(Deserialize)]
struct Contribution {
    task_id: String,
    update_id: String,
    payload_sha: String,
}

fn require(ok: bool, reason: &'static str) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, reason))
    }
}

fn hex(s: &str, width: usize) -> bool {
    s.len() == width
        && s.bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn same_task(journal: &Journal, expected: &Journal) -> bool {
    journal.key == expected.key
        && journal.task_id == expected.task_id
        && journal.payload_sha256 == expected.payload_sha256
}

fn verify(matrix: &Matrix) -> io::Result<()> {
    let drain = &matrix.drained;
    let recovery = &drain.rust;
    require(
        matrix.status == "PASS"
            && drain.status == "PASS"
            && drain.engine == "rust"
            && drain.label == "accepted-while-drained"
            && drain.result.round == "COMMITTED"
            && drain.result.executor == "fedavg"
            && hex(&drain.result.checkpoint_sha256, 64),
        "Fusion round identity or terminal checkpoint differs",
    )?;
    let [part, lost, recovered] = recovery.versions.as_slice() else {
        return Err(io::Error::other("expected three observed Worker processes"));
    };
    require(
        part.injected_fault.as_deref() == Some("after_part")
            && (
                part.optimizer_steps,
                part.training_invocations,
                part.chunks,
                part.committed,
            ) == (2, 1, 1, 0)
            && lost.injected_fault.as_deref() == Some("after_commit")
            && (
                lost.optimizer_steps,
                lost.training_invocations,
                lost.chunks,
                lost.committed,
            ) == (0, 0, 0, 0)
            && recovered.injected_fault.is_none()
            && (
                recovered.optimizer_steps,
                recovered.training_invocations,
                recovered.committed,
            ) == (0, 0, 1),
        "Fusion restart or execution counts differ",
    )?;
    let [declared, pending] = recovery.continuity.as_slice() else {
        return Err(io::Error::other("expected two durable fault checkpoints"));
    };
    let expected = &pending.journal;
    require(
        declared.point == "after_part"
            && declared.journal.state == "declared"
            && pending.point == "after_commit"
            && expected.state == "awaiting_ack"
            && !expected.key.is_empty()
            && !expected.task_id.is_empty()
            && hex(&recovery.payload_sha256, 64)
            && expected.payload_sha256 == recovery.payload_sha256
            && declared.sha256 == recovery.payload_sha256
            && pending.sha256 == recovery.payload_sha256
            && same_task(&declared.journal, expected),
        "Fusion durable task identity or fault order differs",
    )?;
    let transitions = &recovery.drain_proof.transitions;
    require(
        transitions
            .windows(2)
            .all(|pair| pair[0].elapsed_ms <= pair[1].elapsed_ms),
        "Fusion recovery timeline runs backward",
    )?;
    let (accepted_position, accepted_update) = transitions
        .iter()
        .enumerate()
        .find_map(|(index, transition)| {
            let [record] = transition.files.as_slice() else {
                return None;
            };
            let coordinator = transition.coordinator.as_ref()?;
            let update_id = record.current.update_id.as_deref()?;
            (transition.point == "before-aggregate"
                && transition.ready
                && transition.phase == "IDLE"
                && record.current.state == "accepted"
                && same_task(&record.current, expected)
                && coordinator.task_id == expected.task_id
                && coordinator.payload_sha == expected.payload_sha256
                && !update_id.is_empty()
                && update_id == coordinator.update_id)
                .then_some((index, update_id))
        })
        .ok_or_else(|| io::Error::other("no matched contribution during drain"))?;
    let before = &transitions[..accepted_position];
    require(
        before.iter().any(|row| {
            row.point == "after_commit"
                && matches!(
                    row.files.as_slice(),
                    [record] if record.current.state == "awaiting_ack"
                        && same_task(&record.current, expected)
                )
        }),
        "Fusion trace lacks the prior lost-ACK state",
    )?;
    let terminal = transitions
        .last()
        .ok_or_else(|| io::Error::other("Fusion terminal observation absent"))?;
    require(
        transitions[..transitions.len() - 1].iter().all(|row| {
            row.files
                .iter()
                .all(|file| file.current.state != "committed")
        }),
        "Fusion trace has a premature or duplicate commit",
    )?;
    let committed = match terminal.files.as_slice() {
        [record] => record,
        _ => return Err(io::Error::other("Fusion terminal outbox is not unique")),
    };
    require(
        terminal.point == "after-aggregate"
            && terminal.elapsed_ms > transitions[accepted_position].elapsed_ms
            && committed.current.state == "committed"
            && same_task(&committed.current, expected)
            && committed.current.update_id.as_deref() == Some(accepted_update)
            && committed.previous.as_ref().is_some_and(|previous| {
                previous.state == "accepted"
                    && same_task(previous, expected)
                    && previous.update_id.as_deref() == Some(accepted_update)
            }),
        "Fusion terminal does not settle the accepted update",
    )?;
    require(
        drain.ack_ms.is_finite()
            && (0.0..15_000.0).contains(&drain.ack_ms)
            && drain.ack_ms
                <= (terminal.elapsed_ms - transitions[accepted_position].elapsed_ms) as f64 + 1.0,
        "Fusion terminal ACK is outside its observed interval",
    )
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [path, source, platform, arch, expected_hash] = args.as_slice() else {
        return Err(io::Error::other(
            "expected Fusion witness, commit, platform, architecture and witness SHA-256",
        ));
    };
    let mut raw = Vec::new();
    File::open(Path::new(path))?
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut raw)?;
    let witness = sha256(&raw).to_string();
    require(
        raw.len() <= 4 * 1024 * 1024 && expected_hash.to_str() == Some(&witness),
        "Fusion witness size or SHA-256 differs from its anchor",
    )?;
    let matrix: Matrix = serde_json::from_slice(&raw)?;
    require(
        hex(&matrix.source, 40)
            && source.to_str() == Some(matrix.source.as_str())
            && platform.to_str() == Some(matrix.platform.as_str())
            && arch.to_str() == Some(matrix.arch.as_str()),
        "Fusion witness checkout or platform differs",
    )?;
    verify(&matrix)?;
    serde_json::to_writer_pretty(
        io::stdout().lock(),
        &json!({
            "contract": "kvalah-fusion-drained-recovery/1",
            "source": matrix.source,
            "platform": matrix.platform,
            "architecture": matrix.arch,
            "primary_sha256": witness,
            "same_task_committed": true,
            "training_invocations": 1,
            "terminal_ack_ms": matrix.drained.ack_ms,
            "scope": "isolated software fixture",
        }),
    )?;
    println!();
    Ok(())
}
