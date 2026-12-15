//! Relational forms compile to one existing scoped lookup. Only a complete
//! table can establish a total, a count or the absence of equal pairs.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Operation {
    Count,
    Sum,
    Join,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Relational {
    version: u8,
    lookup: Intent,
    operation: Operation,
    key: Field,
    all_of: Vec<Equals>,
}
pub struct Query<'a> {
    lookup: Plan<'a>,
    spec: Relational,
}
#[derive(Debug, Serialize, PartialEq, Eq)]
pub enum Value {
    Count(u64),
    Sum(u64),
    EqualPairs(Vec<[String; 2]>),
}
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Derivation {
    pub source: Proof,
    pub selected: Vec<String>,
    pub value: Value,
    pub complete_for_named_rows: bool,
    spec: Relational,
}

fn numeric(f: Field) -> bool {
    matches!(
        f,
        Field::Weight | Field::Capacity | Field::Price | Field::Priority
    )
}
fn validate(f: Field, v: &str) -> Result<()> {
    if numeric(f) {
        revision(v)?;
    } else if !atom(v) {
        return Err(Rejection::Unsupported);
    }
    Ok(())
}
impl Workspace {
    /// count|sum|join <ids> <key> [at <revision>] [where <field>=<value> [and ...]]
    pub fn compile_table<'a>(
        &'a self,
        text: &str,
        paths: &[&str],
        limits: Limits,
        c: &Control,
    ) -> Result<Query<'a>> {
        guard(c)?;
        if text.len() > 1024 {
            return Err(Rejection::Resource);
        }
        if self.filter.contains_secret(text) {
            return Err(Rejection::Scope);
        }
        let words: Vec<_> = text.split(' ').collect();
        let [op, ids, name, tail @ ..] = words.as_slice() else {
            return Err(Rejection::Unsupported);
        };
        let mut rest = tail;
        let key = field(name)?;
        let operation = match *op {
            "sum" if numeric(key) => Operation::Sum,
            "count" => Operation::Count,
            "join" => Operation::Join,
            _ => return Err(Rejection::Unsupported),
        };
        let mut columns = vec![key];
        let mut names = vec![*name];
        let mut all_of = Vec::<Equals>::new();
        let mut target = String::new();
        if let ["at", time, tail @ ..] = rest {
            target = format!(" at {}", revision(time)?);
            rest = tail;
        }
        while !rest.is_empty() {
            guard(c)?;
            let [conj, clause, tail @ ..] = rest else {
                return Err(Rejection::Unsupported);
            };
            if *conj != if all_of.is_empty() { "where" } else { "and" } {
                return Err(Rejection::Unsupported);
            }
            if all_of.len() == 4 {
                return Err(Rejection::Resource);
            }
            let (n, v) = clause.split_once('=').ok_or(Rejection::Unsupported)?;
            let f = field(n)?;
            validate(f, v)?;
            if all_of.iter().any(|x| x.field == f) {
                return Err(Rejection::Ambiguous);
            }
            if !columns.contains(&f) {
                columns.push(f);
                names.push(n)
            }
            all_of.push(Equals {
                field: f,
                value: v.to_owned(),
            });
            rest = tail;
        }
        let lookup = self.compile_lookup(
            &format!("lookup {ids} {}{target}", names.join(",")),
            paths,
            limits,
            c,
        )?;
        let size = lookup.intent.entities.len();
        if operation == Operation::Join && size < 2 {
            return Err(Rejection::Unsupported);
        }
        let steps = lookup.steps().len()
            + size * (1 + all_of.len())
            + if operation == Operation::Join {
                size * (size - 1) / 2
            } else {
                0
            };
        if steps > usize::from(limits.steps) {
            return Err(Rejection::Resource);
        }
        Ok(Query {
            spec: Relational {
                version: 1,
                lookup: lookup.intent.clone(),
                key,
                all_of,
                operation,
            },
            lookup,
        })
    }
}

impl Query<'_> {
    pub fn check_proposal(&self, wire: &[u8], c: &Control) -> Result<()> {
        guard(c)?;
        if wire.len() > 16384 {
            return Err(Rejection::Resource);
        }
        let plan: Relational =
            serde_json::from_slice(wire).map_err(|_| Rejection::InvalidProposal)?;
        if plan != self.spec
            || serde_json::from_slice::<serde_json::Value>(wire).ok()
                != Some(serde_json::json!(self.spec))
        {
            return Err(Rejection::InvalidProposal);
        }
        guard(c)
    }
    pub fn execute(&self, c: &Control) -> Result<Derivation> {
        let source = self.lookup.execute(c)?;
        let mut selected = vec![];
        let mut sum = 0u64;
        let mut groups: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        let mut pairs = vec![];
        for row in source.values().chunks_exact(self.spec.lookup.fields.len()) {
            guard(c)?;
            for v in row {
                validate(v.field, &v.value)?
            }
            if self
                .spec
                .all_of
                .iter()
                .any(|f| !row.iter().any(|v| v.field == f.field && v.value == f.value))
            {
                continue;
            }
            let entry = &row[0];
            if self.spec.operation == Operation::Sum {
                sum = sum
                    .checked_add(revision(&entry.value)?)
                    .ok_or(Rejection::Resource)?;
            }
            if self.spec.operation == Operation::Join {
                let matched = groups.entry(&entry.value).or_default();
                for prev in matched.iter() {
                    pairs.push([prev.clone(), entry.entity.clone()])
                }
                matched.push(entry.entity.clone());
            }
            selected.push(entry.entity.clone());
        }
        let value = match self.spec.operation {
            Operation::Count => Value::Count(selected.len() as u64),
            Operation::Sum => Value::Sum(sum),
            Operation::Join => Value::EqualPairs(pairs),
        };
        guard(c)?;
        Ok(Derivation {
            spec: self.spec.clone(),
            source,
            selected,
            value,
            complete_for_named_rows: true,
        })
    }
    pub fn verify(&self, proof: &Derivation, c: &Control) -> Result<()> {
        if self.execute(c)? != *proof {
            return Err(Rejection::Changed);
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Suggestion {
    operation: String,
    entity: String,
    field: Field,
}
impl Plan<'_> {
    /// The proposer never supplies paths, resource limits or permissions.
    /// Its smaller language cannot represent filters, revisions or joins.
    pub fn check_suggestion(&self, bytes: &[u8], c: &Control) -> Result<()> {
        guard(c)?;
        if bytes.len() > 1024 {
            return Err(Rejection::Resource);
        }
        let s: Suggestion =
            serde_json::from_slice(bytes).map_err(|_| Rejection::InvalidProposal)?;
        let i = &self.intent;
        if s.operation != "record_lookup"
            || i.entities.as_slice() != [s.entity]
            || i.fields.as_slice() != [s.field]
            || i.equals.is_some()
            || i.at_revision.is_some()
        {
            return Err(Rejection::InvalidProposal);
        }
        guard(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Duration};
    #[test]
    fn closed_numeric_domains_and_typed_pairs() {
        let d = tempfile::tempdir().unwrap();
        let w = Workspace::open(d.path(), &[]).unwrap();
        let c = Control::new(Duration::from_secs(3));
        let p = d.path().join("p.txt");
        let corpus = "Record X-1 color @3: red.\nRecord X-1 state @3: done.\nRecord X-1 price @3: 3.\nRecord X-2 color @3: red.\nRecord X-2 price @3: 5.\nRecord X-2 state @3: idle.";
        fs::write(&p, corpus).unwrap();
        let run = |q| w.compile_table(q, &["p.txt"], Limits::default(), &c);
        for (q, expected) in [
            ("sum X-1,X-2 price at 3", Value::Sum(8)),
            (
                "join X-2,X-1 color at 3",
                Value::EqualPairs(vec![["X-2".into(), "X-1".into()]]),
            ),
            (
                "count X-1,X-2 color at 3 where state=done and price=3",
                Value::Count(1),
            ),
            (
                "count X-1,X-2 price at 3 where state=absent",
                Value::Count(0),
            ),
        ] {
            let a = run(q).unwrap();
            let mut proof = a.execute(&c).unwrap();
            assert_eq!(proof.value, expected);
            a.verify(&proof, &c).unwrap();
            proof.value = Value::Sum(101);
            assert!(a.verify(&proof, &c).is_err());
            let mut proposal = serde_json::json!(a.spec);
            a.check_proposal(proposal.to_string().as_bytes(), &c)
                .unwrap();
            for k in ["key", "operation", "version", "lookup", "all_of", "paths"] {
                let saved = proposal.clone();
                proposal[k] = serde_json::json!(false);
                assert!(
                    a.check_proposal(proposal.to_string().as_bytes(), &c)
                        .is_err()
                );
                proposal = saved;
            }
        }
        for s in [
            "sum X-1 color",
            "join X-1 price",
            "count X-1 color at 03",
            "sum X-1 price where color=x or price=4",
            "count X-1 color at 3 where price=4kg",
            "count X-1 color where color=x and color=y",
            "sum X-1 price at 3 extra",
        ] {
            assert!(run(s).is_err())
        }
        let a = run("sum X-1,X-2 price at 3").unwrap();
        assert!(
            run("count X-1,X-3 price at 3")
                .unwrap()
                .execute(&c)
                .is_err()
        );
        fs::write(&p, corpus.replace(": 3.", ": 18446744073709551615.")).unwrap();
        assert_eq!(a.execute(&c), Err(Rejection::Resource));
        fs::write(&p, corpus.replace(": 3.", ": 3kg.")).unwrap();
        assert!(a.execute(&c).is_err());
        c.cancel();
        assert!(matches!(a.execute(&c), Err(Rejection::Cancelled)));
    }
    #[test]
    fn suggestion_is_not_authority() {
        let d = tempfile::tempdir().unwrap();
        let w = Workspace::open(d.path(), &[]).unwrap();
        let c = Control::new(Duration::from_secs(2));
        let s = br#"{"operation":"record_lookup","entity":"P-41","field":"color"}"#;
        for (i, q) in [
            "lookup P-41 color",
            "lookup P-41 color at 1",
            "lookup P-41 color where color=red",
            "lookup P-41,P-42 color",
            "lookup P-41 color,state",
            "lookup P-41 price",
        ]
        .iter()
        .enumerate()
        {
            let a = w
                .compile_lookup(q, &["p.txt"], Limits::default(), &c)
                .unwrap();
            assert_eq!(i == 0, a.check_suggestion(s, &c).is_ok());
            for m in [s.as_slice(),br#"{"operation":"record_lookup","entity":"P-41","field":"color","paths":["p.txt"]}"#,br#"{"operation":"record_lookup","entity":"P-41","field":"color","entity":"P-41"}"#].into_iter().skip(1){assert!(a.check_suggestion(m,&c).is_err())}
        }
    }
}
