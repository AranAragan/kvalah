//! Recheck both real baseline captures from the owned observer.
use super::*;
use kvalah_memory_lab::ui_evidence::calibration::{self, Anchors};
use serde::Serialize;

const SCORE_WINDOW: &str = "SCORE-WINDOW.json";
const SCORE_ENDED: &str = "SCORE-ENDED.json";
const FIRST_SLOT_DELAY_MS: u64 = 350;
const PERMIT_LEAD_MS: u64 = 8;
const ROWS: u32 = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Started {
    pub(super) schema: u8,
    pub(super) scope: String,
    pub(super) generation: String,
    pub(super) window_pid: u32,
    pub(super) process_birth: String,
    pub(super) observer_sha256: String,
    pub(super) cpu_cap: u8,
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

pub(super) fn read(dir: &Directory, name: &str, limit: u64) -> io::Result<Vec<u8>> {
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
) -> io::Result<LiveWindow> {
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
            && (1..=5).contains(&started.cpu_cap)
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
    let window = LiveWindow {
        capture,
        image: launch.path.join("ui-observer.exe"),
        pid: started.window_pid,
        birth: started
            .process_birth
            .parse::<u64>()
            .map_err(io::Error::other)?,
        cpu_cap: started.cpu_cap,
        scope: started.scope,
        generation: started.generation,
        frequency: ready.qpc_frequency,
        grid: None,
    };
    window.live()?;
    Ok(window)
}

pub(in super::super::super) struct LiveWindow {
    capture: Directory,
    image: std::path::PathBuf,
    pid: u32,
    birth: u64,
    cpu_cap: u8,
    scope: String,
    generation: String,
    frequency: u64,
    grid: Option<Grid>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Control {
    schema: u8,
    scope: String,
    generation: String,
    session: String,
    window_pid: u32,
    qpc_frequency: u64,
    start_qpc: u64,
}

impl LiveWindow {
    pub(in super::super::super) fn scorer_cpu(&self, total: u8) -> io::Result<u8> {
        let (observer, scorer) = super::cpu_shares(total)?;
        ensure(
            observer == self.cpu_cap,
            "Dioxus observer CPU cap differs from current policy",
        )?;
        Ok(scorer)
    }

    fn live(&self) -> io::Result<()> {
        kvalah_platform::check_live_job_process(self.pid, self.birth, &self.image)
    }

    fn current(&self) -> io::Result<u64> {
        let (at, frequency) = appcontainer::performance_counter()?;
        ensure(frequency == self.frequency, "Dioxus QPC frequency changed")?;
        Ok(at)
    }

    fn start_grid(&mut self, session: &str) -> io::Result<Grid> {
        let grid = Grid::new(self.current()?, self.frequency)?;
        let control = Control {
            schema: 1,
            scope: self.scope.clone(),
            generation: self.generation.clone(),
            session: session.to_owned(),
            window_pid: self.pid,
            qpc_frequency: self.frequency,
            start_qpc: grid.first_input,
        };
        self.capture
            .create(SCORE_WINDOW, &serde_json::to_vec(&control)?)
            .map_err(io::Error::other)?;
        self.grid = Some(grid);
        Ok(grid)
    }

    /// Keep each real row on the registered 250 ms rhythm. A missed slot
    /// never moves the remaining grid or authorizes a late row.
    pub(in super::super::super) fn before_row(
        &mut self,
        row: u32,
        session: &str,
        guard: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        if row > ROWS {
            return Ok(());
        }
        self.live()?;
        let grid = match (row, self.grid) {
            (1, None) => self.start_grid(session)?,
            (_, Some(grid)) => grid,
            _ => return Err(invalid()),
        };
        let (opens, closes) = grid.slot(row)?;
        loop {
            guard()?;
            let now = self.current()?;
            if now >= closes {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("registered Dioxus scoring slot {row} was missed"),
                ));
            }
            if now >= opens {
                return Ok(());
            }
            let until_open_ns = (u128::from(opens - now) * 1_000_000_000
                / u128::from(self.frequency))
            .min(12_000_000) as u64;
            thread::sleep(Duration::from_nanos(until_open_ns.max(100_000)));
        }
    }

    /// Called by the outer supervisor after verified scoring and release.
    pub(in super::super::super) fn finish(&self, scored_session: &str) -> io::Result<()> {
        self.live()?;
        let control: Control = serde_json::from_slice(&read(&self.capture, SCORE_WINDOW, 4096)?)?;
        ensure(
            control.schema == 1
                && control.scope == self.scope
                && control.generation == self.generation
                && control.window_pid == self.pid
                && control.session == scored_session
                && control.qpc_frequency == self.frequency
                && self.current()? >= control.start_qpc,
            "Dioxus scoring grid differs from the accepted native session",
        )?;
        self.capture
            .create(
                SCORE_ENDED,
                &serde_json::to_vec(&json!({
                    "schema":1,"scope":self.scope,"generation":self.generation,
                    "session":scored_session,"window_pid":self.pid,
                }))?,
            )
            .map_err(io::Error::other)
    }
}

#[derive(Clone, Copy)]
struct Grid {
    first_input: u64,
    frequency: u64,
}

impl Grid {
    fn new(at: u64, frequency: u64) -> io::Result<Self> {
        let first_input = at
            .checked_add(Self::ticks(frequency, FIRST_SLOT_DELAY_MS)?)
            .ok_or_else(invalid)?;
        Ok(Self {
            first_input,
            frequency,
        })
    }

    fn ticks(frequency: u64, milliseconds: u64) -> io::Result<u64> {
        (u128::from(frequency) * u128::from(milliseconds) / 1000)
            .try_into()
            .map_err(io::Error::other)
    }

    fn slot(&self, row: u32) -> io::Result<(u64, u64)> {
        ensure(
            (1..=ROWS).contains(&row),
            "Dioxus score row is outside its registered grid",
        )?;
        let scheduled = self
            .first_input
            .checked_add(Self::ticks(self.frequency, 250 * u64::from(row - 1))?)
            .ok_or_else(invalid)?;
        let opens = scheduled
            .checked_sub(Self::ticks(self.frequency, PERMIT_LEAD_MS)?)
            .ok_or_else(invalid)?;
        Ok((opens, scheduled))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_grid_keeps_the_last_input_7750_ms_after_the_first() -> io::Result<()> {
        let grid = Grid::new(120_000_000, 10_000_000)?;
        let first = grid.slot(1)?;
        let last = grid.slot(32)?;
        assert_eq!(first, (123_420_000, 123_500_000));
        assert_eq!(last.1 - first.1, 77_500_000);
        assert!(grid.slot(0).is_err());
        assert!(grid.slot(33).is_err());
        assert!(Grid::new(u64::MAX, 1_000_000).is_err());
        Ok(())
    }
}
