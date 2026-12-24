use crate::{
    LEN, campaign,
    campaign_readiness::PROTOCOL_DOCUMENT,
    hash, planned_wire_window,
    short_pages::{Role, Selection},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;

const DESIGN: [[Cache; 2]; 4] = [
    [Cache::A, Cache::A],
    [Cache::A, Cache::B],
    [Cache::B, Cache::A],
    [Cache::A, Cache::B],
];
const COHORTS: [Cohort; 2] = [Cohort::RecentActivity, Cohort::NaturalIdle];

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum Cache {
    A,
    B,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Cohort {
    RecentActivity,
    NaturalIdle,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Measurement {
    accepted_launch_ms: u64,
    release_ms: u64,
    /// One duration for each of the 128 verified answers, in frozen order.
    answer_ms: Vec<u64>,
    repeated_payload: u64,
    signed_terminal: String,
    released_devices: u8,
    pages: u16,
    exact_scores: u16,
    exact_choices: u16,
    ui_pass: bool,
}

impl Measurement {
    fn duration(&self) -> Option<u64> {
        self.release_ms
            .checked_sub(self.accepted_launch_ms)
            .filter(|&value| value > 0 && value <= 15 * 60 * 1000)
    }

    fn valid(&self) -> bool {
        self.duration().is_some_and(|wall| {
            self.answer_ms.len() == 128
                && self.answer_ms.iter().all(|&item| item <= wall && item > 0)
        }) && self.repeated_payload.is_multiple_of(LEN as u64)
            && digest(&self.signed_terminal)
            && self.released_devices == 4
            && self.pages == 128
            && self.exact_scores == 512
            && self.exact_choices == 128
    }

    fn answer_latency(&self) -> AnswerLatency {
        let mut samples = self.answer_ms.clone();
        samples.sort_unstable();
        let nearest_rank = |percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
        AnswerLatency {
            count: samples.len(),
            p50_ms: nearest_rank(50),
            p95_ms: nearest_rank(95),
            p99_ms: nearest_rank(99),
            max_ms: nearest_rank(100),
        }
    }
}

#[derive(Serialize)]
struct AnswerLatency {
    count: usize,
    p50_ms: u64,
    p95_ms: u64,
    p99_ms: u64,
    max_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
    cohort: Cohort,
    arm: Arm,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Arm {
    ordinal: usize,
    generation: u64,
    cache: Cache,
    verified_facts_sha256: String,
    eligibility_scope_sha256: String,
    client_identity: String,
    initial_share_pct: u8,
    initial_debt_class: String,
    input_age_ms: Option<u64>,
    temperature_milli_c: i32,
    unchanged_writes: u64,
    /// The independent review records a refusal separately from a complete arm.
    refusal: Option<String>,
    measurement: Option<Measurement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignMeasurements {
    protocol: String,
    scope: super::campaign_evidence::Scope,
    attempts: Vec<Attempt>,
}

#[derive(Serialize)]
struct Pair {
    order: [Cache; 2],
    ordinals: [usize; 2],
    reason: Option<&'static str>,
    wall_ms: Option<[u64; 2]>,
    p95_ms: Option<[u64; 2]>,
    answer_latency: Option<[AnswerLatency; 2]>,
    repeated_payload: Option<[u64; 2]>,
    wall_change_pct: Option<f64>,
    p95_regression_pct: Option<f64>,
}

#[derive(Serialize)]
struct Class {
    cohort: Cohort,
    pairs: Vec<Pair>,
    pair_median_gain_pct: Option<f64>,
    aa_abs_drift_pct: Option<f64>,
    aggregate_repeat_reduction_pct: Option<f64>,
    max_p95_regression_pct: Option<f64>,
    qualifies: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ArmStatus {
    NotRun,
    Refused,
    Unconfirmed,
    CompletedUncredited,
    Creditable,
}

#[derive(Serialize)]
struct PlannedArm {
    cohort: Cohort,
    ordinal: usize,
    cache: Cache,
    status: ArmStatus,
    attempt_generations: Vec<u64>,
    pair_blocker: Option<&'static str>,
}

#[derive(Serialize)]
pub struct Assessment {
    scope: super::campaign_evidence::Scope,
    recorded_attempts: usize,
    measured_attempts: usize,
    complete_arms: usize,
    creditable_arms: usize,
    timeline_conflicts: BTreeSet<u64>,
    classes: Vec<Class>,
    arms: Vec<PlannedArm>,
    attempts: Vec<Attempt>,
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn digest(text: &str) -> bool {
    hex(text, 64)
}

fn percent(old: u128, new: u128) -> f64 {
    100.0 * (old as f64 - new as f64) / old as f64
}

fn paired(
    cohort: Cohort,
    order: [Cache; 2],
    ordinals: [usize; 2],
    arms: [&[&Arm]; 2],
    timeline_conflicts: &BTreeSet<u64>,
) -> Pair {
    let mut pair = Pair {
        order,
        ordinals,
        reason: None,
        wall_ms: None,
        p95_ms: None,
        answer_latency: None,
        repeated_payload: None,
        wall_change_pct: None,
        p95_regression_pct: None,
    };
    let [first, second] = arms;
    let ([first], [second]) = (first, second) else {
        pair.reason = Some("missing slot or multiple candidates for the same preregistered arm");
        return pair;
    };
    let [Some(before), Some(after)] = [first.measurement.as_ref(), second.measurement.as_ref()]
    else {
        pair.reason = Some("verified terminal measurement missing");
        return pair;
    };
    if [first.cache, second.cache] != order
        || first.refusal.is_some()
        || second.refusal.is_some()
        || first.eligibility_scope_sha256 != second.eligibility_scope_sha256
        || first.initial_share_pct != second.initial_share_pct
        || first.initial_debt_class != second.initial_debt_class
        || first
            .temperature_milli_c
            .abs_diff(second.temperature_milli_c)
            > 5000
        || first.unchanged_writes != 0
        || second.unchanged_writes != 0
        || before.release_ms > after.accepted_launch_ms
        || (cohort == Cohort::RecentActivity
            && first
                .input_age_ms
                .zip(second.input_age_ms)
                .is_none_or(|(a, b)| a.abs_diff(b) > 60_000))
    {
        pair.reason = Some("mode, eligibility, time, temperature or order mismatch");
        return pair;
    }
    if !before.valid() || !after.valid() {
        pair.reason = Some("unverified terminal, release, duration or exact results");
        return pair;
    }
    if [first, second]
        .iter()
        .any(|arm| timeline_conflicts.contains(&arm.generation))
    {
        pair.reason = Some("campaign owner intervals overlap or arms are out of order");
        return pair;
    }
    let wall = [before.duration().unwrap(), after.duration().unwrap()];
    let latency = [before.answer_latency(), after.answer_latency()];
    let p95 = [latency[0].p95_ms, latency[1].p95_ms];
    let repeat = [before.repeated_payload, after.repeated_payload];
    let a = usize::from(order[0] == Cache::B);
    let b = 1 - a;
    pair.wall_ms = Some(wall);
    pair.p95_ms = Some(p95);
    pair.answer_latency = Some(latency);
    pair.repeated_payload = Some(repeat);
    pair.wall_change_pct = Some(percent(wall[a].into(), wall[b].into()));
    pair.p95_regression_pct = Some(-percent(p95[a].into(), p95[b].into()));
    if !before.ui_pass || !after.ui_pass {
        pair.reason = Some("UI acceptance missing");
    }
    pair
}

fn conflicting_generations(attempts: &[Attempt]) -> BTreeSet<u64> {
    let mut intervals: Vec<_> = attempts
        .iter()
        .filter_map(|attempt| {
            let m = attempt.arm.measurement.as_ref()?;
            (m.release_ms > m.accepted_launch_ms).then_some((
                m.accepted_launch_ms,
                m.release_ms,
                attempt,
            ))
        })
        .collect();
    intervals.sort_by_key(|(start, release, attempt)| (*start, *release, attempt.arm.generation));

    let mut conflicts = BTreeSet::new();
    let mut furthest_release = None::<(u64, u64)>;
    let mut highest_ordinal = BTreeMap::<Cohort, usize>::new();
    for &(start, release, attempt) in &intervals {
        let generation = attempt.arm.generation;
        if let Some((previous_end, previous_generation)) = furthest_release
            && start < previous_end
        {
            conflicts.extend([generation, previous_generation]);
        }
        if furthest_release.is_none_or(|(previous_end, _)| release > previous_end) {
            furthest_release = Some((release, generation));
        }

        let ordinal = attempt.arm.ordinal;
        let highest = highest_ordinal.entry(attempt.cohort).or_insert(ordinal);
        if ordinal < *highest {
            conflicts.insert(generation);
        }
        *highest = (*highest).max(ordinal);
    }
    // The forward scan finds late arrivals. The reverse scan finds every
    // earlier arm which ran ahead of one of those slots.
    let mut lowest_ordinal = BTreeMap::<Cohort, usize>::new();
    for &(_, _, attempt) in intervals.iter().rev() {
        let ordinal = attempt.arm.ordinal;
        let lowest = lowest_ordinal.entry(attempt.cohort).or_insert(ordinal);
        if ordinal > *lowest {
            conflicts.insert(attempt.arm.generation);
        }
        *lowest = (*lowest).min(ordinal);
    }
    conflicts
}

pub fn assess(input: CampaignMeasurements) -> io::Result<Assessment> {
    let CampaignMeasurements {
        protocol,
        scope,
        attempts,
    } = input;
    if protocol != PROTOCOL_DOCUMENT
        || scope.protocol != protocol
        || !hex(&scope.commit, 40)
        || !hex(&scope.tree, 40)
        || !digest(&scope.desktop)
        || !digest(&scope.helper)
    {
        return Err(io::Error::other(
            "comparison does not bind the frozen protocol and exact build",
        ));
    }
    let mut index: BTreeMap<(Cohort, usize), Vec<&Arm>> = BTreeMap::new();
    let mut generations = BTreeSet::new();
    let mut clients = BTreeSet::new();
    let mut facts = BTreeSet::new();
    let mut terminals = BTreeSet::new();
    for Attempt { cohort, arm } in &attempts {
        if arm.ordinal >= 8
            || arm.generation == 0
            || !generations.insert(arm.generation)
            || !digest(&arm.client_identity)
            || !clients.insert(&arm.client_identity)
            || !digest(&arm.verified_facts_sha256)
            || !facts.insert(&arm.verified_facts_sha256)
            || !digest(&arm.eligibility_scope_sha256)
            || !(1..=25).contains(&arm.initial_share_pct)
            || arm.initial_debt_class.is_empty()
            || arm
                .measurement
                .as_ref()
                .is_some_and(|m| !terminals.insert(&m.signed_terminal))
        {
            return Err(io::Error::other("invalid or duplicate arm provenance"));
        }
        index.entry((*cohort, arm.ordinal)).or_default().push(arm);
    }

    let timeline_conflicts = conflicting_generations(&attempts);
    let classes: Vec<_> = COHORTS
        .into_iter()
        .map(|cohort| {
            let pairs: Vec<_> = DESIGN
                .into_iter()
                .enumerate()
                .map(|(i, order)| {
                    let ordinals = [i * 2, i * 2 + 1];
                    let arms = ordinals.map(|j| {
                        index
                            .get(&(cohort, j))
                            .map(Vec::as_slice)
                            .unwrap_or_default()
                    });
                    paired(cohort, order, ordinals, arms, &timeline_conflicts)
                })
                .collect();
            let mut gains = pairs[1..]
                .iter()
                .filter_map(|p| p.wall_change_pct)
                .collect::<Vec<_>>();
            gains.sort_by(f64::total_cmp);
            let median = (gains.len() == 3).then(|| gains[1]);
            let drift = pairs[0].wall_change_pct.map(f64::abs);
            let p95 = (gains.len() == 3).then(|| {
                pairs[1..]
                    .iter()
                    .filter_map(|p| p.p95_regression_pct)
                    .fold(f64::NEG_INFINITY, f64::max)
            });
            let reduction = if gains.len() == 3 {
                let mut a_total = 0_u128;
                let mut b_total = 0_u128;
                for p in &pairs[1..] {
                    if let Some(repeat) = p.repeated_payload {
                        let a = usize::from(p.order[0] == Cache::B);
                        a_total += u128::from(repeat[a]);
                        b_total += u128::from(repeat[1 - a]);
                    }
                }
                (a_total != 0).then(|| percent(a_total, b_total))
            } else {
                None
            };
            let qualifies = pairs.iter().all(|pair| pair.reason.is_none())
                && median
                    .zip(drift)
                    .is_some_and(|(gain, drift)| gain >= 10.0 && gain > drift)
                && reduction.is_some_and(|gain| gain >= 50.0)
                && p95.is_some_and(|change| change <= 5.0);
            Class {
                cohort,
                pairs,
                pair_median_gain_pct: median,
                aa_abs_drift_pct: drift,
                aggregate_repeat_reduction_pct: reduction,
                max_p95_regression_pct: p95,
                qualifies,
            }
        })
        .collect();
    let mut arms = Vec::with_capacity(COHORTS.len() * DESIGN.len() * 2);
    for class in &classes {
        for pair in &class.pairs {
            for (ordinal, cache) in pair.ordinals.into_iter().zip(pair.order) {
                let entries = index
                    .get(&(class.cohort, ordinal))
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let status = if entries.is_empty() {
                    ArmStatus::NotRun
                } else if pair.reason.is_none() {
                    ArmStatus::Creditable
                } else if entries.iter().any(|arm| {
                    arm.cache == cache && arm.measurement.as_ref().is_some_and(Measurement::valid)
                }) {
                    ArmStatus::CompletedUncredited
                } else if entries.iter().all(|arm| arm.refusal.is_some()) {
                    ArmStatus::Refused
                } else {
                    ArmStatus::Unconfirmed
                };
                arms.push(PlannedArm {
                    cohort: class.cohort,
                    ordinal,
                    cache,
                    status,
                    attempt_generations: entries.iter().map(|arm| arm.generation).collect(),
                    pair_blocker: pair.reason,
                });
            }
        }
    }
    let measured_attempts = attempts
        .iter()
        .filter(|item| {
            item.arm
                .measurement
                .as_ref()
                .is_some_and(Measurement::valid)
        })
        .count();
    let complete_arms = arms
        .iter()
        .filter(|arm| {
            matches!(
                arm.status,
                ArmStatus::CompletedUncredited | ArmStatus::Creditable
            )
        })
        .count();
    let creditable_arms = arms
        .iter()
        .filter(|arm| arm.status == ArmStatus::Creditable)
        .count();
    Ok(Assessment {
        scope,
        recorded_attempts: attempts.len(),
        measured_attempts,
        complete_arms,
        creditable_arms,
        timeline_conflicts,
        classes,
        arms,
        attempts,
    })
}

#[derive(Clone, Copy, Default, Serialize)]
struct ArmWire {
    gets: usize,
    payload_bytes: u64,
    reservation_bytes: u64,
}

#[derive(Serialize)]
struct DeviceWire {
    cache_0: ArmWire,
    cache_512: ArmWire,
    series_payload_bytes: u64,
    series_reservation_sum_bytes: u64,
}

#[derive(Serialize)]
pub struct WirePlan {
    protocol_sha256: String,
    cold_arms: usize,
    cached_arms: usize,
    providers: BTreeMap<Role, DeviceWire>,
    msi_network_total: DeviceWire,
}

/// Forecast the frozen arm design using the same ordered reads and per-run
/// reservation formula as native dispatch. This collects no live budgets.
pub fn forecast_wire(
    protocol: &[u8],
    frozen: &[u8],
    bank: &[u8],
    catalog: &[u8],
) -> io::Result<WirePlan> {
    let protocol_sha256 = crate::hex(&hash(protocol));
    if protocol_sha256 != PROTOCOL_DOCUMENT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "campaign protocol digest changed",
        ));
    }
    let plan = Selection::ScoreFour.authorize(frozen, frozen, bank, Some(catalog))?;
    let count = |mode| COHORTS.len() * DESIGN.iter().flatten().filter(|&&arm| arm == mode).count();
    let cold_arms = count(Cache::A);
    let cached_arms = count(Cache::B);
    let by_device = |cache_0: ArmWire, cache_512: ArmWire| DeviceWire {
        cache_0,
        cache_512,
        series_payload_bytes: cache_0.payload_bytes * cold_arms as u64
            + cache_512.payload_bytes * cached_arms as u64,
        series_reservation_sum_bytes: cache_0.reservation_bytes * cold_arms as u64
            + cache_512.reservation_bytes * cached_arms as u64,
    };
    let forecast = |role, cache| -> io::Result<ArmWire> {
        let gets = campaign::schedule(&plan, role, cache)?.fetch.len();
        Ok(ArmWire {
            gets,
            payload_bytes: (gets * LEN) as u64,
            reservation_bytes: planned_wire_window(
                u32::try_from(gets + 1).map_err(io::Error::other)?,
            )?,
        })
    };
    let mut providers = BTreeMap::new();
    let mut totals = [ArmWire::default(); 2];
    for role in [Role::Rog, Role::Mac, Role::S21] {
        let cold = forecast(role, campaign::Cache::Cold)?;
        let cached = forecast(role, campaign::Cache::Verified)?;
        for (total, device) in totals.iter_mut().zip([cold, cached]) {
            total.gets += device.gets;
            total.payload_bytes += device.payload_bytes;
            total.reservation_bytes += device.reservation_bytes;
        }
        providers.insert(role, by_device(cold, cached));
    }
    Ok(WirePlan {
        protocol_sha256,
        cold_arms,
        cached_arms,
        providers,
        msi_network_total: by_device(totals[0], totals[1]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::campaign_evidence::Scope;

    fn example() -> CampaignMeasurements {
        let attempts = [Cohort::RecentActivity, Cohort::NaturalIdle]
            .into_iter()
            .enumerate()
            .flat_map(|(class, cohort)| {
                DESIGN
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(move |(ordinal, cache)| {
                        let generation = (class * 8 + ordinal + 1) as u64;
                        let start = generation * 25000;
                        let end = start + if cache == Cache::A { 10000 } else { 8500 };
                        Attempt {
                            cohort,
                            arm: Arm {
                                ordinal,
                                generation,
                                cache,
                                verified_facts_sha256: format!("{generation:064x}"),
                                eligibility_scope_sha256: "1".repeat(64),
                                client_identity: format!("{generation:064x}"),
                                initial_share_pct: 12,
                                initial_debt_class: "clear".into(),
                                input_age_ms: Some(65000),
                                temperature_milli_c: 41000,
                                unchanged_writes: 0,
                                refusal: None,
                                measurement: Some(Measurement {
                                    accepted_launch_ms: start,
                                    release_ms: end,
                                    answer_ms: vec![500; 128],
                                    repeated_payload: if cache == Cache::A { 30720 } else { 15360 },
                                    signed_terminal: format!("{generation:064x}"),
                                    released_devices: 4,
                                    pages: 128,
                                    exact_scores: 512,
                                    exact_choices: 128,
                                    ui_pass: true,
                                }),
                            },
                        }
                    })
            })
            .collect();
        CampaignMeasurements {
            protocol: PROTOCOL_DOCUMENT.into(),
            scope: Scope {
                commit: "1".repeat(40),
                tree: "2".repeat(40),
                desktop: "3".repeat(64),
                helper: "4".repeat(64),
                protocol: PROTOCOL_DOCUMENT.into(),
            },
            attempts,
        }
    }

    #[test]
    fn paired_direction_handles_b_a_and_keeps_the_a_a_denominator() {
        let assessment = assess(example()).unwrap();
        assert_eq!(assessment.creditable_arms, 16);
        for class in assessment.classes {
            assert!(class.qualifies);
            assert_eq!(class.pairs[2].wall_change_pct, Some(15.0));
            assert_eq!(class.aa_abs_drift_pct, Some(0.0));
            assert_eq!(class.aggregate_repeat_reduction_pct, Some(50.0));
        }
    }

    #[test]
    fn latency_reports_nearest_rank_and_preserves_the_existing_p95() {
        let mut ledger = example();
        ledger.attempts[0]
            .arm
            .measurement
            .as_mut()
            .unwrap()
            .answer_ms = (1..=128).rev().collect();
        let assessment = assess(ledger).unwrap();
        let aa = &assessment.classes[0].pairs[0];
        let report = &aa.answer_latency.as_ref().unwrap()[0];
        assert_eq!(report.count, 128);
        assert_eq!(
            [report.p50_ms, report.p95_ms, report.p99_ms, report.max_ms],
            [64, 122, 127, 128]
        );
        assert_eq!(aa.p95_ms.unwrap()[0], report.p95_ms);
    }

    #[test]
    fn refused_and_missing_arms_stay_open_and_noncomparable() {
        let mut ledger = example();
        ledger.attempts.pop();
        ledger.attempts[3].arm.refusal = Some("late release".into());
        let assessment = assess(ledger).unwrap();
        assert_eq!(assessment.recorded_attempts, 15);
        assert_eq!(assessment.creditable_arms, 12);
        assert_eq!(assessment.arms[15].status, ArmStatus::NotRun);
        assert_eq!(assessment.arms[3].status, ArmStatus::CompletedUncredited);
        assert!(assessment.classes.iter().all(|class| !class.qualifies));
        let mut replay = example();
        replay.attempts[7].arm.generation = replay.attempts[1].arm.generation;
        assert!(assess(replay).is_err());
    }

    #[test]
    fn planned_run_matrix_preserves_empty_and_repeated_attempts() {
        let mut empty = example();
        empty.attempts.clear();
        let report = assess(empty).unwrap();
        assert_eq!(report.arms.len(), 16);
        assert_eq!(report.measured_attempts, 0);
        assert_eq!(report.complete_arms, 0);
        assert_eq!(report.creditable_arms, 0);
        assert!(
            report
                .arms
                .iter()
                .all(|arm| arm.status == ArmStatus::NotRun)
        );

        let mut repeated = example();
        let mut retry = repeated.attempts.last().unwrap().clone();
        retry.arm.generation = 17;
        retry.arm.client_identity = "f".repeat(64);
        retry.arm.verified_facts_sha256 = "f1".repeat(32);
        let measured = retry.arm.measurement.as_mut().unwrap();
        measured.signed_terminal = "a".repeat(64);
        measured.accepted_launch_ms += 25_000;
        measured.release_ms += 25_000;
        repeated.attempts.push(retry);
        let report = assess(repeated).unwrap();
        assert_eq!(report.recorded_attempts, 17);
        assert_eq!(report.measured_attempts, 17);
        assert_eq!(report.complete_arms, 16);
        assert_eq!(report.creditable_arms, 14);
        assert_eq!(report.arms[15].attempt_generations, [16, 17]);
        assert_eq!(report.arms[15].status, ArmStatus::CompletedUncredited);
    }

    #[test]
    fn cross_pair_overlap_and_order_cannot_receive_credit() {
        let mut overlap = example();
        let displaced = overlap.attempts[2].arm.measurement.as_mut().unwrap();
        displaced.accepted_launch_ms = 55_000;
        displaced.release_ms = 65_000;
        let result = assess(overlap).unwrap();
        assert_eq!(result.recorded_attempts, 16);
        assert_eq!(result.complete_arms, 16);
        assert_eq!(result.timeline_conflicts, BTreeSet::from([2, 3]));
        assert_eq!(result.creditable_arms, 12);
        assert!(!result.classes[0].qualifies);
        assert!(result.classes[0].aa_abs_drift_pct.is_none());
        assert!(result.classes[0].pair_median_gain_pct.is_none());
        assert!(result.classes[0].aggregate_repeat_reduction_pct.is_none());
        assert!(result.classes[0].max_p95_regression_pct.is_none());
        assert!(result.classes[0].pairs[1].wall_change_pct.is_none());
        assert!(result.classes[1].qualifies);

        let mut reversed = example();
        for (attempt, start) in reversed.attempts[2..4].iter_mut().zip([1_000, 12_000]) {
            let m = attempt.arm.measurement.as_mut().unwrap();
            let elapsed = m.duration().unwrap();
            m.accepted_launch_ms = start;
            m.release_ms = start + elapsed;
        }
        let result = assess(reversed).unwrap();
        assert!(result.timeline_conflicts.contains(&4));
        assert_eq!(result.creditable_arms, 12);
        assert!(!result.classes[0].qualifies);
    }

    #[test]
    fn an_inversion_invalidates_every_earlier_arm_that_skipped_the_slot() {
        let mut ledger = example();
        for (interval, ordinal) in [2, 3, 4, 5, 0, 1, 6, 7].into_iter().enumerate() {
            let measurement = ledger.attempts[ordinal].arm.measurement.as_mut().unwrap();
            let elapsed = measurement.duration().unwrap();
            measurement.accepted_launch_ms = 25_000 * (interval as u64 + 1);
            measurement.release_ms = measurement.accepted_launch_ms + elapsed;
        }
        let result = assess(ledger).unwrap();
        assert_eq!(
            result.timeline_conflicts,
            BTreeSet::from([1, 2, 3, 4, 5, 6])
        );
        assert_eq!(result.creditable_arms, 10);
        assert_eq!(result.complete_arms, 16);
    }

    #[test]
    fn two_arm_generations_cannot_reuse_one_verified_facts_record() {
        let mut ledger = example();
        ledger.attempts[4].arm.verified_facts_sha256 =
            ledger.attempts[1].arm.verified_facts_sha256.clone();
        assert!(assess(ledger).is_err());
    }

    #[test]
    fn owner_windows_include_refused_attempts_with_timestamps() {
        let mut overlap = example();
        let arm = &mut overlap.attempts[8].arm;
        arm.refusal = Some("unsafe timing".into());
        let m = arm.measurement.as_mut().unwrap();
        m.accepted_launch_ms = 35_000;
        m.release_ms = 65_000;
        let result = assess(overlap).unwrap();
        // Touching the previous end is allowed. The next MSI owner overlaps.
        assert_eq!(result.timeline_conflicts, BTreeSet::from([2, 9]));
        assert!(!result.classes[0].qualifies);
        assert!(!result.classes[1].qualifies);
    }

    #[test]
    fn equal_aa_drift_and_degraded_p95_both_fail() {
        let mut ledger = example();
        ledger.attempts[1]
            .arm
            .measurement
            .as_mut()
            .unwrap()
            .release_ms -= 1500;
        ledger.attempts[11]
            .arm
            .measurement
            .as_mut()
            .unwrap()
            .answer_ms
            .fill(526);
        let result = assess(ledger).unwrap();
        assert_eq!(result.classes[0].aa_abs_drift_pct, Some(15.0));
        assert!(result.classes[1].max_p95_regression_pct.unwrap() > 5.0);
        assert!(result.classes.iter().all(|class| !class.qualifies));
    }
}
