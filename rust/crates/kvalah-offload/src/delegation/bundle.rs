//! Wire version 2. A literal source binding cannot certify a model's prose.
//! Byte ranges are half open in the original UTF-8 snapshot, lines are one based.
use super::{Control, Failure, PreparedTask, Result, Workspace};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn digest(data: &[u8]) -> String {
    crate::operations::hex_digest(&Sha256::digest(data))
}

pub(super) fn seal(
    work: &Workspace,
    task: &PreparedTask,
    mut reply: Value,
    control: &Control,
) -> Result<Value> {
    control.check()?;
    let (snapshot, sources, binding) = manifest(work, task)?;
    reply["sources"] = Value::Array(sources);
    reply["inputAccounting"] = json!({"fileBytesRead":task.sources.iter().filter(|s|s.path.is_some()).map(|s|s.original_bytes).sum::<usize>(),
      "authorizedBytes":task.sources.iter().map(|s|s.original_bytes).sum::<usize>(),
      "selectedInputBytes":task.sources.iter().map(|s|s.text.len()).sum::<usize>()});
    reply["verificationContract"] = json!("kvalah/evidence/2");
    reply["snapshotDigest"] = json!(snapshot);
    reply["claimVerified"] = json!(false);
    let mut rows = reply
        .get_mut("evidence")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    let mut claims = 0;
    if let Some(items) = reply.get_mut("findings").and_then(Value::as_array_mut) {
        for (i, f) in items.iter_mut().enumerate() {
            control.check()?;
            let grounded = f["verified"] == true
                && matches!(
                    task.grounding,
                    super::Grounding::Extract | super::Grounding::Safe
                );
            let bound = f["quoteVerified"] == true && f["ambiguous"] == false && f["line"].is_u64();
            f["claimVerified"] = json!(grounded && bound);
            f["sourceBound"] = json!(bound);
            f["verified"] = json!(grounded && bound);
            f["requiresVerification"] = json!(!grounded || !bound);
            claims += usize::from(grounded && bound);
            if !bound {
                continue;
            }
            let id = if let Some(id) = f["id"].as_u64() {
                let row = rows
                    .iter_mut()
                    .find(|row| row["id"] == id)
                    .ok_or(Failure::ModelResponse)?;
                if row["text"] != f["quote"]
                    || row["path"] != f["path"]
                    || row["startLine"] != f["line"]
                {
                    return Err(Failure::ModelResponse);
                }
                row["claimVerified"] = json!(grounded);
                id
            } else {
                let line = f["line"].as_u64().ok_or(Failure::ModelResponse)?;
                let quote = f["quote"].as_str().ok_or(Failure::ModelResponse)?;
                rows.push(json!({"id":i+1,"sourceId":f["sourceId"],"startByte":f["startByte"],"endByte":f["endByte"],
              "startLine":line,"endLine":line+super::line_breaks(quote) as u64,
              "sha256":digest(quote.as_bytes()),"claimVerified":false,"path":f["path"],"workspace":binding}));
                (i + 1) as u64
            };
            f["evidenceId"] = json!(id);
        }
    }
    for row in &mut rows {
        control.check()?;
        let index = row["sourceId"]
            .as_u64()
            .and_then(|v| v.checked_sub(1))
            .ok_or(Failure::ModelResponse)? as usize;
        let src = task.sources.get(index).ok_or(Failure::ModelResponse)?;
        let offset = |key: &str| {
            row[key]
                .as_u64()
                .and_then(|v| (v as usize).checked_sub(src.offset_bytes))
                .ok_or(Failure::ModelResponse)
        };
        let start = offset("startByte")?;
        let end = offset("endByte")?;
        let actual = src.text.get(start..end).ok_or(Failure::ModelResponse)?;
        if digest(actual.as_bytes()) != row["sha256"]
            || row["path"] != json!(src.path)
            || actual.is_empty()
        {
            return Err(Failure::ModelResponse);
        }
        row["sourceDigest"] = json!(src.digest);
        row["snapshotDigest"] = json!(snapshot);
        row["sourceBound"] = json!(true);
        row["type"] = json!(if row.get("text").is_some() {
            "record"
        } else {
            "literal"
        });
        if row["claimVerified"] != true {
            row["claimVerified"] = json!(false);
        }
    }
    reply["evidence"] = Value::Array(rows);
    reply["claimVerified"] = json!(claims == 1);
    reply["checks"]["verifiedFindings"] = json!(claims);
    reply["checks"]["claimVerifiedFindings"] = json!(claims);
    reply["checks"]["summaryVerified"] = json!(claims == 1);
    control.check()?;
    // Keep both native transports below their tightest actual framing limit.
    if serde_json::to_vec(&reply).map_or(true, |b| b.len() > 224 * 1024) {
        return Ok(
            json!({"level":3,"verificationContract":"kvalah/evidence/2","code":"RESULT_TOO_LARGE",
    "requiresVerification":true,"claimVerified":false,"coverage":{"complete":false,"searchComplete":false},
    "route":{"level":3,"returnToPrimary":true,"reason":"evidence-byte-budget"}}),
        );
    }
    Ok(reply)
}

pub(super) fn manifest(
    work: &Workspace,
    task: &PreparedTask,
) -> Result<(String, Vec<Value>, String)> {
    let binding = work.delegation_scope();
    let sources: Vec<_> = task
        .sources
        .iter()
        .enumerate()
        .map(|(i, s)| {
            json!({
               "sourceId":i+1,"workspace":binding,"path":s.path,"sha256":s.digest,
               "originalBytes":s.original_bytes,"offset":s.offset_bytes,"searchedBytes":s.text.len()
            })
        })
        .collect();
    let manifest = serde_json::to_vec(&("kvalah-offload-snapshot/2", &binding, &sources))
        .map_err(|_| Failure::InvalidTask)?;
    let snapshot = digest(&manifest);
    Ok((snapshot, sources, binding))
}
