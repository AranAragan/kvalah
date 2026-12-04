use kvalah_governor::{Governor, Ledger, Moment, PermitRequest, Phase, Policy, Sensors};
use kvalah_scheduler::{Candidate, DeviceSnapshot, PlacementJob, Requirement, admit, schedule};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{self, BufRead, Read},
    time::Instant,
};

#[derive(Deserialize)]
struct PolicyCase {
    policy: Policy,
    sensors: Sensors,
    moment: Moment,
    phase: Phase,
    enabled: bool,
    paused: bool,
}

#[derive(Deserialize)]
struct AdmissionCase {
    requirement: Requirement,
    view: DeviceSnapshot,
    at: u64,
}

#[derive(Deserialize)]
struct PlacementCase {
    workers: Vec<Candidate>,
    jobs: Vec<PlacementJob>,
    at: u64,
}

#[derive(Deserialize)]
struct Corpus {
    governor: Vec<PolicyCase>,
    admission: Vec<AdmissionCase>,
    placement: Vec<PlacementCase>,
    repeats: usize,
    #[serde(default)]
    warmup: usize,
}

fn summary(mut data: Vec<f64>) -> Value {
    data.sort_unstable_by(f64::total_cmp);
    let at = |q: f64| {
        data.get(((data.len().saturating_sub(1)) as f64 * q).ceil() as usize)
            .copied()
    };
    json!({"count":data.len(),"p50_ns":at(0.5),"p95_ns":at(0.95),"p99_ns":at(0.99)})
}

fn execute(corpus: Corpus) -> Result<Value, Box<dyn std::error::Error>> {
    if corpus.repeats == 0
        || corpus.repeats > 1000
        || corpus.warmup > 100
        || [
            corpus.governor.len(),
            corpus.admission.len(),
            corpus.placement.len(),
        ]
        .into_iter()
        .any(|n| n == 0 || n > 1024)
    {
        return Err("invalid benchmark size".into());
    }
    let mut gov_all = Vec::new();
    let mut adm_all = Vec::new();
    let mut schedule_all = Vec::new();
    let mut schedule_by_size = BTreeMap::<usize, Vec<f64>>::new();
    let mut permits_all = Vec::new();
    let mut decisions = Vec::new();
    let mut admission = Vec::new();
    let mut placements = Vec::new();
    let mut duplicate = 0;
    let begin = Instant::now();
    for repeat in 0..corpus.warmup + corpus.repeats {
        let measured = repeat >= corpus.warmup;
        for case in &corpus.governor {
            let mut g = Governor::new(case.policy.clone(), Ledger::default())?;
            g.enable_locally(case.enabled);
            g.pause_locally(case.paused);
            g.set_sensors(case.sensors.clone());
            let start = Instant::now();
            let result = g.decide(case.moment, case.phase, false, None);
            if measured {
                gov_all.push(start.elapsed().as_nanos() as f64);
            }
            if repeat == 0 {
                decisions.push(result);
            }
        }
        for case in &corpus.admission {
            let start = Instant::now();
            let result = admit(&case.requirement, &case.view, case.at);
            if measured {
                adm_all.push(start.elapsed().as_nanos() as f64);
            }
            if repeat == 0 {
                admission.push(result.err());
            }
        }
        for case in &corpus.placement {
            let start = Instant::now();
            let result = schedule(&case.jobs, &case.workers, case.at);
            let elapsed = start.elapsed().as_nanos() as f64;
            if measured {
                schedule_all.push(elapsed);
                schedule_by_size
                    .entry(case.workers.len())
                    .or_default()
                    .push(elapsed);
            }
            let mut assigned = std::collections::BTreeSet::new();
            duplicate += result
                .iter()
                .filter(|item| !assigned.insert(&item.device))
                .count();
            if repeat == 0 {
                placements.push(result);
            }
        }
        let sample = &corpus.governor[0];
        let eligible = &corpus.admission[0];
        let mut governor = Governor::new(sample.policy.clone(), Ledger::default())?;
        governor.set_sensors(sample.sensors.clone());
        governor.enable_locally(true);
        let start = Instant::now();
        let permit = governor.reserve(
            PermitRequest {
                resource: "gpu",
                job: "fixture",
                deadline_ms: sample.moment.monotonic_ms + 3000,
                requirement: &eligible.requirement,
                device: &eligible.view,
            },
            sample.moment,
        )?;
        if governor
            .reserve(
                PermitRequest {
                    resource: "gpu",
                    job: "competing",
                    deadline_ms: sample.moment.monotonic_ms + 3000,
                    requirement: &eligible.requirement,
                    device: &eligible.view,
                },
                sample.moment,
            )
            .is_ok()
        {
            return Err("resource broker admitted two simultaneous owners".into());
        }
        assert!(governor.release(&permit));
        if measured {
            permits_all.push(start.elapsed().as_nanos() as f64);
        }
    }
    let schedule_sizes = schedule_by_size
        .into_iter()
        .map(|(size, timings)| (size.to_string(), summary(timings)))
        .collect::<BTreeMap<_, _>>();
    Ok(
        json!({"governor":decisions,"admission":admission,"placements":placements,
        "duplicate_assignments":duplicate,"elapsed_ms":begin.elapsed().as_secs_f64()*1000.0,
        "samples":{"governor":summary(gov_all),"admission":summary(adm_all),
            "scheduling":summary(schedule_all),"permit_pair_release":summary(permits_all),
            "scheduling_by_size":schedule_sizes}}),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(8_000_001)
        .read_until(b'\n', &mut input)?;
    if input.len() > 8_000_000 {
        return Err("corpus exceeds the laboratory input cap".into());
    }
    println!("{}", execute(serde_json::from_slice(&input)?)?);
    Ok(())
}
