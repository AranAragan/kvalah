//! Software gate from a verified fragment read to a page and its CUDA use.
//! Nothing here grants consent, starts a model, opens a product connection,
//! or debits quota. A stand check is readiness, never a physical PASS.
use crate::{
    LEN, bad, campaign, check, hash, hex, parse_id,
    short_pages::{Role, Selection},
    ui_qualification, vector,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io;

const ACCESS_DENIALS: [&str; 4] = [
    "full_source",
    "alternate_path",
    "unrelated_file",
    "wrong_fragment",
];

fn cuda_access_denials<'a>(
    event: &'a Value,
    selection: &Value,
    pid: u32,
) -> io::Result<&'a [Value]> {
    let denials = event["data"]["access_denials"].as_array().ok_or_else(bad)?;
    check(
        pid > 0
            && event["pid"] == pid
            && event["index"] == 0
            && event["mode"] == *selection
            && event["data"]["container"] == true
            && event["data"]["capabilities"] == 0
            && denials.len() == ACCESS_DENIALS.len()
            && ACCESS_DENIALS
                .into_iter()
                .zip(denials)
                .all(|(role, denied)| {
                    denied["role"] == role && denied["source"] == "win32" && denied["code"] == 5
                }),
    )?;
    Ok(denials)
}

pub const LAUNCHER_DENIAL: &str = "isolated_distributed_launcher_unavailable";
/// SHA-256 of the independently retained MT01 CUDA reference, with no labels.
pub const SCORE_REFERENCE: &str =
    "78ef2d86ebda2309c8b18bd49e99feb9f41f9922b6ad9ea65b06d11ee1d40c9a";

pub fn frozen_score_reference(raw: &[u8]) -> io::Result<Value> {
    check(hash(raw) == parse_id(SCORE_REFERENCE)?)?;
    Ok(serde_json::from_slice(raw)?)
}

pub fn frozen_logits(reference: &Value, row: &str, positions: usize) -> io::Result<[f64; 4]> {
    let entry = &reference[row];
    check(entry["hits"] == positions)?;
    let scores: [f64; 4] = serde_json::from_value(entry["logits"]["score-local"].clone())?;
    check(scores.iter().all(|number| number.is_finite()))?;
    Ok(scores)
}

const PAGE0_ROLES: [Role; 7] = [
    Role::Rog,
    Role::Rog,
    Role::Mac,
    Role::Msi,
    Role::Mac,
    Role::Rog,
    Role::Msi,
];

fn deny(detail: &'static str) -> io::Error {
    io::Error::other(detail)
}

fn hex_id(value: &str) -> io::Result<()> {
    parse_id(value).map(|_| ())
}

fn selection_of(proof: &Value) -> io::Result<Selection> {
    match proof["selection"].as_str() {
        Some("score-short") => Ok(Selection::ScoreShort),
        Some("score-short-four") => Ok(Selection::ScoreShortFour),
        Some("score-short-cache-v1") => Ok(Selection::ScoreShortCacheV1),
        Some(ui_qualification::MODE) => Ok(Selection::ScoreUiQualificationV1),
        Some("score-four") => Ok(Selection::ScoreFour),
        _ => Err(bad()),
    }
}

fn generation_of(value: &Value) -> io::Result<&str> {
    let text = value.as_str().ok_or_else(bad)?;
    let parsed = text.parse::<u64>().map_err(|_| bad())?;
    check(parsed > 0 && parsed.to_string() == text)?;
    Ok(text)
}

/// Build the only page list the protected CUDA process is allowed to read.
/// The caller must already have verified the broker signature.
pub fn cuda_bind_bytes(proof: &Value) -> io::Result<Vec<u8>> {
    check(proof["broker"] == true)?;
    let selection = selection_of(proof)?;
    hex_id(proof["route"].as_str().ok_or_else(bad)?)?;
    generation_of(&proof["generation"])?;
    let pages = proof["pages"].as_array().ok_or_else(bad)?;
    check(pages.len() == selection.indices().len())?;
    let catalog = selection
        .catalog_file()
        .map(|_| campaign::proof_catalog(selection, pages))
        .transpose()?;
    let ui = selection == Selection::ScoreUiQualificationV1;
    let mut listed = Vec::with_capacity(pages.len());
    for (ordinal, page) in pages.iter().enumerate() {
        let (source_index, digest, count) = match &catalog {
            Some(pages) => (
                pages[ordinal].source_index,
                pages[ordinal].sha256.as_str(),
                pages[ordinal].positions,
            ),
            None => selection.source_page(ordinal)?,
        };
        let positions = page["positions"].as_array().ok_or_else(bad)?;
        check(
            page["i"] == ordinal
                && page["source_index"] == source_index
                && page["row_digest"] == digest
                && page["bytes"] == count * LEN
                && positions.len() == count,
        )?;
        let mut roles = Vec::with_capacity(count);
        for (index, position) in positions.iter().enumerate() {
            check(position["position"] == index)?;
            hex_id(position["object"].as_str().ok_or_else(bad)?)?;
            let role: Role = serde_json::from_value(position["role"].clone()).map_err(|_| bad())?;
            roles.push(role);
        }
        if source_index == 0 {
            check(roles.as_slice() == PAGE0_ROLES.as_slice())?;
        }
        let mut item = json!({"digest": digest, "bytes": count * LEN});
        if ui {
            item["row"] = page["row"].clone();
            item["source_index"] = json!(source_index);
        }
        listed.push(item);
    }
    Ok(serde_json::to_vec(&json!({
        "schema": if ui { 2 } else { 1 },
        "grants": false,
        "model_started_by_bind": false,
        "opens_connection": false,
        "quota_debited": false,
        "generation": proof["generation"],
        "route": proof["route"],
        "selection": proof["selection"],
        "pages": listed,
    }))?)
}

/// Confirm the bytes about to be applied are exactly the bound pages.
pub fn verify_cuda_bind(bind: &[u8], pages: &[Vec<u8>]) -> io::Result<()> {
    check(bind.len() <= 16 * 1024)?;
    let value: Value = serde_json::from_slice(bind)?;
    let selection = selection_of(&value)?;
    check(
        pages.len() == selection.indices().len() && (selection.is_campaign() || bind.len() <= 8192),
    )?;
    let listed = value["pages"].as_array().ok_or_else(bad)?;
    let ui = selection == Selection::ScoreUiQualificationV1;
    check(
        value["schema"] == if ui { 2 } else { 1 }
            && value["grants"] == false
            && value["model_started_by_bind"] == false
            && value["opens_connection"] == false
            && value["quota_debited"] == false
            && listed.len() == pages.len(),
    )?;
    generation_of(&value["generation"])?;
    hex_id(value["route"].as_str().ok_or_else(bad)?)?;
    let mut identities = Vec::new();
    for (ordinal, (item, page)) in listed.iter().zip(pages).enumerate() {
        let (fragments, trailing) = page.as_chunks::<LEN>();
        check(
            trailing.is_empty()
                && !fragments.is_empty()
                && item["bytes"] == page.len()
                && item["digest"] == hex(&hash(page)),
        )?;
        for fragment in fragments {
            vector(fragment, &hash(fragment))?;
        }
        if ui {
            let source_index = selection.indices()[ordinal];
            check(item["source_index"] == source_index && fragments.len() <= 192)?;
            identities.push(campaign::PageIdentity {
                positions: fragments.len(),
                row: item["row"].as_str().ok_or_else(bad)?.into(),
                sha256: item["digest"].as_str().ok_or_else(bad)?.into(),
                source_index,
            });
        }
    }
    if ui {
        campaign::verify_catalog_identities(selection, identities)?;
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
pub struct PageUse {
    pub bound: bool,
    pub quota_debited: bool,
    pub model_started: bool,
    pub connection_opened: bool,
}

#[derive(Clone, Debug)]
pub struct VerifiedRead {
    pub role: Role,
    pub object: String,
    pub generation: String,
    pub bytes: usize,
}

#[derive(Clone, Debug)]
pub struct CudaObservation {
    pub generation: String,
    pub route: String,
    pub selection: Selection,
    pub row: usize,
    pub source_index: usize,
    pub row_hash: String,
    pub digest: String,
    pub read_bytes: usize,
    pub hits: usize,
    pub page_tensor_device: String,
    pub compute_device: String,
    pub logits: Vec<f64>,
}

/// Bind one CUDA observation to the signed page and the fragment reads that built it.
/// An ambiguous or mismatched page is not a CUDA admission.
pub fn admit_cuda_use(
    proof: &Value,
    reads: &[VerifiedRead],
    observation: &CudaObservation,
) -> io::Result<PageUse> {
    cuda_bind_bytes(proof)?;
    verified_cuda_use(proof, reads, observation)
}

fn verified_cuda_use(
    proof: &Value,
    reads: &[VerifiedRead],
    observation: &CudaObservation,
) -> io::Result<PageUse> {
    check(proof["broker"] == true && proof["generation"] == observation.generation)?;
    check(proof["route"] == observation.route)?;
    let selection = selection_of(proof)?;
    check(selection == observation.selection)?;
    let pages = proof["pages"].as_array().ok_or_else(bad)?;
    check(pages.len() == selection.indices().len())?;
    let mut matched = pages.iter().filter(|page| page["i"] == observation.row);
    let page = matched.next().ok_or_else(bad)?;
    check(matched.next().is_none())?;
    let (source_index, digest, count) = if selection.catalog_file().is_some() {
        let source_index = *selection.indices().get(observation.row).ok_or_else(bad)?;
        let digest = page["row_digest"].as_str().ok_or_else(bad)?;
        let count = page["positions"].as_array().ok_or_else(bad)?.len();
        (source_index, digest, count)
    } else {
        selection.source_page(observation.row)?
    };
    check(
        page["source_index"] == source_index
            && observation.source_index == source_index
            && page["row"] == observation.row_hash
            && page["row_digest"] == digest
            && observation.digest == digest
            && page["bytes"] == observation.read_bytes
            && observation.read_bytes == count * LEN
            && observation.hits == count
            && observation.hits * LEN == observation.read_bytes
            && observation.page_tensor_device == "cuda:0"
            && observation.compute_device == "cuda:0"
            && observation.logits.len() == 4
            && observation.logits.iter().all(|value| value.is_finite()),
    )?;
    let positions = page["positions"].as_array().ok_or_else(bad)?;
    check(positions.len() == count)?;
    for (index, position) in positions.iter().enumerate() {
        let role: Role = serde_json::from_value(position["role"].clone()).map_err(|_| bad())?;
        let object = position["object"].as_str().ok_or_else(bad)?;
        hex_id(object)?;
        check(position["position"] == index && position["read"]["object"] == object)?;
        let mut found = reads.iter().filter(|read| {
            read.role == role && read.object == object && read.generation == observation.generation
        });
        let read = found
            .next()
            .ok_or_else(|| deny("CUDA page is not bound to a verified fragment read"))?;
        check(found.next().is_none() && read.bytes == LEN)?;
    }
    Ok(PageUse {
        bound: true,
        quota_debited: false,
        model_started: false,
        connection_opened: false,
    })
}

pub(crate) fn verify_consumed_fragment(page: &Value, record: &Value) -> io::Result<()> {
    let first = &page["positions"][0];
    let read = &record["fragment_read"];
    check(
        first["position"] == 0
            && read["position"] == first["position"]
            && read["offset"] == 0
            && read["bytes"] == LEN
            && read["sha256"] == first["object"],
    )?;
    let tick = |value: &Value| generation_of(value)?.parse::<u64>().map_err(|_| bad());
    let read_started = tick(&read["started_ns"])?;
    let read_finished = tick(&read["finished_ns"])?;
    let kernel_started = tick(&record["kernel_started_ns"])?;
    let kernel_finished = tick(&record["kernel_finished_ns"])?;
    check(
        read_started <= read_finished
            && read_finished <= kernel_started
            && kernel_started < kernel_finished,
    )
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScoredRows {
    pub session: String,
    pub pid: u32,
    pub rows: Vec<Value>,
    pub terminal: Value,
    pub frames: Vec<Value>,
}

impl ScoredRows {
    pub(crate) fn kernel_intervals_ns(&self) -> io::Result<Vec<(u64, u64)>> {
        let tick = |value: &Value| generation_of(value)?.parse::<u64>().map_err(|_| bad());
        let spans = self
            .rows
            .iter()
            .map(|row| {
                Ok((
                    tick(&row["kernel_started_ns"])?,
                    tick(&row["kernel_finished_ns"])?,
                ))
            })
            .collect::<io::Result<Vec<_>>>()?;
        check(
            !spans.is_empty()
                && spans.iter().all(|&(start, end)| start < end)
                && spans.windows(2).all(|pair| pair[0].1 <= pair[1].0),
        )?;
        Ok(spans)
    }

    pub fn verified_cuda_denials(
        &self,
        frame_key: &str,
        selection: &Value,
    ) -> io::Result<&'static [&'static str]> {
        check(self.frames.first().and_then(|frame| frame["key"].as_str()) == Some(frame_key))?;
        self.verify_frames()?;
        let first = self.frames.first().ok_or_else(bad)?;
        let raw = STANDARD
            .decode(first["receipt"].as_str().ok_or_else(bad)?)
            .map_err(|_| bad())?;
        let signed: Value = serde_json::from_slice(&raw)?;
        cuda_access_denials(&signed["payload"]["data"], selection, self.pid)?;
        Ok(&ACCESS_DENIALS)
    }

    pub fn verify_frames(&self) -> io::Result<()> {
        check(self.frames.len() == self.rows.len() + 2)?;
        let public = self
            .frames
            .first()
            .and_then(|frame| frame["key"].as_str())
            .ok_or_else(bad)?;
        let key_bytes = STANDARD.decode(public).map_err(|_| bad())?;
        check(key_bytes.len() == 32)?;
        let key = UnparsedPublicKey::new(&ED25519, key_bytes);
        for (seq, frame) in self.frames.iter().enumerate() {
            check(frame["key"] == public)?;
            let receipt = STANDARD
                .decode(frame["receipt"].as_str().ok_or_else(bad)?)
                .map_err(|_| bad())?;
            let signature = STANDARD
                .decode(frame["signature"].as_str().ok_or_else(bad)?)
                .map_err(|_| bad())?;
            key.verify(&receipt, &signature).map_err(|_| bad())?;
            let signed: Value = serde_json::from_slice(&receipt)?;
            check(
                signed["session"] == self.session
                    && signed["payload"]["role"] == "evaluate"
                    && signed["payload"]["seq"] == seq,
            )?;
            let event = &signed["payload"]["data"];
            if seq == 0 {
                check(
                    event["index"] == 0
                        && event["pid"] == self.pid
                        && event["data"]["container"] == true,
                )?;
            } else if let Some(row) = self.rows.get(seq - 1) {
                check(event["index"] == seq && event["pid"] == self.pid && &event["data"] == row)?;
            } else {
                check(event["terminal"] == self.terminal)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CudaReceiptAnchor {
    pub receipt_sha256: String,
    pub generation: String,
    pub desktop: String,
    pub route: String,
    pub selection: Selection,
    pub reference: String,
    pub frame_key: String,
}

#[derive(Serialize)]
pub struct CudaDenialObservation {
    pub receipt_sha256: String,
    pub generation: String,
    pub pid: u32,
    pub rows: usize,
    pub verified_win32_access_denials: &'static [&'static str],
}

/// Keep the persisted receipt identity shared by the supervisor and replay.
pub fn receipt_format(selection: Selection, accepted: bool) -> &'static str {
    match (selection, accepted) {
        (Selection::ScoreFour, true) => "kvalah.mt013.campaign-accepted/1",
        (Selection::ScoreFour, false) => "kvalah.mt013.campaign-observed/1",
        (Selection::ScoreUiQualificationV1, true) => "kvalah.mt013.ui-qualification-accepted/1",
        (Selection::ScoreUiQualificationV1, false) => "kvalah.mt013.ui-qualification-observed/1",
        (Selection::ScoreShortCacheV1, true) => "kvalah.mt013.cache-qualification-accepted/1",
        (Selection::ScoreShortCacheV1, false) => "kvalah.mt013.cache-qualification-observed/1",
        (Selection::ScoreShort | Selection::ScoreShortFour, true) => {
            "kvalah.mt012.short-accepted/1"
        }
        (Selection::ScoreShort | Selection::ScoreShortFour, false) => {
            "kvalah.mt012.short-observed/1"
        }
    }
}

pub(crate) fn anchored_cuda_receipt(
    raw: &[u8],
    expected: &CudaReceiptAnchor,
) -> io::Result<(String, ScoredRows)> {
    let digest = hex(&hash(raw));
    check(digest == expected.receipt_sha256)?;
    hex_id(&expected.desktop)?;
    hex_id(&expected.route)?;
    hex_id(&expected.reference)?;
    let receipt: Value = serde_json::from_slice(raw)?;
    let binding = &receipt["binding"];
    let selection = serde_json::to_value(expected.selection)?;
    check(
        receipt["format"] == receipt_format(expected.selection, true)
            && receipt["accepted_at"]
                .as_u64()
                .is_some_and(|stamp| stamp > 0)
            && receipt["reference"] == expected.reference
            && generation_of(&binding["generation"])? == expected.generation
            && binding["selection"] == selection
            && binding["desktop"] == expected.desktop
            && binding["route"] == expected.route,
    )?;
    if expected.selection.catalog_file().is_some() {
        check(
            binding["input"] == expected.selection.input()
                && binding["protocol"] == crate::short_pages::PROTOCOL,
        )?;
        hex_id(receipt["page_seal"].as_str().ok_or_else(bad)?)?;
    }
    let scored: ScoredRows = serde_json::from_value(receipt["scored"].clone())?;
    check(
        scored.rows.len() == expected.selection.indices().len()
            && scored.terminal["steps"] == scored.rows.len()
            && scored.terminal["pid"] == scored.pid
            && scored.terminal["frozen"] == true,
    )?;
    scored.verified_cuda_denials(&expected.frame_key, &selection)?;
    Ok((digest, scored))
}

/// Reconstruct CUDA startup denials from a previously accepted receipt.
pub fn verify_cuda_receipt_denials(
    raw: &[u8],
    expected: &CudaReceiptAnchor,
) -> io::Result<CudaDenialObservation> {
    let (digest, scored) = anchored_cuda_receipt(raw, expected)?;
    Ok(CudaDenialObservation {
        receipt_sha256: digest,
        generation: expected.generation.clone(),
        pid: scored.pid,
        rows: scored.rows.len(),
        verified_win32_access_denials: &ACCESS_DENIALS,
    })
}

#[derive(Serialize)]
pub struct UiTimingBound {
    pub receipt_sha256: String,
    pub generation: String,
    pub kernel_intervals: usize,
    pub work_duration_ns: u64,
    pub scoring_span_ns: u64,
    pub required_scheduled_events: u64,
    pub minimum_scheduled_span_ns: u64,
    pub best_case_scheduled_events: u64,
    pub zero_delay_consecutive_grid_capacity: u64,
    pub insufficient_even_with_zero_input_latency: bool,
}

const UI_STEP_NS: u64 = 250_000_000;

fn ui_capacity(spans: &[(u64, u64)]) -> io::Result<(u64, u64, u64)> {
    let first = spans.first().ok_or_else(bad)?.0;
    let last = spans.last().ok_or_else(bad)?.1;
    check(
        spans.iter().all(|&(start, end)| start < end)
            && spans.windows(2).all(|pair| pair[0].1 <= pair[1].0),
    )?;
    let work: u64 = spans.iter().map(|(start, end)| end - start).sum();
    let span = last.checked_sub(first).ok_or_else(bad)?;
    let per_interval: u64 = spans
        .iter()
        .map(|(start, end)| 1 + (end - start) / UI_STEP_NS)
        .sum();
    // A necessary bound. Separate kernel intervals may have incompatible phases
    // on the grid, and measurement uncertainty or real input latency lowers it.
    let best_case = (1 + span / UI_STEP_NS).min(per_interval).min(40);
    Ok((work, span, best_case))
}

// Each interval's first or last eligible grid index changes only at its
// boundary residue. Between those residues all possible phases give the same
// answer. Count successive ticks across intervals without counting a gap.
fn consecutive_ui_ticks(spans: &[(u64, u64)]) -> u64 {
    let phases = std::iter::once(0).chain(
        spans
            .iter()
            .flat_map(|&(start, end)| [start % UI_STEP_NS, ((end % UI_STEP_NS) + 1) % UI_STEP_NS]),
    );
    phases
        .map(|phase| {
            let mut current = None::<(u64, u64)>;
            let mut longest = 0;
            for (start, end) in spans {
                let Some(end) = end.checked_sub(phase) else {
                    continue;
                };
                let first = start.saturating_sub(phase).div_ceil(UI_STEP_NS);
                let last = end / UI_STEP_NS;
                if first > last {
                    continue;
                }
                let beginning = match current {
                    Some((beginning, end)) if first <= end + 1 => beginning,
                    _ => first,
                };
                current = Some((beginning, last));
                longest = longest.max(last - beginning + 1);
            }
            longest
        })
        .max()
        .unwrap_or(0)
        .min(40)
}

#[derive(Serialize)]
pub struct ScoreReproduction {
    pub receipt_sha256: String,
    pub generation: String,
    pub selection: Selection,
    pub matched_pages: usize,
    pub matched_scores: usize,
    pub matched_choices: usize,
    pub quality_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub predictions_sha256: Option<String>,
}

/// Verifies a bounded qualification against the frozen closed scores.
pub fn verify_qualification_scores(
    raw: &[u8],
    expected: &CudaReceiptAnchor,
    reference: &[u8],
    catalog: Option<&[u8]>,
) -> io::Result<ScoreReproduction> {
    check(!expected.selection.is_campaign() && expected.reference == SCORE_REFERENCE)?;
    let (receipt_sha256, scored) = anchored_cuda_receipt(raw, expected)?;
    review_score_rows(expected.selection, &scored.rows, reference, catalog)?;
    Ok(reproduction(
        expected,
        receipt_sha256,
        scored.rows.len(),
        None,
    ))
}

/// Verify the frozen full-arm rows and the file bound to the signed CUDA terminal.
pub fn verify_campaign_scores(
    raw: &[u8],
    expected: &CudaReceiptAnchor,
    reference: &[u8],
    catalog: &[u8],
    predictions: &[u8],
) -> io::Result<ScoreReproduction> {
    check(expected.selection == Selection::ScoreFour && expected.reference == SCORE_REFERENCE)?;
    let (receipt_sha256, scored) = anchored_cuda_receipt(raw, expected)?;
    review_score_rows(expected.selection, &scored.rows, reference, Some(catalog))?;
    let predicted = verify_campaign_predictions(&scored, predictions)?;
    Ok(reproduction(
        expected,
        receipt_sha256,
        scored.rows.len(),
        Some(predicted),
    ))
}

fn reproduction(
    expected: &CudaReceiptAnchor,
    receipt_sha256: String,
    matched_pages: usize,
    predictions_sha256: Option<String>,
) -> ScoreReproduction {
    ScoreReproduction {
        receipt_sha256,
        generation: expected.generation.clone(),
        selection: expected.selection,
        matched_pages,
        matched_scores: matched_pages * 4,
        matched_choices: matched_pages,
        quality_status: "QUALITY_GAIN_NOT_DEMONSTRATED",
        predictions_sha256,
    }
}

fn verify_campaign_predictions(scored: &ScoredRows, raw: &[u8]) -> io::Result<String> {
    let digest = hex(&hash(raw));
    check(scored.terminal["outputs"]["predictions.json"] == digest)?;
    let output = crate::pilot_score::parse_unique_json(raw)?;
    check(
        output
            .as_object()
            .is_some_and(|map| map.len() == scored.rows.len()),
    )?;
    for row in &scored.rows {
        let row_hash = row["row_hash"].as_str().ok_or_else(bad)?;
        let entry = &output[row_hash];
        let logits = &entry["logits"];
        let scores: [f64; 4] = serde_json::from_value(logits["score-four"].clone())?;
        let authenticated: [f64; 4] = serde_json::from_value(row["logits"].clone())?;
        check(
            logits.as_object().is_some_and(|map| map.len() == 1)
                && entry["hits"] == row["hits"]
                && entry["joint_us"].as_u64().is_some()
                && scores == authenticated,
        )?;
    }
    // Each vector has the same complete, ordered scores as the frozen reference.
    // Applying the frozen first-maximum selection therefore reproduces each choice.
    Ok(digest)
}

fn review_score_rows(
    selection: Selection,
    rows: &[Value],
    reference: &[u8],
    catalog: Option<&[u8]>,
) -> io::Result<()> {
    check(rows.len() == selection.indices().len())?;
    let ordered_catalog = selection.catalog_file().is_some();
    let catalog = if ordered_catalog {
        Some(crate::campaign::catalog_for(
            selection,
            catalog.ok_or_else(bad)?,
        )?)
    } else {
        catalog.map(crate::campaign::catalog).transpose()?
    };
    let reference = frozen_score_reference(reference)?;
    for (ordinal, (&index, row)) in selection.indices().iter().zip(rows).enumerate() {
        let pinned = catalog
            .as_ref()
            .map(|pages| &pages[if ordered_catalog { ordinal } else { index }]);
        let (source_index, digest, hits) = if ordered_catalog {
            let page = pinned.ok_or_else(bad)?;
            (page.source_index, page.sha256.as_str(), page.positions)
        } else {
            selection.source_page(ordinal)?
        };
        let row_hash = row["row_hash"].as_str().ok_or_else(bad)?;
        if let Some(pinned) = pinned {
            check(pinned.row == row_hash && pinned.sha256 == digest && pinned.positions == hits)?;
        }
        let values: [f64; 4] = serde_json::from_value(row["logits"].clone())?;
        check(
            row["row"] == ordinal
                && row["source_index"] == source_index
                && row["digest"] == digest
                && row["hits"] == hits
                && row["read_bytes"] == hits * LEN
                && row["compute_device"] == "cuda:0"
                && row["page_tensor_device"] == "cuda:0"
                && values == frozen_logits(&reference, row_hash, hits)?,
        )?;
    }
    Ok(())
}

/// Computes a feasibility bound from authenticated CUDA intervals in one session.
pub fn verify_ui_timing_bound(
    raw: &[u8],
    expected: &CudaReceiptAnchor,
) -> io::Result<UiTimingBound> {
    let (receipt_sha256, scored) = anchored_cuda_receipt(raw, expected)?;
    let spans = scored.kernel_intervals_ns()?;
    let (work_duration_ns, scoring_span_ns, best_case_scheduled_events) = ui_capacity(&spans)?;
    let zero_delay_consecutive_grid_capacity = consecutive_ui_ticks(&spans);
    Ok(UiTimingBound {
        receipt_sha256,
        generation: expected.generation.clone(),
        kernel_intervals: spans.len(),
        work_duration_ns,
        scoring_span_ns,
        required_scheduled_events: 32,
        minimum_scheduled_span_ns: 7_750_000_000,
        best_case_scheduled_events,
        zero_delay_consecutive_grid_capacity,
        insufficient_even_with_zero_input_latency: zero_delay_consecutive_grid_capacity < 32,
    })
}

/// Receives observations from the contained child through the Desktop's signed
/// frame producer. An ordinal comes from that producer, never from the row.
pub struct ScoreFrames {
    proof: Value,
    generation: String,
    route: String,
    selection: Selection,
    references: Vec<[f64; 4]>,
    result: ScoredRows,
    closed: bool,
}

impl ScoreFrames {
    pub fn new(proof: Value, references: Vec<[f64; 4]>) -> io::Result<Self> {
        cuda_bind_bytes(&proof)?;
        let generation = generation_of(&proof["generation"])?.to_owned();
        let route = proof["route"].as_str().ok_or_else(bad)?.to_owned();
        let selection = selection_of(&proof)?;
        check(
            references.len() == selection.indices().len()
                && references.iter().flatten().all(|score| score.is_finite()),
        )?;
        Ok(Self {
            proof,
            generation,
            route,
            selection,
            references,
            result: ScoredRows {
                session: String::new(),
                pid: 0,
                rows: Vec::new(),
                terminal: Value::Null,
                frames: Vec::new(),
            },
            closed: false,
        })
    }

    pub fn observe(&mut self, seq: u32, session: &str, data: &Value) -> io::Result<()> {
        let ordinal = seq as usize;
        check(!self.closed && self.result.terminal.is_null())?;
        if seq == 0 {
            let event = data;
            let pid = event["pid"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .ok_or_else(bad)?;
            check(self.result.pid == 0 && !session.is_empty())?;
            cuda_access_denials(event, &self.proof["selection"], pid)?;
            self.result.session = session.into();
            self.result.pid = pid;
            return Ok(());
        }
        check(
            self.result.pid > 0
                && self.result.session == session
                && ordinal == self.result.rows.len() + 1,
        )?;
        if let Some(reference) = self.references.get(ordinal - 1) {
            let event = data;
            let record = &event["data"];
            check(
                event["pid"] == self.result.pid
                    && event["index"] == seq
                    && event["mode"] == self.proof["selection"]
                    && data.get("terminal").is_none(),
            )?;
            let text = |field: &str| record[field].as_str().map(str::to_owned).ok_or_else(bad);
            let number = |field: &str| {
                record[field]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(bad)
            };
            let seen = CudaObservation {
                generation: self.generation.clone(),
                route: self.route.clone(),
                selection: self.selection,
                row: number("row")?,
                source_index: number("source_index")?,
                row_hash: text("row_hash")?,
                digest: text("digest")?,
                read_bytes: number("read_bytes")?,
                hits: number("hits")?,
                page_tensor_device: text("page_tensor_device")?,
                compute_device: text("compute_device")?,
                logits: serde_json::from_value(record["logits"].clone())?,
            };
            check(seen.row == ordinal - 1 && seen.logits == reference.as_slice())?;
            let page = &self.proof["pages"][seen.row];
            let mut objects = std::collections::BTreeSet::new();
            let mut reads = Vec::new();
            for position in page["positions"].as_array().ok_or_else(bad)? {
                let role = serde_json::from_value(position["role"].clone())?;
                let object = position["read"]["object"]
                    .as_str()
                    .ok_or_else(bad)?
                    .to_owned();
                if role == Role::Msi {
                    check(position["read"]["local_verified"] == true)?;
                }
                // The isolated broker has verified an entire fixed-size vector per position.
                let bytes = LEN;
                if objects.insert((role, object.clone())) {
                    reads.push(VerifiedRead {
                        role,
                        object,
                        generation: self.generation.clone(),
                        bytes,
                    });
                }
            }
            verified_cuda_use(&self.proof, &reads, &seen)?;
            verify_consumed_fragment(page, record)?;
            self.result.rows.push(record.clone());
            return Ok(());
        }

        let end = &data["terminal"];
        check(
            end["frozen"] == true
                && end["pid"] == self.result.pid
                && end["steps"] == self.references.len(),
        )?;
        hex_id(
            end["outputs"]["predictions.json"]
                .as_str()
                .ok_or_else(bad)?,
        )?;
        self.result.terminal = end.clone();
        Ok(())
    }

    pub fn close(&mut self, seq: u32, session: &str) -> io::Result<()> {
        check(
            !self.closed
                && !self.result.terminal.is_null()
                && self.result.session == session
                && self.result.rows.len() == self.references.len()
                && seq as usize == self.references.len() + 2,
        )?;
        self.closed = true;
        Ok(())
    }

    pub fn signed_frame(&mut self, envelope: Value) {
        self.result.frames.push(envelope);
    }

    pub fn finish(self) -> io::Result<ScoredRows> {
        check(self.closed)?;
        self.result.verify_frames()?;
        Ok(self.result)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct NodeExpect {
    pub role: Role,
    pub device_present: bool,
    pub artifact_present: bool,
    pub contract_compatible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Gap {
    pub role: String,
    pub missing: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ConfigReport {
    pub kind: &'static str,
    pub physical: &'static str,
    pub granted: bool,
    pub model_started: bool,
    pub product_connection_opened: bool,
    pub quota_debited: bool,
    pub missing: Vec<Gap>,
}

/// Configuration check. It never grants, starts, connects, or debits.
pub fn check_configuration(nodes: &[NodeExpect]) -> ConfigReport {
    let mut missing = Vec::new();
    if nodes.is_empty() {
        missing.push(Gap {
            role: "roster".into(),
            missing: "roster".into(),
        });
    }
    let mut seen = Vec::new();
    for node in nodes {
        let role = node.role.name();
        if seen.contains(&role) {
            missing.push(Gap {
                role: role.into(),
                missing: "roster".into(),
            });
            continue;
        }
        seen.push(role);
        for (present, kind) in [
            (node.device_present, "device"),
            (node.artifact_present, "artifact"),
            (node.contract_compatible, "contract"),
        ] {
            if !present {
                missing.push(Gap {
                    role: role.into(),
                    missing: kind.into(),
                });
            }
        }
    }
    missing.sort();
    ConfigReport {
        kind: "stand-readiness",
        physical: "NOT_RUN",
        granted: false,
        model_started: false,
        product_connection_opened: false,
        quota_debited: false,
        missing,
    }
}

pub fn check_configuration_manifest(manifest: &Value) -> ConfigReport {
    let Some(devices) = manifest["devices"]
        .as_array()
        .filter(|devices| !devices.is_empty())
    else {
        return check_configuration(&[]);
    };
    let mut known = Vec::new();
    let mut malformed = Vec::new();
    for device in devices {
        let value = &device["role"];
        if let Ok(role) = serde_json::from_value::<Role>(value.clone()) {
            known.push(NodeExpect {
                role,
                device_present: device["device_present"] == true,
                artifact_present: device["artifact_present"] == true,
                contract_compatible: device["contract_compatible"] == true,
            });
        } else {
            malformed.push(Gap {
                role: match value {
                    Value::Null => "unknown".into(),
                    Value::String(name) => name.clone(),
                    Value::Bool(_) | Value::Number(_) => value.to_string(),
                    Value::Array(_) | Value::Object(_) => "unknown".into(),
                },
                missing: "roster".into(),
            });
        }
    }
    let mut report = check_configuration(&known);
    if known.is_empty() {
        report.missing.clear();
    }
    report.missing.extend(malformed);
    report.missing.sort();
    report
}

#[derive(Clone, Debug)]
pub struct Portion {
    pub mode: String,
    pub rows: usize,
    pub runs: u32,
    pub ordered: bool,
    pub isolation_proven: bool,
    pub verified_cache_rows: u32,
    pub separate_quota: bool,
    pub generation: u64,
    pub previous_generation: Option<u64>,
    pub identity_proven: bool,
    pub receipt_fresh: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortionDecision {
    pub portion_prepared: bool,
    pub full_run_allowed: bool,
    pub full_run_started: bool,
    pub launcher_denial: &'static str,
    pub reason: &'static str,
}

fn portion(prepared: bool, reason: &'static str) -> PortionDecision {
    PortionDecision {
        portion_prepared: prepared,
        full_run_allowed: false,
        full_run_started: false,
        launcher_denial: LAUNCHER_DENIAL,
        reason,
    }
}

/// Prepare one bounded short portion. The 128-row launcher denial stays in place.
pub fn assess_portion(request: &Portion) -> PortionDecision {
    if request.runs != 1 {
        return portion(false, "series");
    }
    if request.rows >= 128 {
        return portion(false, "full-run");
    }
    let Ok(selection) = Selection::parse(&request.mode, request.rows) else {
        return portion(false, "row-count");
    };
    if selection == Selection::ScoreUiQualificationV1 {
        return portion(false, "ui-qualification-requires-separate-authority");
    }
    if !request.ordered {
        return portion(false, "unordered");
    }
    if !request.isolation_proven {
        return portion(false, "isolation");
    }
    if selection.cache(request.verified_cache_rows).is_err() {
        return portion(false, "cache");
    }
    if !request.separate_quota {
        return portion(false, "quota");
    }
    if request.generation == 0
        || (selection == Selection::ScoreShortCacheV1 && request.previous_generation.is_none())
        || request
            .previous_generation
            .is_some_and(|previous| previous == 0 || request.generation == previous)
    {
        return portion(false, "generation");
    }
    if !request.identity_proven {
        return portion(false, "identity");
    }
    if !request.receipt_fresh {
        return portion(false, "stale");
    }
    portion(true, "prepared")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };

    fn frame_signer() -> Ed25519KeyPair {
        let private = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Ed25519KeyPair::from_pkcs8(private.as_ref()).unwrap()
    }

    fn signed_test_frame(
        signer: &Ed25519KeyPair,
        session: &str,
        seq: usize,
        content: &Value,
    ) -> Value {
        let receipt = serde_json::to_vec(&json!({"session":session,
            "payload":{"seq":seq,"role":"evaluate","data":content}}))
        .unwrap();
        json!({"key":STANDARD.encode(signer.public_key().as_ref()),
            "signature":STANDARD.encode(signer.sign(&receipt).as_ref()),
            "receipt":STANDARD.encode(receipt)})
    }

    #[test]
    fn full_prediction_file_must_match_the_signed_terminal_and_rows() -> io::Result<()> {
        let row = "a".repeat(64);
        let mut scored = ScoredRows {
            session: "fixture".into(),
            pid: 27,
            rows: vec![json!({"row_hash":row,"hits":7,"logits":[4.0,4.0,2.0,1.0]})],
            terminal: Value::Null,
            frames: Vec::new(),
        };
        let valid = json!({
            &row: {"hits":7,"joint_us":43,"logits":{"score-four":[4.0,4.0,2.0,1.0]}}
        });
        let terminal = |bytes: &[u8]| json!({"outputs":{"predictions.json":hex(&hash(bytes))}});
        let raw = serde_json::to_vec(&valid)?;
        scored.terminal = terminal(&raw);
        assert_eq!(
            verify_campaign_predictions(&scored, &raw)?,
            hex(&hash(&raw))
        );
        assert!(verify_campaign_predictions(&scored, b"{}").is_err());
        for changed in [
            json!({}),
            json!({&row:{"hits":8,"joint_us":43,"logits":{"score-four":[4.0,4.0,2.0,1.0]}}}),
            json!({&row:{"hits":7,"joint_us":43,"logits":{"score-four":[4.0,4.0,2.0,0.0]}}}),
            json!({&row:{"hits":7,"joint_us":43,"logits":{"score-local":[4.0,4.0,2.0,1.0]}}}),
        ] {
            let forged = serde_json::to_vec(&changed)?;
            scored.terminal = terminal(&forged);
            assert!(verify_campaign_predictions(&scored, &forged).is_err());
        }
        let duplicate = format!("{{\"{row}\":null,\"{row}\":{}}}", valid[&row]);
        scored.terminal = terminal(duplicate.as_bytes());
        assert!(verify_campaign_predictions(&scored, duplicate.as_bytes()).is_err());
        Ok(())
    }

    #[test]
    fn ui_timing_bound_preserves_cadence_and_excludes_gaps() -> io::Result<()> {
        assert_eq!(
            ui_capacity(&[(1, 453_000_001)])?,
            (453_000_000, 453_000_000, 2)
        );
        assert_eq!(ui_capacity(&[(1, 7_750_000_001)])?.2, 32);
        assert_eq!(
            ui_capacity(&[(1, 453_000_001), (10_000_000_001, 10_453_000_001)])?.2,
            4
        );
        assert!(ui_capacity(&[(1, 10), (7, 12)]).is_err());
        Ok(())
    }

    #[test]
    fn ui_grid_requires_one_phase_and_consecutive_ticks() -> io::Result<()> {
        let incompatible = [(1, 20_000_000), (300_000_000, 320_000_000)];
        assert_eq!(ui_capacity(&incompatible)?.2, 2);
        assert_eq!(consecutive_ui_ticks(&incompatible), 1);

        let aligned = [
            (1, 20_000_001),
            (259_000_000, 271_000_000),
            (520_000_001, 525_000_001),
        ];
        assert_eq!(consecutive_ui_ticks(&aligned), 3);
        let separated = [(1, 453_000_001), (10_000_000_001, 10_453_000_001)];
        assert_eq!(ui_capacity(&separated)?.2, 4);
        assert_eq!(consecutive_ui_ticks(&separated), 2);

        assert_eq!(consecutive_ui_ticks(&[(12, 7_750_000_012)]), 32);
        assert_eq!(consecutive_ui_ticks(&[(12, 7_750_000_011)]), 31);
        assert_eq!(
            consecutive_ui_ticks(&[(u64::MAX - 10_000_000_000, u64::MAX)]),
            40
        );
        Ok(())
    }

    fn finite() -> Vec<u8> {
        vec![0; LEN]
    }

    fn proof_one(objects: &[&str]) -> Value {
        let (source_index, digest, count) = Selection::ScoreShort.source_page(0).unwrap();
        let positions: Vec<_> = objects
            .iter()
            .enumerate()
            .map(|(position, object)| {
                json!({
                    "position": position,
                    "role": PAGE0_ROLES[position],
                    "object": object,
                    "read": {"object": object},
                })
            })
            .collect();
        assert_eq!(positions.len(), count);
        json!({
            "broker": true,
            "generation": "7",
            "route": "ab".repeat(32),
            "selection": "score-short",
            "pages": [{
                "i": 0,
                "source_index": source_index,
                "row": "cd".repeat(32),
                "row_digest": digest,
                "bytes": count * LEN,
                "positions": positions,
            }],
        })
    }

    fn objects() -> Vec<String> {
        (0..7)
            .map(|index| format!("{index:02x}{}", "11".repeat(31)))
            .collect()
    }

    fn ready_portion() -> Portion {
        Portion {
            mode: "score-short".into(),
            rows: 1,
            runs: 1,
            ordered: true,
            isolation_proven: true,
            verified_cache_rows: 0,
            separate_quota: true,
            generation: 4,
            previous_generation: Some(u64::MAX),
            identity_proven: true,
            receipt_fresh: true,
        }
    }

    fn bind_for(page: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "schema": 1,
            "grants": false,
            "model_started_by_bind": false,
            "opens_connection": false,
            "quota_debited": false,
            "generation": "7",
            "route": "ab".repeat(32),
            "selection": "score-short",
            "pages": [{"digest": hex(&hash(page)), "bytes": page.len()}],
        }))
        .unwrap()
    }

    #[test]
    fn registered_ui_portion_does_not_use_short_authority() {
        let mut request = ready_portion();
        request.mode = ui_qualification::MODE.into();
        request.rows = ui_qualification::COUNT;
        let decision = assess_portion(&request);
        assert!(!decision.portion_prepared);
        assert_eq!(
            decision.reason,
            "ui-qualification-requires-separate-authority"
        );
    }

    #[test]
    #[ignore = "private staged UI rows, frozen bank and fragment bodies"]
    fn registered_ui_pages_bind_in_frozen_order() -> io::Result<()> {
        use std::{env, fs, path::PathBuf};
        let env_path = |name| env::var_os(name).map(PathBuf::from).ok_or_else(bad);
        let stage = env_path("MT013_UI_STAGED_DIR")?;
        let fixture = env_path("MT013_FIXTURE_DIR")?;
        let fragments = env_path("MT013_FRAGMENT_DIR")?;
        let selected = fs::read(stage.join("rows.json"))?;
        let catalog = fs::read(stage.join(ui_qualification::CATALOG_FILE))?;
        let frozen = fs::read(fixture.join("rows.json"))?;
        let bank = fs::read(fixture.join("bank.json"))?;
        let mode = Selection::ScoreUiQualificationV1;
        let plan = mode.authorize(&frozen, &selected, &bank, Some(&catalog))?;
        assert!(
            mode.authorize(
                &frozen,
                &selected,
                &bank,
                Some(&fs::read(fixture.join(campaign::CATALOG_FILE))?)
            )
            .is_err()
        );
        assert!(
            Selection::ScoreFour
                .plan(&frozen, &bank, Some(&catalog))
                .is_err()
        );
        for role in Role::ALL {
            let observed = campaign::schedule(&plan, role, campaign::Cache::Cold)?.fetch;
            let saved: Vec<String> = serde_json::from_slice(&fs::read(
                stage.join(format!("{}-reads.json", role.name())),
            )?)?;
            assert_eq!(observed, saved);
            let mut altered = observed;
            altered.swap(0, 1);
            assert!(ui_qualification::verify_read_order(role, &altered).is_err());
        }
        let bodies = plan
            .pages
            .iter()
            .map(|page| page.assemble(|_, object| fs::read(fragments.join(hex(&object)))))
            .collect::<io::Result<Vec<_>>>()?;
        plan.page_proof(bodies.iter().cloned())?;
        let proof_pages = plan.pages.iter().enumerate().map(|(i, page)| {
            let positions = page.positions.iter().enumerate().map(|(position, used)| json!({
                "position": position,
                "object": used.object,
                "role": used.role,
            })).collect::<Vec<_>>();
            json!({"i": i, "source_index": page.source_index, "row": page.row,
                   "row_digest": page.digest, "bytes": positions.len() * LEN, "positions": positions})
        }).collect::<Vec<_>>();
        // Isolated binding fixture. These are not process or signature observations.
        let proof = json!({"broker": true, "selection": mode, "pages": proof_pages,
                           "generation": "7", "route": "ab".repeat(32)});
        let bind = cuda_bind_bytes(&proof)?;
        verify_cuda_bind(&bind, &bodies)?;
        let mut wrong: Value = serde_json::from_slice(&bind)?;
        wrong["pages"][0]["source_index"] = json!(0);
        assert!(verify_cuda_bind(&serde_json::to_vec(&wrong)?, &bodies).is_err());
        let mut reordered = proof;
        reordered["pages"].as_array_mut().unwrap().swap(0, 1);
        assert!(cuda_bind_bytes(&reordered).is_err());
        let mut changed = bodies;
        changed[0][0] ^= 1;
        let mut rebound: Value = serde_json::from_slice(&bind)?;
        rebound["pages"][0]["digest"] = json!(hex(&hash(&changed[0])));
        assert!(verify_cuda_bind(&serde_json::to_vec(&rebound)?, &changed).is_err());
        Ok(())
    }

    fn test_ui_receipt(rows: Vec<Value>) -> (Value, CudaReceiptAnchor) {
        let mode = Selection::ScoreUiQualificationV1;
        let key = frame_signer();
        let session = "ui-score-test-fixture";
        let start = json!({
            "pid":21,"index":0,"mode":mode,"data":{
                "container":true,"capabilities":0,"access_denials":ACCESS_DENIALS
                    .map(|role| json!({"role":role,"source":"win32","code":5}))
            }
        });
        let terminal = json!({"pid":21,"steps":rows.len(),"frozen":true});
        let mut frames = vec![signed_test_frame(&key, session, 0, &start)];
        for (i, row) in rows.iter().enumerate() {
            frames.push(signed_test_frame(
                &key,
                session,
                i + 1,
                &json!({"pid":21,"index":i+1,"mode":mode,"data":row}),
            ));
        }
        frames.push(signed_test_frame(
            &key,
            session,
            rows.len() + 1,
            &json!({"terminal":terminal}),
        ));
        let anchor = CudaReceiptAnchor {
            receipt_sha256: String::new(),
            generation: "7".into(),
            desktop: "aa".repeat(32),
            route: "bb".repeat(32),
            selection: mode,
            reference: SCORE_REFERENCE.into(),
            frame_key: STANDARD.encode(key.public_key().as_ref()),
        };
        let receipt = json!({
            "format":receipt_format(mode, true), "reference":SCORE_REFERENCE,
            "page_seal":"cc".repeat(32), "accepted_at":1,
            "binding":{"generation":anchor.generation,"desktop":anchor.desktop,"route":anchor.route,
                "selection":mode,"input":mode.input(),"protocol":crate::short_pages::PROTOCOL},
            "scored":{"session":session,"pid":21,"rows":rows,"terminal":terminal,"frames":frames}
        });
        (receipt, anchor)
    }

    #[test]
    fn registered_ui_receipt_checks_scope_and_signed_rows_without_private_scores() -> io::Result<()>
    {
        let rows = Selection::ScoreUiQualificationV1
            .indices()
            .iter()
            .map(|index| json!({"source_index":index}))
            .collect();
        let (receipt, mut anchor) = test_ui_receipt(rows);
        let raw = serde_json::to_vec(&receipt)?;
        anchor.receipt_sha256 = hex(&hash(&raw));
        assert_eq!(anchored_cuda_receipt(&raw, &anchor)?.1.rows.len(), 32);
        assert!(verify_qualification_scores(&raw, &anchor, &[], None).is_err());

        let mut wrong_input = receipt.clone();
        wrong_input["binding"]["input"] = json!(Selection::ScoreShort.input());
        let mut wrong_kind = receipt.clone();
        wrong_kind["format"] = json!(receipt_format(Selection::ScoreFour, true));
        let mut wrong_generation = receipt.clone();
        wrong_generation["binding"]["generation"] = json!("8");
        let mut changed_row = receipt.clone();
        changed_row["scored"]["rows"][0]["source_index"] = json!(128);
        let mut mixed_frames = receipt;
        mixed_frames["scored"]["frames"]
            .as_array_mut()
            .ok_or_else(bad)?
            .swap(1, 2);
        for invalid in [
            wrong_input,
            wrong_kind,
            wrong_generation,
            changed_row,
            mixed_frames,
        ] {
            let raw = serde_json::to_vec(&invalid)?;
            anchor.receipt_sha256 = hex(&hash(&raw));
            assert!(anchored_cuda_receipt(&raw, &anchor).is_err());
        }
        Ok(())
    }

    #[test]
    fn ui_kernel_windows_are_derived_from_one_signed_session() -> io::Result<()> {
        use crate::ui_evidence::work::{self, WorkAnchor};

        let zero = 10_000_000_000_u64;
        let spans: Vec<_> = (0..32_u64)
            .map(|ordinal| json!({"start_ms": ordinal * 250 + 1, "end_ms": ordinal * 250 + 30}))
            .collect();
        let rows: Vec<_> = Selection::ScoreUiQualificationV1
            .indices()
            .iter()
            .enumerate()
            .map(|(ordinal, index)| {
                let offset = zero + ordinal as u64 * 250_000_000;
                json!({
                    "source_index": index,
                    "kernel_started_ns": (offset + 1_000_000).to_string(),
                    "kernel_finished_ns": (offset + 30_000_000).to_string()
                })
            })
            .collect();
        let (receipt, mut cuda) = test_ui_receipt(rows.clone());
        let raw = serde_json::to_vec(&receipt)?;
        cuda.receipt_sha256 = hex(&hash(&raw));
        let aligned_bound = verify_ui_timing_bound(&raw, &cuda)?;
        assert_eq!(aligned_bound.zero_delay_consecutive_grid_capacity, 32);
        assert!(!aligned_bound.insufficient_even_with_zero_input_latency);
        let mut anchor = WorkAnchor {
            cuda,
            window_pid: 23,
            qpc_zero_ns: zero,
            display: None,
            stop: None,
        };
        let ui = json!({
            "window_pid": 23,
            "session": "ui-score-test-fixture",
            "generation": "7",
            "clock": "windows-qpc",
            "qpc_zero_ns": zero.to_string(),
            "work": {"pid": 21, "session": "ui-score-test-fixture", "generation": "7", "kernel_intervals": spans}
        });
        assert_eq!(
            serde_json::to_value(work::verify(&raw, &ui, &anchor)?)?["verified_intervals"],
            32
        );
        for (field, replacement) in [
            ("pid", json!(24)),
            ("generation", json!("8")),
            ("session", json!("earlier-session")),
            (
                "kernel_intervals",
                json!([{"start_ms": 0, "end_ms": 8_000}]),
            ),
        ] {
            let mut changed = ui.clone();
            changed["work"][field] = replacement;
            assert!(work::verify(&raw, &changed, &anchor).is_err());
        }
        let mut moved = ui.clone();
        moved["work"]["kernel_intervals"][0]["end_ms"] = json!(100.);
        assert!(work::verify(&raw, &moved, &anchor).is_err());
        let mut stale = ui.clone();
        stale["qpc_zero_ns"] = json!((zero - 500_000).to_string());
        assert!(work::verify(&raw, &stale, &anchor).is_err());

        let mut sparse = rows.clone();
        for (ordinal, row) in sparse.iter_mut().enumerate() {
            let offset = zero + ordinal as u64 * 500_000_000;
            row["kernel_started_ns"] = json!((offset + 1_000_000).to_string());
            row["kernel_finished_ns"] = json!((offset + 30_000_000).to_string());
        }
        let (receipt, mut sparse_anchor) = test_ui_receipt(sparse);
        let sparse_raw = serde_json::to_vec(&receipt)?;
        sparse_anchor.receipt_sha256 = hex(&hash(&sparse_raw));
        let sparse_bound = verify_ui_timing_bound(&sparse_raw, &sparse_anchor)?;
        assert_eq!(sparse_bound.best_case_scheduled_events, 32);
        assert_eq!(sparse_bound.zero_delay_consecutive_grid_capacity, 1);
        assert!(sparse_bound.insufficient_even_with_zero_input_latency);

        let mut wrong_rows = rows;
        wrong_rows[1]["kernel_started_ns"] = json!((zero + 29_000_000).to_string());
        let (overlapping, mut new_anchor) = test_ui_receipt(wrong_rows);
        let raw = serde_json::to_vec(&overlapping)?;
        new_anchor.receipt_sha256 = hex(&hash(&raw));
        anchor.cuda = new_anchor;
        assert!(work::verify(&raw, &ui, &anchor).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "private registered UI page catalog and closed CUDA scores"]
    fn registered_ui_score_review_requires_every_scoped_page_and_exact_score() -> io::Result<()> {
        use std::{env, fs, path::PathBuf};
        let stage = env::var_os("MT013_UI_STAGED_DIR").ok_or_else(bad)?;
        let reference = env::var_os("MT013_UI_SCORING_REFERENCE").ok_or_else(bad)?;
        let stage = PathBuf::from(stage);
        crate::fragment::check_closed_ui_read_grants(&stage)?;
        let catalog = fs::read(stage.join(ui_qualification::CATALOG_FILE))?;
        let reference = fs::read(reference)?;
        let observed: Value = serde_json::from_slice(&reference)?;
        let mode = Selection::ScoreUiQualificationV1;
        let pages = crate::campaign::catalog_for(mode, &catalog)?;
        let rows: Vec<_> = pages
            .iter()
            .enumerate()
            .map(|(ordinal, page)| {
                let expected = &observed[&page.row];
                json!({
                    "row": ordinal,
                    "source_index": page.source_index,
                    "row_hash": page.row,
                    "digest": page.sha256,
                    "hits": expected["hits"],
                    "read_bytes": page.positions * LEN,
                    "compute_device": "cuda:0",
                    "page_tensor_device": "cuda:0",
                    "logits": expected["logits"]["score-local"]
                })
            })
            .collect();
        review_score_rows(mode, &rows, &reference, Some(&catalog))?;
        assert!(review_score_rows(mode, &rows, &reference, None).is_err());
        assert!(review_score_rows(mode, &rows[..31], &reference, Some(&catalog)).is_err());
        assert!(
            review_score_rows(Selection::ScoreFour, &rows, &reference, Some(&catalog)).is_err()
        );

        let mut changed_catalog = catalog.clone();
        changed_catalog.push(b' ');
        assert!(review_score_rows(mode, &rows, &reference, Some(&changed_catalog)).is_err());
        let mut changed_reference = reference.clone();
        changed_reference.push(b' ');
        assert!(review_score_rows(mode, &rows, &changed_reference, Some(&catalog)).is_err());
        for (field, value) in [
            ("source_index", json!(0)),
            ("digest", json!("00".repeat(32))),
            ("read_bytes", json!(0)),
            ("page_tensor_device", json!("cpu")),
        ] {
            let mut changed = rows.clone();
            changed[0][field] = value;
            assert!(review_score_rows(mode, &changed, &reference, Some(&catalog)).is_err());
        }
        let mut changed = rows;
        let first = changed[0]["logits"][0].as_f64().ok_or_else(bad)?;
        changed[0]["logits"][0] = json!(first + 1.0);
        assert!(review_score_rows(mode, &changed, &reference, Some(&catalog)).is_err());

        // Exercise the archived receipt reader with a test-only key and
        // projected reference rows. This never contacts the supervisor.
        changed[0]["logits"][0] = json!(first);
        let (receipt, mut anchor) = test_ui_receipt(changed);
        let raw = serde_json::to_vec(&receipt)?;
        anchor.receipt_sha256 = hex(&hash(&raw));
        let result = verify_qualification_scores(&raw, &anchor, &reference, Some(&catalog))?;
        assert_eq!((result.matched_pages, result.matched_scores), (32, 128));
        let mut other = receipt.clone();
        other["format"] = json!(receipt_format(Selection::ScoreFour, true));
        let raw = serde_json::to_vec(&other)?;
        anchor.receipt_sha256 = hex(&hash(&raw));
        assert!(verify_qualification_scores(&raw, &anchor, &reference, Some(&catalog)).is_err());
        let mut other = receipt;
        other["binding"]["input"] = json!(Selection::ScoreShort.input());
        let raw = serde_json::to_vec(&other)?;
        anchor.receipt_sha256 = hex(&hash(&raw));
        assert!(verify_qualification_scores(&raw, &anchor, &reference, Some(&catalog)).is_err());
        Ok(())
    }

    #[test]
    fn bind_rejects_a_swapped_or_non_finite_page_and_grants_nothing() {
        let ids = objects();
        let proof = proof_one(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        let pinned = cuda_bind_bytes(&proof).unwrap();
        let document: Value = serde_json::from_slice(&pinned).unwrap();
        let (_, digest, _) = Selection::ScoreShort.source_page(0).unwrap();
        assert_eq!(document["pages"][0]["digest"], digest);
        assert_eq!(document["grants"], false);
        assert_eq!(document["quota_debited"], false);
        let page = finite().repeat(7);
        let bind = bind_for(&page);
        verify_cuda_bind(&bind, std::slice::from_ref(&page)).unwrap();
        let mut swapped = page.clone();
        swapped[0] = 1;
        assert!(verify_cuda_bind(&bind, &[swapped]).is_err());
        let mut non_finite = page.clone();
        non_finite[1] = 0x7c;
        assert!(verify_cuda_bind(&bind, &[non_finite]).is_err());
        let mut granted: Value = serde_json::from_slice(&bind).unwrap();
        granted["grants"] = json!(true);
        assert!(verify_cuda_bind(&serde_json::to_vec(&granted).unwrap(), &[page]).is_err());
        let mut wrong_length = proof.clone();
        wrong_length["pages"][0]["row_digest"] = json!("ab".repeat(32));
        assert!(cuda_bind_bytes(&wrong_length).is_err());
    }

    #[test]
    fn cuda_use_requires_the_verified_reads_and_exact_page() {
        let ids = objects();
        let proof = proof_one(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        let (_, digest, count) = Selection::ScoreShort.source_page(0).unwrap();
        let reads: Vec<_> = ids
            .iter()
            .zip(PAGE0_ROLES)
            .map(|(object, role)| VerifiedRead {
                role,
                object: object.clone(),
                generation: "7".into(),
                bytes: LEN,
            })
            .collect();
        let observation = CudaObservation {
            generation: "7".into(),
            route: "ab".repeat(32),
            selection: Selection::ScoreShort,
            row: 0,
            source_index: 0,
            row_hash: "cd".repeat(32),
            digest: digest.into(),
            read_bytes: count * LEN,
            hits: count,
            page_tensor_device: "cuda:0".into(),
            compute_device: "cuda:0".into(),
            logits: vec![0.0, 1.0, -1.0, 0.5],
        };
        let used = admit_cuda_use(&proof, &reads, &observation).unwrap();
        assert!(used.bound);
        assert!(!used.quota_debited && !used.model_started && !used.connection_opened);
        let mut other = observation.clone();
        other.digest = "ff".repeat(32);
        assert!(admit_cuda_use(&proof, &reads, &other).is_err());
        let mut device = observation.clone();
        device.page_tensor_device = "cpu".into();
        assert!(admit_cuda_use(&proof, &reads, &device).is_err());
        let mut logit = observation.clone();
        logit.logits[0] = f64::NAN;
        assert!(admit_cuda_use(&proof, &reads, &logit).is_err());
        let mut short = reads.clone();
        short.pop();
        assert!(admit_cuda_use(&proof, &short, &observation).is_err());
        let mut duplicate = proof.clone();
        let extra = duplicate["pages"][0].clone();
        duplicate["pages"].as_array_mut().unwrap().push(extra);
        assert!(admit_cuda_use(&duplicate, &reads, &observation).is_err());
    }

    #[test]
    fn verified_delivery_needs_observed_scores_and_a_closing_frame() {
        let ids = objects();
        let mut proof = proof_one(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        for item in proof["pages"][0]["positions"].as_array_mut().unwrap() {
            if item["role"] == "msi" {
                item["read"]["local_verified"] = json!(true);
            }
        }
        let scores = [0.0, 1.0, -1.0, 0.5];
        let denials = [
            "full_source",
            "alternate_path",
            "unrelated_file",
            "wrong_fragment",
        ]
        .map(|role| json!({"role":role,"source":"win32","code":5}));
        let start = json!({"pid": 21, "index": 0, "mode": "score-short", "data": {
            "container": true, "capabilities": 0,
            "access_denials": denials
        }});
        let mut trial = ScoreFrames::new(proof.clone(), vec![scores]).unwrap();
        assert!(trial.close(3, "stream").is_err());
        assert!(trial.finish().is_err());
        let mut trial = ScoreFrames::new(proof.clone(), vec![scores]).unwrap();
        trial.observe(0, "stream", &start).unwrap();
        let (index, digest, count) = Selection::ScoreShort.source_page(0).unwrap();
        let result = json!({"pid":21,"index":1,"mode":"score-short","data":{
            "row":0,"source_index":index,"row_hash":proof["pages"][0]["row"],
            "digest":digest,"read_bytes":count*LEN,"hits":count,"page_tensor_device":"cuda:0",
            "compute_device":"cuda:0","logits":scores,"kernel_started_ns":"13","kernel_finished_ns":"14",
            "fragment_read":{"position":0,"offset":0,"bytes":LEN,"sha256":proof["pages"][0]["positions"][0]["object"],
              "started_ns":"11","finished_ns":"12"}
        }});
        let end = json!({"terminal":{"frozen":true,"pid":21,"steps":1,
            "outputs":{"predictions.json":"ee".repeat(32)}}});
        let signer = frame_signer();
        let signed = |seq, content: &Value| signed_test_frame(&signer, "stream", seq, content);
        assert!(trial.observe(2, "stream", &end).is_err());
        assert!(trial.observe(1, "other", &result).is_err());
        let mut bad = result.clone();
        bad["data"]["logits"][0] = json!(1.);
        assert!(trial.observe(1, "stream", &bad).is_err());
        for (field, replacement) in [
            ("offset", json!(LEN)),
            ("sha256", json!("ff".repeat(32))),
            ("finished_ns", json!("15")),
        ] {
            let mut bad = result.clone();
            bad["data"]["fragment_read"][field] = replacement;
            assert!(trial.observe(1, "stream", &bad).is_err());
        }
        trial.observe(1, "stream", &result).unwrap();
        assert!(trial.observe(1, "stream", &result).is_err());
        trial.observe(2, "stream", &end).unwrap();
        trial.signed_frame(signed(0, &start));
        trial.signed_frame(signed(1, &result));
        trial.signed_frame(signed(2, &end));
        assert!(trial.close(3, "other").is_err());
        trial.close(3, "stream").unwrap();
        let accepted = trial.finish().unwrap();
        assert_eq!(accepted.rows.len(), 1);
        let mut corrupt = accepted.clone();
        corrupt.rows[0]["logits"][0] = json!(12.0);
        assert!(corrupt.verify_frames().is_err());
        let mut corrupt = accepted;
        corrupt.frames[1]["signature"] = json!(STANDARD.encode([0; 64]));
        assert!(corrupt.verify_frames().is_err());
    }

    #[test]
    fn configuration_check_grants_nothing_and_is_not_a_physical_pass() {
        let report = check_configuration(&[NodeExpect {
            role: Role::Rog,
            device_present: false,
            artifact_present: true,
            contract_compatible: false,
        }]);
        assert_eq!(report.kind, "stand-readiness");
        assert_eq!(report.physical, "NOT_RUN");
        assert!(!report.granted && !report.model_started);
        assert!(!report.product_connection_opened && !report.quota_debited);
        assert_eq!(
            report.missing,
            vec![
                Gap {
                    role: "rog".into(),
                    missing: "contract".into(),
                },
                Gap {
                    role: "rog".into(),
                    missing: "device".into(),
                },
            ]
        );
        let ready = check_configuration(&[
            NodeExpect {
                role: Role::Msi,
                device_present: true,
                artifact_present: true,
                contract_compatible: true,
            },
            NodeExpect {
                role: Role::S21,
                device_present: true,
                artifact_present: true,
                contract_compatible: true,
            },
        ]);
        assert!(ready.missing.is_empty());
        assert_eq!(ready.physical, "NOT_RUN");
        assert!(!ready.granted);
        assert_eq!(check_configuration(&[]).missing[0].missing, "roster");
    }

    #[test]
    fn bounded_portion_keeps_the_full_run_denial() {
        let prepared = assess_portion(&ready_portion());
        assert!(prepared.portion_prepared);
        assert!(!prepared.full_run_allowed && !prepared.full_run_started);
        assert_eq!(prepared.launcher_denial, LAUNCHER_DENIAL);
        let mut full = ready_portion();
        full.rows = 128;
        full.mode = "score-local".into();
        let denied = assess_portion(&full);
        assert!(!denied.portion_prepared && !denied.full_run_allowed);
        assert_eq!(denied.launcher_denial, LAUNCHER_DENIAL);
        assert_eq!(denied.reason, "full-run");
        let mut series = ready_portion();
        series.runs = 16;
        assert_eq!(assess_portion(&series).reason, "series");
        assert!(!assess_portion(&series).full_run_started);
        let mut stale = ready_portion();
        stale.receipt_fresh = false;
        assert_eq!(assess_portion(&stale).reason, "stale");
        let mut unknown = ready_portion();
        unknown.identity_proven = false;
        assert_eq!(assess_portion(&unknown).reason, "identity");
        let mut cache = ready_portion();
        cache.verified_cache_rows = 1;
        assert_eq!(assess_portion(&cache).reason, "cache");
        let mut rolled = ready_portion();
        rolled.previous_generation = Some(4);
        assert_eq!(assess_portion(&rolled).reason, "generation");
        let mut unordered = ready_portion();
        unordered.ordered = false;
        assert_eq!(assess_portion(&unordered).reason, "unordered");
        let mut four = ready_portion();
        four.mode = "score-short-four".into();
        four.rows = 3;
        assert!(assess_portion(&four).portion_prepared);
        four.rows = 128;
        assert_eq!(assess_portion(&four).reason, "full-run");
        assert_eq!(
            assess_portion(&four).launcher_denial,
            "isolated_distributed_launcher_unavailable"
        );
    }
}
