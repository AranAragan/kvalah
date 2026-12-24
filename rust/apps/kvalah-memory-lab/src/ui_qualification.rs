//! Pure preflight of the separately registered Dioxus qualification.
use crate::{
    LEN, bad, campaign,
    campaign_readiness::PROTOCOL_DOCUMENT,
    check, hash, hex, parse_id, planned_wire_window, short_campaign,
    short_pages::{FROZEN_ROWS, Role, Selection},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, io};

pub const REGISTERED_ADDENDUM: &str =
    "d5c5ab3718fd763364d80491ca00268338b3c91638f69373a356d273b1a58a2a";
pub const MODE: &str = "score-ui-qualification-v1";
pub const EXECUTOR_SCOPE: &str = "mt01-score-ui-qualification-v1";
pub const PROVIDER_SCOPE: &str = "mt01-ui-qualification-read-v1";
pub const CATALOG_FILE: &str = "ui-catalog.json";
pub const SUBSET: &str = "db193f69e715f528569ea8ae4026a53b7e5e96a9b68ecea4386a8ff70d8cc878";
pub const SCOPED_CATALOG: &str = "27af7a1e1bbc8f3eb97b3e4d496eb0343f23bb387a9ab8240949e64a5a0d3a62";
const FIRST_UNQUALIFIED_ROW: usize = 4;
pub(crate) const INDICES: [usize; 32] = [
    7, 8, 12, 14, 15, 19, 20, 22, 23, 24, 25, 26, 27, 29, 30, 31, 34, 38, 39, 40, 41, 43, 45, 49,
    51, 52, 53, 54, 56, 57, 59, 60,
];
pub(crate) const COUNT: usize = INDICES.len();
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
    pub remote_payload_bytes: BTreeMap<Role, usize>,
    pub reserved_wire_bounds: BTreeMap<Role, u64>,
    pub s21_cache_qualification: ExistingS21CacheQualification,
    pub historical_longest_row_us: u64,
    pub ideal_longest_row_with_duty_us: u64,
    pub ideal_remaining_cadence_us: u64,
    pub hardware_cadence_verified: bool,
    pub subset_catalog_sha256: String,
    pub ordered_reads_sha256: BTreeMap<Role, String>,
    #[serde(skip)]
    pub inputs: PreparedInputs,
}

#[derive(Serialize)]
pub struct ExistingS21CacheQualification {
    pub authorized_reads: u32,
    pub wire_reservation_bytes: u64,
    pub accepts_registered_reads: bool,
}

impl ExistingS21CacheQualification {
    fn compare(reads: &[String]) -> io::Result<Self> {
        let authorized_reads = campaign::S21_CACHE_QUALIFICATION_READS;
        Ok(Self {
            authorized_reads,
            wire_reservation_bytes: planned_wire_window(authorized_reads + 1)?,
            accepts_registered_reads: campaign::check_qualification_reads(Role::S21, reads).is_ok(),
        })
    }
}

pub struct PreparedInputs {
    pub rows: Vec<u8>,
    pub scoped_catalog: Vec<u8>,
    pub ordered_reads: BTreeMap<Role, Vec<String>>,
}

fn pinned_reads(role: Role) -> (usize, &'static str) {
    match role {
        Role::Msi => (
            113,
            "458f93bfcefb6789f4c788562419b048083ed909331235e8eac06a879d0c380a",
        ),
        Role::Rog => (
            127,
            "9b04e80db1c1c6e642deacbf6275d1f3af78849198bfa4acb27e6e7f8c8ee49e",
        ),
        Role::Mac => (
            89,
            "b34f4ca1658fb316786f3c60626127aa08d7857d0bb54570214e31fec6482e6f",
        ),
        Role::S21 => (
            105,
            "004ce85b2246224f81dd7f274a444b3572014d837ca3f7c241cf3613853a5470",
        ),
    }
}

pub(crate) fn verify_read_order(role: Role, reads: &[String]) -> io::Result<()> {
    let (count, expected) = pinned_reads(role);
    check(reads.len() == count && hash(&serde_json::to_vec(reads)?) == parse_id(expected)?)
}

pub(crate) fn provider_wire_bound(role: Role) -> io::Result<u64> {
    check(role != Role::Msi)?;
    let (reads, _) = pinned_reads(role);
    planned_wire_window(u32::try_from(reads + 1).map_err(io::Error::other)?)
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
    check(indices == INDICES && indices == registration.indices_zero_based)?;
    let selected = indices.iter().map(|&i| &source[i]).collect::<Vec<_>>();
    let encoded_rows = serde_json::to_vec(&selected)?;
    let subset_sha256 = hex(&hash(&encoded_rows));
    check(subset_sha256 == registration.subset_sha256 && subset_sha256 == SUBSET)?;
    let frozen_catalog = campaign::catalog(catalog)?;
    let page_identities: Vec<_> = indices
        .iter()
        .map(|&ordinal| &frozen_catalog[ordinal])
        .collect();
    let mut scoped_catalog =
        serde_json::to_vec(&serde_json::json!({"pages": page_identities, "schema": 1}))?;
    scoped_catalog.push(b'\n');
    let subset_catalog_sha256 = hex(&hash(&scoped_catalog));
    check(subset_catalog_sha256 == SCOPED_CATALOG)?;
    let plan = Selection::ScoreUiQualificationV1.authorize(
        frozen,
        &encoded_rows,
        bank,
        Some(&scoped_catalog),
    )?;
    let mut positions = BTreeMap::<Role, usize>::new();
    for page in &plan.pages {
        page.assemble(|_, object| read_fragment(&hex(&object)))?;
        for entry in &page.positions {
            *positions.entry(entry.role).or_default() += 1;
        }
    }
    let ordered_reads = Role::ALL
        .into_iter()
        .map(|role| {
            Ok((
                role,
                campaign::schedule(&plan, role, campaign::Cache::Cold)?.fetch,
            ))
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    check(positions == registration.workload.positions_per_role)?;
    let cold_reads: BTreeMap<_, _> = ordered_reads
        .iter()
        .map(|(&role, reads)| (role, reads.len()))
        .collect();
    check(
        cold_reads
            == registration
                .workload
                .expected_cold_reads_per_page_summed_by_role,
    )?;
    let ordered_reads_sha256 = ordered_reads
        .iter()
        .map(|(&role, reads)| {
            verify_read_order(role, reads)?;
            Ok((role, hex(&hash(&serde_json::to_vec(reads)?))))
        })
        .collect::<io::Result<_>>()?;
    let reserved_wire_bounds = cold_reads
        .iter()
        .filter(|(role, _)| **role != Role::Msi)
        .map(|(&role, _)| Ok((role, provider_wire_bound(role)?)))
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    let remote_payload_bytes: BTreeMap<_, _> = reserved_wire_bounds
        .keys()
        .map(|&role| (role, cold_reads[&role] * LEN))
        .collect();
    check(
        remote_payload_bytes.values().sum::<usize>()
            == registration.workload.expected_remote_cold_payload_bytes,
    )?;
    let s21_cache_qualification =
        ExistingS21CacheQualification::compare(&ordered_reads[&Role::S21])?;
    let duty = (100 * longest).div_ceil(CAP_PERCENT);
    Ok(Preparation {
        addendum_sha256: expected_addendum.into(),
        subset_sha256,
        positions,
        cold_reads,
        remote_payload_bytes,
        reserved_wire_bounds,
        s21_cache_qualification,
        historical_longest_row_us: longest,
        ideal_longest_row_with_duty_us: duty,
        ideal_remaining_cadence_us: GRID_US.saturating_sub(duty),
        hardware_cadence_verified: false,
        subset_catalog_sha256,
        ordered_reads_sha256,
        inputs: PreparedInputs {
            rows: encoded_rows,
            scoped_catalog,
            ordered_reads,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_ui_schedule_has_its_own_phone_grant_and_budget() {
        let (required_reads, _) = pinned_reads(Role::S21);
        let registered = vec!["00".repeat(32); required_reads];
        let legacy = ExistingS21CacheQualification::compare(&registered).unwrap();
        assert_eq!(legacy.authorized_reads, 12);
        assert_eq!(legacy.wire_reservation_bytes, 1_135_104);
        assert!(!legacy.accepts_registered_reads);
        assert_eq!(required_reads * LEN, 322_560);
        assert_eq!(
            planned_wire_window(required_reads as u32 + 1).unwrap(),
            1_754_112
        );
        let same_count = &registered[..legacy.authorized_reads as usize];
        assert!(
            !ExistingS21CacheQualification::compare(same_count)
                .unwrap()
                .accepts_registered_reads
        );
    }
}
