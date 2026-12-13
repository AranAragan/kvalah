//! Read-only, owner-scoped proposals. A model may suggest a rule and argument list.
//! Only the deterministic compiler selects the authorized source and revision.
use super::{
    Control, Field, Limits, Proof, Rejection, Result, Workspace, atom, entity, field, guard, list,
    relations, revision,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
const SOURCE: &str = "records.txt";

fn agree(question: &str, hypothesis: &str) -> Result<String> {
    if question.len() > 240 || hypothesis.len() > 240 || !question.is_ascii() {
        return Err(Rejection::Resource);
    }
    let tokens = question.split(' ').collect::<Vec<_>>();
    let [op, key, "for", ids, "at", version, rest @ ..] = tokens.as_slice() else {
        return Err(Rejection::Unsupported);
    };
    if !matches!(*op, "sum" | "count" | "join" | "lookup" | "dependencies") {
        return Err(Rejection::Unsupported);
    }
    let names = list(ids, |s| {
        if entity(s) {
            Ok(s.to_owned())
        } else {
            Err(Rejection::Unsupported)
        }
    })?;
    let f = field(key)?;
    if (*op == "dependencies" && (names.len() != 1 || f != Field::Label))
        || (*op == "lookup" && names.len() != 1)
    {
        return Err(Rejection::Ambiguous);
    }
    let mut expected = format!("{op} {ids} {key} at {}", revision(version)?);
    match rest {
        [] => (),
        ["where", condition] if matches!(*op, "sum" | "count" | "join") => {
            let (k, v) = condition.split_once('=').ok_or(Rejection::Unsupported)?;
            field(k)?;
            if !atom(v) {
                return Err(Rejection::Unsupported);
            }
            expected.push_str(&format!(" where {condition}"));
        }
        _ => return Err(Rejection::Unsupported),
    }
    if expected != hypothesis.trim() {
        return Err(Rejection::InvalidProposal);
    }
    Ok(expected)
}

fn verified_lookup(w: &Workspace, text: &str, c: &Control) -> Result<Proof> {
    let p = w.compile_lookup(text, &[SOURCE], Limits::default(), c)?;
    let evidence = p.execute(c)?;
    evidence.recheck(&p, c)?;
    if evidence.values().len() != 1 {
        return Err(Rejection::Incomplete);
    }
    Ok(evidence)
}
impl Workspace {
    pub fn check_statement(&self, question: &str, hypothesis: &str, c: &Control) -> Result<Value> {
        guard(c)?;
        if self.filter.contains_secret(question) || self.filter.contains_secret(hypothesis) {
            return Err(Rejection::Filtered);
        }
        let proposal = agree(question, hypothesis)?;
        let words: Vec<_> = proposal.split(' ').collect();
        let mut chain = vec![];
        let mut snapshot = String::new();
        let mut facts = vec![];
        let result = match words[0] {
            "dependencies" | "lookup" => {
                let mut id = words[1].to_string();
                let mut seen = BTreeSet::new();
                loop {
                    if seen.len() >= 8 {
                        return Err(Rejection::Resource);
                    }
                    if !seen.insert(id.clone()) {
                        return Err(Rejection::Contradiction);
                    }
                    let query = format!("lookup {id} {} at {}", words[2], words[4]);
                    let p = verified_lookup(self, &query, c)?;
                    let v = &p.values()[0];
                    if v.entity != id || v.revision != Some(revision(words[4])?) {
                        return Err(Rejection::Changed);
                    }
                    if !snapshot.is_empty() && snapshot != p.snapshot() {
                        return Err(Rejection::Changed);
                    }
                    snapshot = p.snapshot().to_owned();
                    facts.push(json!(v));
                    chain.push(json!([id, v.value]));
                    if words[0] == "lookup" {
                        break json!(v.value);
                    }
                    if v.value == "end" {
                        break json!(chain);
                    }
                    if !entity(&v.value) {
                        return Err(Rejection::Unsupported);
                    }
                    id.clone_from(&v.value);
                }
            }
            _ => {
                let q = self.compile_table(&proposal, &[SOURCE], Limits::default(), c)?;
                let proof = q.execute(c)?;
                q.verify(&proof, c)?;
                if !proof.complete_for_named_rows {
                    return Err(Rejection::Incomplete);
                }
                snapshot = proof.source.snapshot().to_string();
                let mut rows = std::collections::HashMap::new();
                for item in proof.source.values() {
                    if item.revision != Some(revision(words[4])?) {
                        return Err(Rejection::Changed);
                    }
                    rows.insert(
                        (item.entity.as_str(), item.field as u8),
                        item.value.as_str(),
                    );
                    facts.push(json!(item));
                }
                // Second evaluator works over observed cells, independently of Query selection.
                let mut selected = Vec::new();
                let mut numbers = Vec::new();
                let key = field(words[2])?;
                for id in words[1].split(',') {
                    if let Some(condition) = words.get(6) {
                        let (k, v) = condition.split_once('=').ok_or(Rejection::Incomplete)?;
                        if *rows
                            .get(&(id, field(k)? as u8))
                            .ok_or(Rejection::Incomplete)?
                            != v
                        {
                            continue;
                        }
                    }
                    selected.push(id);
                    numbers.push(*rows.get(&(id, key as u8)).ok_or(Rejection::Incomplete)?);
                }
                if selected != proof.selected {
                    return Err(Rejection::Changed);
                }
                match &proof.value {
                    relations::Value::Sum(total) => {
                        let mut x = 0_u64;
                        for n in numbers {
                            x = x.checked_add(revision(n)?).ok_or(Rejection::Resource)?;
                            chain.push(json!({"accumulated":x}));
                        }
                        if *total != x {
                            return Err(Rejection::Changed);
                        }
                    }
                    relations::Value::Count(n) if *n == selected.len() as u64 => {
                        chain.push(json!(selected))
                    }
                    relations::Value::EqualPairs(pairs) => {
                        let mut joined = vec![];
                        for (i, value) in numbers.iter().enumerate() {
                            for j in i + 1..numbers.len() {
                                if numbers[j] == *value {
                                    joined.push([selected[i], selected[j]]);
                                }
                            }
                        }
                        if &joined != pairs {
                            return Err(Rejection::Changed);
                        }
                        chain.push(json!(joined));
                    }
                    _ => return Err(Rejection::Changed),
                }
                json!(proof.value)
            }
        };
        guard(c)?;
        Ok(
            json!({"status":"VERIFIED","question":question,"proposal":proposal,"source":SOURCE,
   "revision":words[4],"snapshot":snapshot,"observed":facts,"rule":words[0],"derivation":chain,"conclusion":result,
   "verified_by":"scoped replay and cell checks"}),
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Duration};
    #[test]
    fn proposals_cannot_change_arguments_or_expand_authority() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(SOURCE);
        let c = Control::new(Duration::from_secs(4));
        let text = "Record X-1 price @3: 3.\nRecord X-2 price @3: 5.\nRecord X-1 state @3: done.\nRecord X-2 state @3: idle.\nRecord X-1 label @3: X-2.\nRecord X-2 label @3: end.";
        fs::write(&p, text).unwrap();
        let w = Workspace::open(d.path(), &[]).unwrap();
        let q = "sum price for X-1,X-2 at 3";
        let intent = "sum X-1,X-2 price at 3";
        let check = |q: &str, i: &str| w.check_statement(q, i, &c);
        assert_eq!(check(q, intent).unwrap()["conclusion"]["Sum"], 8);
        assert_eq!(
            check(
                "count price for X-1,X-2 at 3 where state=done",
                "count X-1,X-2 price at 3 where state=done"
            )
            .unwrap()["conclusion"]["Count"],
            1
        );
        assert_eq!(
            check("lookup price for X-1 at 3", "lookup X-1 price at 3").unwrap()["conclusion"],
            "3"
        );
        assert!(check("join state for X-1,X-2 at 3", "join X-1,X-2 state at 3").is_ok());
        assert!(
            check(
                "dependencies label for X-1 at 3",
                "dependencies X-1 label at 3"
            )
            .is_ok()
        );
        for bad in [
            "count X-1,X-2 price at 3",
            "sum X-1 price at 3",
            "sum X-1,X-2 price at 2",
            "sum ../secrets price at 3",
            "delete X-1",
        ] {
            assert_eq!(check(q, bad), Err(Rejection::InvalidProposal));
        }
        fs::write(&p, format!("{text}\nRecord X-2 price @3: 7.")).unwrap();
        assert_eq!(check(q, intent), Err(Rejection::Contradiction));
        fs::write(&p, "Record X-1 price @3: 3.").unwrap();
        assert!(check(q, intent).is_err());
    }
}
