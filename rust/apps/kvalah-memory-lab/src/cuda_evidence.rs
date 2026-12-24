//! Correlate the trusted launcher with the signed CUDA reads it observed.
use crate::short_campaign::ScoredRows;
use crate::{LEN, hash, hex, parse_id};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LauncherBinding {
    pub parent_pid: u32,
    pub binary_sha256: String,
    pub sid_sha256: String,
    pub cpu_pct: u8,
}

#[derive(Debug, Serialize)]
pub struct Observation {
    pub pid: u32,
    pub parent_pid: u32,
    pub image_sha256: String,
    pub sid_sha256: String,
    pub observed_reads: usize,
    pub exited_ns: u64,
    pub empty_job_ns: u64,
    #[serde(skip)]
    pub(crate) before_resume_ns: u64,
    #[serde(skip)]
    pub(crate) first_read_ns: u64,
}

fn require(condition: bool, reason: &'static str) -> io::Result<()> {
    if condition {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, reason))
}

fn time(record: &Value, field: &str) -> io::Result<u64> {
    record[field]
        .as_str()
        .and_then(|raw| {
            raw.parse::<u64>()
                .ok()
                .filter(|n| *n > 0 && n.to_string() == raw)
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid CUDA observation clock"))
}

fn number(record: &Value, field: &str) -> io::Result<u64> {
    record[field]
        .as_u64()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing CUDA observation count"))
}

fn records(log: &[u8]) -> io::Result<Vec<Value>> {
    let mut records = Vec::new();
    for line in log.split_inclusive(|&byte| byte == b'\n') {
        let is_observation = [
            b"{\"short_cuda_job\":".as_slice(),
            b"{\"short_cuda_io\":",
            b"{\"short_cuda_job_empty\":",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix));
        if is_observation {
            require(line.ends_with(b"\n"), "truncated CUDA observation")?;
            records.push(serde_json::from_slice(line)?);
        }
    }
    Ok(records)
}

/// Call after the signed stream and the containing Job have been verified.
pub fn verify(
    log: &[u8],
    scored: &ScoredRows,
    binding: &LauncherBinding,
) -> io::Result<Observation> {
    let records = records(log)?;
    let [launch, middle @ .., terminal] = records.as_slice() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing CUDA Job observations",
        ));
    };
    let pid = scored.pid;
    parse_id(&binding.binary_sha256)?;
    parse_id(&binding.sid_sha256)?;
    require(
        (1..=25).contains(&binding.cpu_pct)
            && binding.parent_pid > 0
            && binding.parent_pid != pid
            && pid > 0
            && launch["short_cuda_job"] == true
            && launch["pid"] == pid
            && launch["parent"] == binding.parent_pid
            && launch["binary_sha256"] == binding.binary_sha256
            && launch["appcontainer_sid_sha256"] == binding.sid_sha256
            && launch["appcontainer"] == true
            && launch["capabilities"] == 0
            && launch["handles"] == 0
            && launch["cpu_pct"] == binding.cpu_pct
            && launch["memory_limit_bytes"] == 4_u64 << 30
            && launch["job_members"] == 1
            && launch["child_process_policy"] == "restricted",
        "CUDA launch identity, token or Job scope differs",
    )?;
    time(launch, "creation_ticks")?;
    require(
        terminal["short_cuda_job_empty"] == true
            && terminal["pid"] == pid
            && terminal["exit_code"] == 0
            && terminal["members"] == 0
            && terminal["total_members"] == 1
            && scored.terminal["pid"] == pid
            && scored.terminal["steps"] == scored.rows.len()
            && !middle.is_empty()
            && middle.len() == scored.rows.len(),
        "CUDA exit, Job release or number of reads differs",
    )?;
    let exited_ns = time(terminal, "exited_ns")?;
    let empty_job_ns = time(terminal, "observed_ns")?;
    let before_resume_ns = time(launch, "observed_ns")?;
    let mut observed_ns = before_resume_ns;
    let mut cumulative_bytes = number(launch, "process_read_bytes")?;
    for (index, (read, row)) in middle.iter().zip(&scored.rows).enumerate() {
        let fragment = &row["fragment_read"];
        parse_id(fragment["sha256"].as_str().unwrap_or(""))?;
        let row_bytes = number(row, "read_bytes")?;
        let after = number(read, "bytes_after")?;
        let read_started = time(fragment, "started_ns")?;
        let read_finished = time(fragment, "finished_ns")?;
        let kernel_started = time(row, "kernel_started_ns")?;
        let kernel_finished = time(row, "kernel_finished_ns")?;
        let next_observation = time(read, "observed_ns")?;
        require(
            read["short_cuda_io"] == true
                && read["pid"] == pid
                && read["index"] == index + 1
                && row["row"] == index
                && read["bytes_before"] == cumulative_bytes
                && after
                    .checked_sub(cumulative_bytes)
                    .is_some_and(|bytes| bytes >= row_bytes)
                && row_bytes >= LEN as u64
                && row_bytes % LEN as u64 == 0
                && fragment["bytes"] == LEN
                && fragment["offset"] == 0
                && fragment["position"] == 0
                && observed_ns <= read_started
                && read_started <= read_finished
                && read_finished <= kernel_started
                && kernel_started < kernel_finished
                && kernel_finished <= next_observation,
            "CUDA signed fragment is inconsistent with Win32 I/O",
        )?;
        cumulative_bytes = after;
        observed_ns = next_observation;
    }
    require(
        observed_ns <= exited_ns && exited_ns <= empty_job_ns,
        "CUDA exit or Job release precedes observed scoring",
    )?;
    Ok(Observation {
        pid,
        parent_pid: binding.parent_pid,
        image_sha256: binding.binary_sha256.clone(),
        sid_sha256: binding.sid_sha256.clone(),
        observed_reads: middle.len(),
        exited_ns,
        empty_job_ns,
        before_resume_ns,
        first_read_ns: time(&scored.rows[0]["fragment_read"], "started_ns")?,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveAnchors {
    pub receipt: crate::short_campaign::CudaReceiptAnchor,
    diagnostics_sha256: String,
    launcher: LauncherBinding,
}

pub fn verify_archived(
    log: &[u8],
    receipt: &[u8],
    anchors: &ArchiveAnchors,
) -> io::Result<Observation> {
    require(
        hex(&hash(log)) == anchors.diagnostics_sha256,
        "CUDA diagnostics differ from the external digest",
    )?;
    let (_, scored) = crate::short_campaign::anchored_cuda_receipt(receipt, &anchors.receipt)?;
    verify(log, &scored, &anchors.launcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn replay(
        records: &[Value],
        scored: &ScoredRows,
        binding: &LauncherBinding,
    ) -> io::Result<Observation> {
        let keys = ["short_cuda_job", "short_cuda_io", "short_cuda_job_empty"];
        let stream = records
            .iter()
            .zip(keys)
            .map(|(record, key)| {
                let values = record.as_object().unwrap();
                let marker = &values[key];
                let tail = values
                    .iter()
                    .filter(|(name, _)| *name != key)
                    .map(|(name, value)| format!(",\"{name}\":{value}"))
                    .collect::<String>();
                format!("{{\"{key}\":{marker}{tail}}}\n")
            })
            .collect::<String>();
        verify(stream.as_bytes(), scored, binding)
    }

    #[test]
    fn requires_a_unique_launch_observed_read_and_empty_job_for_the_same_cuda_process() {
        let binding = LauncherBinding {
            parent_pid: 40,
            binary_sha256: "a".repeat(64),
            sid_sha256: "b".repeat(64),
            cpu_pct: 25,
        };
        let scored = ScoredRows {
            session: "fixture".into(),
            pid: 41,
            rows: vec![json!({
                "row":0,"read_bytes":6144,
                "kernel_started_ns":"14","kernel_finished_ns":"18",
                "fragment_read":{"position":0,"offset":0,"bytes":3072,
                    "sha256":"e".repeat(64),"started_ns":"11","finished_ns":"12"},
            })],
            terminal: json!({"pid":41,"steps":1}),
            frames: vec![],
        };
        let records = [
            json!({"short_cuda_job":true,"pid":41,"parent":40,"creation_ticks":"7",
                "binary_sha256":binding.binary_sha256,"appcontainer_sid_sha256":binding.sid_sha256,
                "appcontainer":true,"capabilities":0,"handles":0,"cpu_pct":25,
                "memory_limit_bytes":4_u64<<30,"job_members":1,"child_process_policy":"restricted",
                "observed_ns":"9","process_read_bytes":500}),
            json!({"short_cuda_io":true,"pid":41,"index":1,"observed_ns":"19",
                "bytes_before":500,"bytes_after":6644}),
            json!({"short_cuda_job_empty":true,"pid":41,"exit_code":0,"exited_ns":"20",
                "members":0,"total_members":1,"observed_ns":"21"}),
        ];
        assert_eq!(
            replay(&records, &scored, &binding).unwrap().observed_reads,
            1
        );
        for (row, field, wrong) in [
            (0, "parent", json!(42)),
            (0, "binary_sha256", json!("c".repeat(64))),
            (0, "appcontainer", json!(false)),
            (0, "appcontainer_sid_sha256", json!("d".repeat(64))),
            (0, "handles", json!(1)),
            (0, "cpu_pct", json!(26)),
            (1, "pid", json!(42)),
            (1, "bytes_after", json!(6643)),
            (1, "observed_ns", json!("17")),
            (2, "pid", json!(42)),
            (2, "members", json!(1)),
            (2, "exited_ns", json!("18")),
        ] {
            let mut changed = records.clone();
            changed[row][field] = wrong;
            assert!(
                replay(&changed, &scored, &binding).is_err(),
                "{row}.{field}"
            );
        }
        assert!(replay(&records[..2], &scored, &binding).is_err());
        let mut another_row = scored.clone();
        another_row.rows[0]["fragment_read"]["offset"] = json!(3072);
        assert!(replay(&records, &another_row, &binding).is_err());
    }
}
