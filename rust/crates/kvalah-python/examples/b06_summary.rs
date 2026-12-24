//! B06 verdict over the records from the existing matched Supervisor fixture.
use serde::{Deserialize, Serialize};
use std::{env, fs, io, io::Read, path::Path};

const DRAWS: usize = 2000;
const SEED: u32 = 0x4253_3036;
const LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct Input {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    kind: Kind,
    node: Record,
    rust: Record,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Mock,
    Real,
}

#[derive(Deserialize)]
struct Record {
    release_ms: Vec<f64>,
    parent_cpu_us: f64,
    parent_peak_rss_bytes: f64,
    ready_ms: f64,
}

#[derive(Serialize)]
struct Point {
    node: f64,
    rust: f64,
    ratio: Option<f64>,
    excess: f64,
}

#[derive(Serialize)]
struct Gate {
    #[serde(flatten)]
    point: Point,
    max_ratio: f64,
    minimum_delta: f64,
    gate_excess_ci95: [f64; 2],
    status: &'static str,
}

#[derive(Serialize)]
struct Summary {
    units: &'static str,
    method: &'static str,
    cpu_scope: &'static str,
    mock_pairs: usize,
    real_pairs: usize,
    mock_release_p95: Gate,
    mock_release_p99: Gate,
    mock_parent_cpu: Gate,
    mock_parent_rss: Gate,
    real_probe_cold_ready_p95: Gate,
    real_parent_rss: Gate,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn quantile(mut values: Vec<f64>, q: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    values[((values.len() as f64 * q).ceil() as usize).saturating_sub(1)]
}

fn draw(seed: &mut u32, len: usize) -> usize {
    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    ((len as u64 * u64::from(*seed)) >> 32) as usize
}

fn measure(
    cases: &[&Case],
    metric: impl Fn(&Record) -> f64,
    q: f64,
    max_ratio: f64,
    minimum_delta: f64,
    seed: &mut u32,
) -> io::Result<Gate> {
    let pairs: Vec<_> = cases
        .iter()
        .map(|case| [metric(&case.node), metric(&case.rust)])
        .collect();
    let calc = |selected: &[[f64; 2]]| {
        let [node, rust] =
            [0, 1].map(|column| quantile(selected.iter().map(|pair| pair[column]).collect(), q));
        let allowance = if minimum_delta > 0.0 && node < 1.0 {
            minimum_delta
        } else {
            node * (max_ratio - 1.0)
        };
        Point {
            node,
            rust,
            ratio: (node > 0.0).then(|| rust / node),
            excess: rust - node - allowance,
        }
    };
    let point = calc(&pairs);
    let mut excess = Vec::with_capacity(DRAWS);
    let mut selected = Vec::with_capacity(pairs.len());
    // Sample each process pair together and maintain the frozen draw sequence
    // across all six metrics.
    for _ in 0..DRAWS {
        selected.clear();
        selected.extend((0..pairs.len()).map(|_| pairs[draw(seed, pairs.len())]));
        excess.push(calc(&selected).excess);
    }
    if !point.excess.is_finite()
        || point.ratio.is_some_and(|ratio| !ratio.is_finite())
        || excess.iter().any(|value| !value.is_finite())
    {
        return Err(invalid("non-finite B06 metric"));
    }
    let lo = quantile(excess.clone(), 0.025);
    let hi = quantile(excess, 0.975);
    let status = if hi <= 0.0 {
        "PASS"
    } else if lo > 0.0 {
        "FAIL"
    } else {
        "INCONCLUSIVE"
    };
    Ok(Gate {
        point,
        max_ratio,
        minimum_delta,
        gate_excess_ci95: [lo, hi],
        status,
    })
}

fn review(input: &Input) -> io::Result<Summary> {
    let (mock, real): (Vec<_>, Vec<_>) =
        input.cases.iter().partition(|case| case.kind == Kind::Mock);
    let valid = |n: f64| n.is_finite() && n >= 0.0;
    if mock.len() < 5
        || real.len() < 20
        || mock
            .iter()
            .any(|case| case.node.release_ms.len() < 1000 || case.rust.release_ms.len() < 1000)
        || input
            .cases
            .iter()
            .flat_map(|case| [&case.node, &case.rust])
            .any(|r| {
                ![r.parent_cpu_us, r.parent_peak_rss_bytes, r.ready_ms]
                    .into_iter()
                    .all(valid)
                    || !r.release_ms.iter().copied().all(valid)
            })
    {
        return Err(invalid(
            "B06 requires valid paired observations and complete sample counts",
        ));
    }
    let mut seed = SEED;
    Ok(Summary {
        units: "ms for latency/startup, microseconds for CPU, bytes for peak RSS, excess measured in native units",
        method: "paired process bootstrap, resampled by pair with 2000 draws; micro latency uses median across per-process percentiles; 1 ms floor only for short control latency",
        cpu_scope: "steady-state micro sequence only; parent process CPU, Python excluded; peak_rss is process lifetime high-water mark",
        mock_pairs: mock.len(),
        real_pairs: real.len(),
        mock_release_p95: measure(
            &mock,
            |r| quantile(r.release_ms.clone(), 0.95),
            0.50,
            1.10,
            1.0,
            &mut seed,
        )?,
        mock_release_p99: measure(
            &mock,
            |r| quantile(r.release_ms.clone(), 0.99),
            0.50,
            1.15,
            1.0,
            &mut seed,
        )?,
        mock_parent_cpu: measure(&mock, |r| r.parent_cpu_us, 0.50, 1.10, 0.0, &mut seed)?,
        mock_parent_rss: measure(
            &mock,
            |r| r.parent_peak_rss_bytes,
            0.50,
            1.10,
            0.0,
            &mut seed,
        )?,
        real_probe_cold_ready_p95: measure(&real, |r| r.ready_ms, 0.95, 1.10, 0.0, &mut seed)?,
        real_parent_rss: measure(
            &real,
            |r| r.parent_peak_rss_bytes,
            0.50,
            1.10,
            0.0,
            &mut seed,
        )?,
    })
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [source] = args.as_slice() else {
        return Err(invalid("expected the B06 Supervisor evidence file"));
    };
    let path = Path::new(source);
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid("B06 evidence must be a regular file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(invalid("B06 evidence exceeds its size limit"));
    }
    let input: Input = serde_json::from_slice(&bytes)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &review(&input)?)?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(node: f64, rust: f64) -> Case {
        let record = |ms| Record {
            release_ms: vec![ms; 1000],
            parent_cpu_us: 10.0,
            parent_peak_rss_bytes: 100.0,
            ready_ms: ms,
        };
        Case {
            kind: Kind::Mock,
            node: record(node),
            rust: record(rust),
        }
    }

    #[test]
    fn resampling_and_short_latency_allowance_match_frozen_rule() {
        let mut seed = SEED;
        let indices: Vec<_> = (0..5).map(|_| draw(&mut seed, 20)).collect();
        assert_eq!(indices, [9, 7, 6, 19, 1]);
        let mocked = row(0.5, 1.3);
        let rows = vec![&mocked; 5];
        let above_ratio = measure(&rows, |r| r.ready_ms, 0.50, 1.10, 0.0, &mut seed).unwrap();
        let below_floor = measure(&rows, |r| r.ready_ms, 0.50, 1.10, 1.0, &mut seed).unwrap();
        assert_eq!(above_ratio.status, "FAIL");
        assert_eq!(below_floor.status, "PASS");
    }

    #[test]
    fn missing_or_invalid_pairs_are_rejected() {
        let mut cases = Vec::new();
        for index in 0..25 {
            let mut case = row(0.3, 0.2);
            if index >= 5 {
                case.kind = Kind::Real;
            }
            cases.push(case);
        }
        cases[0].rust.release_ms.pop();
        assert!(review(&Input { cases }).is_err());
    }
}
