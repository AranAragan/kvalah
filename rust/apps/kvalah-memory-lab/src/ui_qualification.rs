//! Pure preflight of the separately registered Dioxus qualification.
use crate::{
    LEN, bad,
    campaign_readiness::PROTOCOL_DOCUMENT,
    check, hash, hex, parse_id, planned_wire_window, short_campaign,
    short_pages::{FROZEN_ROWS, Role, Selection},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, io};

const FIRST_UNQUALIFIED_ROW: usize = 4;
const COUNT: usize = 32;
const GRID_US: u64 = 250_000;
const CAP_PERCENT: u64 = 25;

#[derive(Deserialize)]
struct Registration {
    schema: u8,
    kind: String,
    original_protocol_sha256: String,
    frozen_rows_sha256: String,
    frozen_page_catalog_sha256: String,
    frozen_bank_sha256: String,
    historical_timing_only_sha256: String,
    indices_zero_based: Vec<usize>,
    subset_sha256: String,
    attempt_limit: u8,
    workload: Workload,
    ui: Ui,
}

#[derive(Deserialize)]
struct Workload {
    question_count: usize,
    positions_per_role: BTreeMap<Role, usize>,
    expected_cold_reads_per_page_summed_by_role: BTreeMap<Role, usize>,
    expected_remote_cold_payload_bytes: usize,
    cache_rows: u16,
    full_campaign_credit: bool,
}

#[derive(Deserialize)]
struct Ui {
    window_ms: u64,
    step_ms: u64,
    scheduled_events_per_window: usize,
    minimum_first_to_last_planned_ms: u64,
}

#[derive(Serialize)]
pub struct Preparation {
    pub addendum_sha256: String,
    pub subset_sha256: String,
    pub positions: BTreeMap<Role, usize>,
    pub cold_reads: BTreeMap<Role, usize>,
    pub reserved_wire_bounds: BTreeMap<Role, u64>,
    pub historical_longest_row_us: u64,
    pub ideal_longest_row_with_duty_us: u64,
    pub ideal_remaining_cadence_us: u64,
    pub hardware_cadence_verified: bool,
}

pub fn prepare(
    addendum: &[u8],
    expected_addendum: &str,
    frozen: &[u8],
    bank: &[u8],
    catalog: &[u8],
    reference: &[u8],
    mut read_fragment: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> io::Result<Preparation> {
    check(hash(addendum) == parse_id(expected_addendum)?)?;
    let registration: Registration = serde_json::from_slice(addendum)?;
    check(
        registration.schema == 1
            && registration.kind == "mt013-dioxus-qualification-addendum"
            && registration.original_protocol_sha256 == PROTOCOL_DOCUMENT
            && registration.frozen_rows_sha256 == FROZEN_ROWS
            && registration.frozen_page_catalog_sha256 == hex(&hash(catalog))
            && registration.frozen_bank_sha256 == hex(&hash(bank))
            && registration.historical_timing_only_sha256 == short_campaign::SCORE_REFERENCE
            && registration.attempt_limit == 1
            && registration.workload.question_count == COUNT
            && registration.workload.cache_rows == 0
            && !registration.workload.full_campaign_credit
            && registration.ui.window_ms == 10_000
            && registration.ui.step_ms == GRID_US / 1000
            && registration.ui.scheduled_events_per_window == COUNT
            && registration.ui.minimum_first_to_last_planned_ms
                == (COUNT as u64 - 1) * GRID_US / 1000,
    )?;
    let source: Vec<Value> = serde_json::from_slice(frozen)?;
    let verified_reference = short_campaign::frozen_score_reference(reference)?;
    let mut indices = Vec::new();
    let mut longest = 0;
    for (ordinal, row) in source.iter().enumerate().skip(FIRST_UNQUALIFIED_ROW) {
        let key = row["hash"].as_str().ok_or_else(bad)?;
        let elapsed = verified_reference[key]["joint_us"]
            .as_u64()
            .ok_or_else(bad)?;
        if (30_000..=55_000).contains(&elapsed) {
            indices.push(ordinal);
            longest = longest.max(elapsed);
            if indices.len() == COUNT {
                break;
            }
        }
    }
    check(indices.len() == COUNT && indices == registration.indices_zero_based)?;
    let selected = indices.iter().map(|&i| &source[i]).collect::<Vec<_>>();
    let subset_sha256 = hex(&hash(&serde_json::to_vec(&selected)?));
    check(subset_sha256 == registration.subset_sha256)?;
    // Derive the registered subset's positions from the already frozen catalog.
    // Evaluation, grants and connections are outside this function.
    let plan = Selection::ScoreFour.authorize(frozen, frozen, bank, Some(catalog))?;
    let mut positions = BTreeMap::<Role, usize>::new();
    let mut cold_reads = BTreeMap::<Role, usize>::new();
    for ordinal in indices {
        let page = plan.pages.get(ordinal).ok_or_else(bad)?;
        page.assemble(|_, object| read_fragment(&hex(&object)))?;
        for entry in &page.positions {
            *positions.entry(entry.role).or_default() += 1;
        }
        for role in Role::ALL {
            *cold_reads.entry(role).or_default() += page.ordered_reads(role).len();
        }
    }
    check(positions == registration.workload.positions_per_role)?;
    check(
        cold_reads
            == registration
                .workload
                .expected_cold_reads_per_page_summed_by_role,
    )?;
    let reserved_wire_bounds = cold_reads
        .iter()
        .filter(|(role, _)| **role != Role::Msi)
        .map(|(&role, &reads)| {
            let commands = u32::try_from(reads + 1).map_err(io::Error::other)?;
            Ok((role, planned_wire_window(commands)?))
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    check(
        reserved_wire_bounds
            .keys()
            .map(|role| cold_reads[role] * LEN)
            .sum::<usize>()
            == registration.workload.expected_remote_cold_payload_bytes,
    )?;
    let duty = (100 * longest).div_ceil(CAP_PERCENT);
    Ok(Preparation {
        addendum_sha256: expected_addendum.into(),
        subset_sha256,
        positions,
        cold_reads,
        reserved_wire_bounds,
        historical_longest_row_us: longest,
        ideal_longest_row_with_duty_us: duty,
        ideal_remaining_cadence_us: GRID_US.saturating_sub(duty),
        hardware_cadence_verified: false,
    })
}
