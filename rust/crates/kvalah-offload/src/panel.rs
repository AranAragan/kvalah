//! Bounded, opt-in local intelligence panel. No remote execution or model authority.
use crate::{Control, Error, Workspace, logic, semantic, typed};
use serde::Deserialize;
use serde_json::{Value, json};

pub const OPERATIONS: [&str; 3] = ["typed-lookup", "semantic-bindings", "event-state"];
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    op: String,
    path: String,
    term: String,
}

fn denied(reason: &str) -> Value {
    json!({"handoff":true,"reason":reason,"kind":"unconfirmed","verified":false})
}
impl Query {
    pub fn parse(input: Value, enabled: bool) -> Result<Self, Error> {
        if !enabled {
            return Err(Error::DeniedPath);
        }
        let q: Self = serde_json::from_value(input).map_err(|_| Error::InvalidArguments)?;
        if !OPERATIONS.contains(&q.op.as_str())
            || q.path.is_empty()
            || q.path.len() > 256
            || q.path
                .chars()
                .any(|c| c.is_control() || "*?[]{}!\\".contains(c))
            || q.term.len() > 512
            || q.term.chars().any(char::is_control)
            || (q.op == "semantic-bindings") != q.term.is_empty()
        {
            return Err(Error::InvalidArguments);
        }
        Ok(q)
    }

    pub fn execute(self, w: &Workspace, c: &Control) -> Result<Value, Error> {
        c.check()?;
        if w.scope.normalize(&self.path, &w.filter)? != self.path {
            return Err(Error::InvalidPath);
        }
        let paths = [self.path.as_str()];
        let mut answer = match self.op.as_str() {
            "typed-lookup" => {
                let proof = w
                    .compile_lookup(&self.term, &paths, typed::Limits::default(), c)
                    .and_then(|plan| {
                        let proof = plan.execute(c)?;
                        proof.recheck(&plan, c)?;
                        Ok(proof)
                    });
                match proof {
                    Ok(verified) => {
                        json!({"kind":"exact-extraction","verified":true,"handoff":false,"proof":verified})
                    }
                    Err(typed::Rejection::Changed) => return Err(Error::Changed),
                    Err(typed::Rejection::Filtered | typed::Rejection::Scope) => {
                        return Err(Error::DeniedPath);
                    }
                    Err(typed::Rejection::Cancelled) => return Err(Error::Cancelled),
                    Err(typed::Rejection::Deadline) => return Err(Error::Deadline),
                    Err(typed::Rejection::Resource) => return Err(Error::Budget),
                    Err(reason) => denied(&format!("{reason:?}")),
                }
            }
            "semantic-bindings" => {
                let mut idx = semantic::Index::default();
                let v = idx.refresh(w, &paths, semantic::Resolution::LocalOnly, c)?;
                let other = idx.refresh(w, &paths, semantic::Resolution::LocalOnly, c)?;
                if v.snapshot != other.snapshot {
                    return Err(Error::Changed);
                }
                let edges = v
                    .references
                    .iter()
                    .filter(|r| r.target.is_some())
                    .collect::<Vec<_>>();
                let incomplete = v.partial || edges.len() != v.references.len() || edges.is_empty();
                if edges.len() > 128 {
                    return Err(Error::Budget);
                }
                json!({"kind":"local-bindings","verified":false,"snapshot":v.snapshot,
                 "handoff":incomplete,"reason":incomplete.then_some("INCOMPLETE_BINDINGS"),
                 "revalidationCacheHits":other.cache_hits,"confirmed":edges,"unsupported":v.unsupported,"scope":"single-source"})
            }
            "event-state" => {
                let question = if let Some((subject, pair)) = self.term.split_once('@') {
                    let (number, object) = pair.split_once('=').ok_or(Error::InvalidArguments)?;
                    let revision = number.parse::<u64>().map_err(|_| Error::InvalidArguments)?;
                    if revision.to_string() != number || revision == 0 {
                        return Err(Error::InvalidArguments);
                    }
                    logic::Query::Equals(logic::Test {
                        subject: subject.to_owned(),
                        predicate: logic::Predicate::State,
                        object: object.to_owned(),
                        revision,
                    })
                } else {
                    logic::Query::Current(self.term)
                };
                let graph = logic::Graph::read_events(w, &paths, c)?;
                let proof = graph.query(question.clone(), c)?;
                if !graph.verify(w, &question, &proof, c)? {
                    return Err(Error::Changed);
                }
                let conclusive = matches!(
                    proof.status,
                    logic::Status::Proven | logic::Status::Extracted
                );
                json!({"kind":"formal-inference","verified":conclusive,"handoff":!conclusive,
                    "verificationKind":if conclusive{"source-bound-extraction"}else{"incomplete"},
                    "explanation":match proof.status{
                        logic::Status::Conflict=>Some("CONFLICT"),
                        logic::Status::Unknown if matches!(question,logic::Query::Current(_))=>Some("OPEN_HISTORY_NEEDS_REVISION"),
                        logic::Status::Unknown=>Some("REVISION_NOT_CONFIRMED"),
                        _=>None
                    },
                    "reason":(!conclusive).then_some(proof.status),"proof":proof})
            }
            _ => return Err(Error::InvalidArguments),
        };
        c.check()?;
        answer["sources"] = json!(paths);
        answer["engine"] = json!(self.op);
        if serde_json::to_vec(&answer).map_or(true, |b| b.len() > 112 * 1024) {
            return Err(Error::Budget);
        }
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Duration};
    #[test]
    fn routes_are_local_and_closed() {
        let d = tempfile::tempdir().unwrap();
        let w = Workspace::open(d.path(), &[]).unwrap();
        let c = Control::new(Duration::from_secs(2));
        let arg = json!({"op":"typed-lookup","path":"q.txt","term":"lookup X-2 color"});
        assert!(Query::parse(arg.clone(), false).is_err());
        assert!(
            Query::parse(
                json!({"op":"event-state","term":"e","path":"f","remote":true}),
                true
            )
            .is_err()
        );
        fs::write(d.path().join("q.txt"), "Record X-2 color: blue.").unwrap();
        let run = |q: Value| Query::parse(q, true)?.execute(&w, &c);
        assert_eq!(run(arg.clone()).unwrap()["verified"], true);
        let change = |s: &str| json!({"op":"typed-lookup","path":"q.txt","term":s});
        assert_eq!(
            run(change("lookup X-2 color then publish")).unwrap()["handoff"],
            true
        );
        fs::write(d.path().join("q.ts"), "function take(x: number){return x;}").unwrap();
        let s = run(json!({"op":"semantic-bindings","path":"q.ts","term":""})).unwrap();
        assert!(!s["confirmed"].as_array().unwrap().is_empty());
        assert_eq!(s["verified"], false);
        assert_eq!(s["revalidationCacheHits"], 1);
        let evt = "state.events.jsonl";
        let line = r#"{"entity":"G-2","state":"cold","revision":2}"#;
        let ev = json!({"op":"event-state","path":evt,"term":"G-2"});
        fs::write(d.path().join(evt), line).unwrap();
        assert_eq!(run(ev.clone()).unwrap()["reason"], "Unknown");
        let explicit = json!({"op":"event-state","path":evt,"term":"G-2@2=cold"});
        let exact = run(explicit.clone()).unwrap();
        assert_eq!(exact["verified"], true);
        assert_eq!(exact["verificationKind"], "source-bound-extraction");
        assert_eq!(
            run(ev.clone()).unwrap()["explanation"],
            "OPEN_HISTORY_NEEDS_REVISION"
        );
        assert!(run(json!({"op":"event-state","path":evt,"term":"G-2@02=cold"})).is_err());
        fs::write(
            d.path().join(evt),
            format!("{line}\n{}", line.replace("cold", "warm")),
        )
        .unwrap();
        assert_eq!(run(explicit).unwrap()["reason"], "Conflict");
        let conflict = run(ev).unwrap();
        assert_eq!(conflict["handoff"], true);
        assert_eq!(conflict["verified"], false);
        assert!(run(json!({"op":"semantic-bindings","path":"../other.ts","term":""})).is_err());
        c.cancel();
        assert_eq!(run(arg), Err(Error::Cancelled));
    }
}
