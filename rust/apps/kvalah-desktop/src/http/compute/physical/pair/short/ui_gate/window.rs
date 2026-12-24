//! Recheck both real baseline captures from the owned observer.
use super::*;
use kvalah_memory_lab::ui_evidence::calibration::{self, Anchors};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Started {
    schema: u8,
    scope: String,
    generation: String,
    window_pid: u32,
    process_birth: String,
    observer_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Baseline {
    schema: u8,
    scope: String,
    generation: String,
    window_pid: u32,
    qpc_frequency: u64,
    qpc_zero: u64,
    before_end_qpc: u64,
    repeat_start_qpc: u64,
    end_qpc: u64,
    presented_events: usize,
}

fn read(dir: &Directory, name: &str, limit: u64) -> io::Result<Vec<u8>> {
    dir.read(name, limit)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("Dioxus observation missing: {name}"),
            )
        })
}

pub(super) fn verify_baselines(
    launch: &WindowLaunch<'_>,
    scope: &str,
    generation: &str,
    observer: &str,
) -> io::Result<()> {
    let name = format!("ui-observer-{generation}");
    let started: Started = serde_json::from_slice(&read(
        launch.profile,
        &format!("{name}-started.json"),
        4096,
    )?)?;
    let capture = launch
        .profile
        .child(&name, false)
        .map_err(io::Error::other)?;
    let ready: Baseline = serde_json::from_slice(&read(&capture, "BASELINE-READY.json", 4096)?)?;
    ensure(
        started.schema == 1
            && ready.schema == 1
            && started.scope == scope
            && ready.scope == scope
            && started.generation == generation
            && ready.generation == generation
            && started.observer_sha256 == observer
            && ready.window_pid == started.window_pid
            && ready.presented_events == 64
            && ready.before_end_qpc <= ready.repeat_start_qpc,
        "Dioxus baseline differs from the owned capture window",
    )?;
    for (member, begin, end) in [
        ("BEFORE.ndjson", ready.qpc_zero, ready.before_end_qpc),
        (
            "BEFORE-REPEAT.ndjson",
            ready.repeat_start_qpc,
            ready.end_qpc,
        ),
    ] {
        let evidence = read(&capture, member, 64 * 1024)?;
        let clocks = serde_json::to_vec(&json!({
            "kind":"workspace-dioxus-calibration","mode":"before-load",
            "window_pid":ready.window_pid,"qpc_frequency":ready.qpc_frequency,
            "qpc_zero":begin,"qpc_finished":end,"evidence_event_count":32,
            "window_ms":10000,"step_ms":250,"load_dispatched":false,"stop_exercised":false
        }))?;
        calibration::review(
            &clocks,
            &evidence,
            &Anchors {
                report_sha256: lab::digest(&clocks),
                events_sha256: lab::digest(&evidence),
                window_pid: ready.window_pid,
                qpc_frequency: ready.qpc_frequency,
            },
        )?;
    }
    kvalah_platform::check_live_job_process(
        started.window_pid,
        started
            .process_birth
            .parse::<u64>()
            .map_err(io::Error::other)?,
        &launch.path.join("ui-observer.exe"),
    )
}
