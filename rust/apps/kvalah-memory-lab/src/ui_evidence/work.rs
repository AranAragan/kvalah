//! Bind the UI's CUDA timeline to independently pinned, signed score frames.
use crate::{
    short_campaign::{self, CudaReceiptAnchor},
    short_pages::Selection,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkAnchor {
    pub cuda: CudaReceiptAnchor,
    pub window_pid: u32,
    pub qpc_zero_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<super::display::DisplayAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<super::stopped::StopAnchor>,
}

#[derive(Serialize)]
pub struct VerifiedWork {
    receipt_sha256: String,
    generation: String,
    session: String,
    window_pid: u32,
    scoring_pid: u32,
    verified_intervals: usize,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// Checks the scoring intervals for the UI window; input and presentation
/// evidence are reviewed separately.
pub fn verify(raw: &[u8], ui: &Value, anchor: &WorkAnchor) -> io::Result<VerifiedWork> {
    let mode = Selection::ScoreUiQualificationV1;
    if anchor.cuda.selection != mode || anchor.window_pid == 0 || anchor.qpc_zero_ns == 0 {
        return Err(invalid(
            "UI work requires the registered qualification and QPC epoch",
        ));
    }
    let (receipt_sha256, scored) = short_campaign::anchored_cuda_receipt(raw, &anchor.cuda)?;
    let work = &ui["work"];
    let epoch = anchor.qpc_zero_ns.to_string();
    if scored.pid == anchor.window_pid
        || ui["clock"] != "windows-qpc"
        || ui["qpc_zero_ns"].as_str() != Some(epoch.as_str())
        || ui["session"] != scored.session
        || work["session"] != scored.session
        || ui["generation"] != anchor.cuda.generation
        || work["generation"] != anchor.cuda.generation
        || ui["window_pid"] != anchor.window_pid
        || work["pid"] != scored.pid
        || !scored
            .rows
            .iter()
            .zip(mode.indices())
            .all(|(row, &index)| row["source_index"] == index)
    {
        return Err(invalid(
            "UI window and CUDA source differ in identity, scope or input",
        ));
    }
    let signed = scored.kernel_intervals_ns()?;
    let spans = work["kernel_intervals"]
        .as_array()
        .filter(|spans| spans.len() == signed.len())
        .ok_or_else(|| invalid("UI work does not include every signed scoring interval"))?;
    let millis = |tick: u64| {
        tick.checked_sub(anchor.qpc_zero_ns)
            .filter(|&elapsed| elapsed <= 1_500_000_000_000)
            .map(|elapsed| elapsed as f64 / 1_000_000.0)
    };
    for (span, (start, end)) in spans.iter().zip(signed) {
        let expected = millis(start)
            .zip(millis(end))
            .ok_or_else(|| invalid("CUDA time is outside the scoped monotonic window"))?;
        if span["start_ms"].as_f64().zip(span["end_ms"].as_f64()) != Some(expected) {
            return Err(invalid(
                "UI work uses a different interval from the signed CUDA frame",
            ));
        }
    }
    Ok(VerifiedWork {
        receipt_sha256,
        generation: anchor.cuda.generation.clone(),
        session: scored.session,
        window_pid: anchor.window_pid,
        scoring_pid: scored.pid,
        verified_intervals: spans.len(),
    })
}
