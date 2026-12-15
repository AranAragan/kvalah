//! Test-only, deterministic producer for frozen NS training examples.
//! No filesystem, model, subprocess, network or untrusted rule execution.
use kvalah_offload::{
    Control, Error,
    logic::{
        World,
        ns::{Claim, Intent, Relation, Row, Snapshot, Source},
    },
};
use serde::Deserialize;
use serde_json::json;
use std::io::{self, BufRead, Read, Write};
use std::time::Duration;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    pair: String,
    facts: Vec<[String; 3]>,
    intent: String,
    #[serde(default)]
    proposals: Vec<Option<String>>,
}

fn emit(case: Case, c: &Control) -> Result<serde_json::Value, Error> {
    if case.pair.len() != 64
        || !case.pair.bytes().all(|b| b.is_ascii_hexdigit())
        || !(5..=7).contains(&case.facts.len())
        || case.proposals.len() > 4
    {
        return Err(Error::InvalidArguments);
    }
    let rows = case
        .facts
        .into_iter()
        .map(|[entity, r, value]| {
            let relation = match r.as_str() {
                "owner" if matches!(value.as_str(), "A" | "B" | "C") => Relation::Owner(value),
                "depends" => Relation::Depends(value),
                _ => return Err(Error::InvalidArguments),
            };
            Ok(Row { entity, relation })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let src = Source {
        name: case.pair.clone(),
        revision: 1,
        rows,
    };
    // Only the synthetic benchmark manifest is closed. This is not a
    // permission grant to any workspace or model-supplied source.
    let scope = "synthetic-ns-042";
    let grant = src.pin(scope)?;
    let snapshot = Snapshot::approved(scope, World::CompleteManifest, &[grant], &[src])?;
    let approved = Intent::proposal(&case.intent)?;
    let proof = snapshot.prove(&approved, c)?;
    if !snapshot.verify(&approved, &proof, c)? {
        return Err(Error::Changed);
    }
    let label = match &proof.claim {
        Claim::Team(t) => t.as_str(),
        Claim::Unknown | Claim::Contradiction => "X",
        _ => return Err(Error::Changed),
    };
    let mut accepted = Vec::new();
    for prediction in case.proposals {
        let Some(code) = prediction else {
            accepted.push(None);
            continue;
        };
        let proposal = Intent::proposal(&code)?;
        match snapshot.answer(&approved, &proposal, c) {
            Ok(answer) if answer == proof => accepted.push(Some(label)),
            Err(Error::InvalidArguments) if approved != proposal => accepted.push(None),
            _ => return Err(Error::Changed),
        }
    }
    Ok(
        json!({"pair":case.pair,"intent":case.intent,"answer":label,"proof":proof,"accepted":accepted}),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let c = Control::new(Duration::from_secs(20));
    let mut reader = io::stdin().lock();
    let mut out = io::BufWriter::new(io::stdout().lock());
    for i in 0..=952 {
        let mut line = Vec::new();
        if reader.by_ref().take(4097).read_until(b'\n', &mut line)? == 0 {
            if i != 952 {
                return Err(Error::InvalidArguments.into());
            }
            out.flush()?;
            return Ok(());
        }
        if i >= 952 || line.len() > 4096 || !line.ends_with(b"\n") {
            return Err(Error::Budget.into());
        }
        let value = emit(serde_json::from_slice(&line)?, &c)?;
        serde_json::to_writer(&mut out, &value)?;
        out.write_all(b"\n")?;
    }
    Err(Error::Budget.into())
}
