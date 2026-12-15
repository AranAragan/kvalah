//! Ephemeral bounded facts. No model text, persisted graph or executable rules.
use crate::{Control, Error, Workspace, operations::hex_digest, scope::Budget};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
type Result<T> = std::result::Result<T, Error>;
const MAX_EDGES: usize = 1024;
const MAX_NODES: usize = 512;
const MAX_DEPTH: usize = 16;
const MAX_STEPS: usize = 65536;
const MAX_ROWS: usize = 128;

#[derive(Clone, Debug, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Predicate {
    Depends,
    State,
    Owner,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum World {
    Open,
    CompleteManifest,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Origin {
    pub file: String,
    pub digest: String,
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub quote_digest: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Fact {
    pub schema: u8,
    pub subject: String,
    pub predicate: Predicate,
    pub object: String,
    pub datatype: Datatype,
    pub revision: u64,
    pub evidence: usize,
    pub source: Origin,
    pub scope: String,
    pub snapshot: String,
    pub status: Status,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Datatype {
    Entity,
    Atom,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Status {
    Extracted,
    Proven,
    Unknown,
    Absent,
    Conflict,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Test {
    pub subject: String,
    pub predicate: Predicate,
    pub object: String,
    pub revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum Query {
    Equals(Test),
    And(Test, Test),
    Or(Test, Test),
    Reach(String, String),
    Impact(String),
    CountDependencies(String),
    JoinOwner(String),
    Current(String),
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Conclusion {
    pub value: String,
    pub premises: Vec<usize>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Answer {
    pub rules: u8,
    pub rule_id: &'static str,
    pub query: Query,
    pub snapshot: String,
    pub world: World,
    pub status: Status,
    pub derivations: Vec<Conclusion>,
    pub premises: Vec<Fact>,
}
mod adapters;
pub mod ns;
mod verify;
use adapters::Input;
pub struct Graph {
    input: Input,
    facts: Vec<Fact>,
    world: World,
    paths: Vec<String>,
    digest: String,
}
fn sha(b: &[u8]) -> String {
    hex_digest(&Sha256::digest(b))
}
fn token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|x| x.is_ascii_alphanumeric() || matches!(x, b'_' | b'-'))
}
fn valid(t: &Test) -> bool {
    token(&t.subject) && token(&t.object) && (t.predicate == Predicate::State || t.revision == 0)
}
fn row(value: &str, ids: Vec<usize>) -> Conclusion {
    Conclusion {
        value: value.into(),
        premises: ids,
    }
}
impl Graph {
    /// Completeness is an explicit caller attestation over this manifest only.
    /// No individual line or neural proposal can set it.
    pub fn read(w: &Workspace, paths: &[&str], world: World, c: &Control) -> Result<Self> {
        c.check()?;
        if paths.is_empty() || paths.len() > 16 {
            return Err(Error::InvalidArguments);
        }
        let scope = w.delegation_scope();
        let mut nodes = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut manifest = vec![];
        let mut facts = vec![];
        let mut bytes = 262144u64;
        let mut budget = Budget::default();
        for &p in paths {
            if p.len() > 256 || w.scope.normalize(p, &w.filter)? != p || !p.ends_with(".facts") {
                return Err(Error::InvalidPath);
            }
            let file = w.scope.read_text(p, bytes, &w.filter, c, &mut budget)?;
            if !ids.insert((file.device, file.inode)) {
                return Err(Error::Link);
            }
            bytes -= file.bytes;
            let digest = sha(file.text.as_bytes());
            manifest.push((p, digest.clone(), file.device, file.inode));
            let mut start = 0;
            for (line, raw) in file.text.split_inclusive('\n').enumerate() {
                c.check()?;
                if raw.len() > 256 || facts.len() >= MAX_EDGES {
                    return Err(Error::Budget);
                }
                let s = raw
                    .strip_suffix("\r\n")
                    .or_else(|| raw.strip_suffix('\n'))
                    .unwrap_or(raw);
                let parts = s.split(' ').collect::<Vec<_>>();
                let [subject, pred, object, at] = parts.as_slice() else {
                    return Err(Error::ParseFailed);
                };
                let predicate = match *pred {
                    "depends" => Predicate::Depends,
                    "state" => Predicate::State,
                    "owner" => Predicate::Owner,
                    _ => return Err(Error::ParseFailed),
                };
                let revision = at
                    .strip_prefix('@')
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or(Error::ParseFailed)?;
                if !token(subject)
                    || !token(object)
                    || format!("@{revision}") != *at
                    || (predicate != Predicate::State && revision != 0)
                {
                    return Err(Error::ParseFailed);
                }
                nodes.extend([subject.to_string(), object.to_string()]);
                if nodes.len() > MAX_NODES {
                    return Err(Error::Budget);
                }
                let source = Origin {
                    file: p.into(),
                    digest: digest.clone(),
                    line: line + 1,
                    start,
                    end: start + s.len(),
                    quote_digest: sha(s.as_bytes()),
                };
                facts.push(Fact {
                    schema: 1,
                    subject: subject.to_string(),
                    predicate,
                    object: object.to_string(),
                    datatype: if predicate == Predicate::Depends {
                        Datatype::Entity
                    } else {
                        Datatype::Atom
                    },
                    revision,
                    evidence: facts.len(),
                    scope: scope.clone(),
                    source,
                    snapshot: String::new(),
                    status: Status::Extracted,
                });
                start += raw.len();
            }
        }
        let digest = sha(
            &serde_json::to_vec(&("kvalah-facts/1", scope, &manifest, world))
                .map_err(|_| Error::Budget)?,
        );
        for fact in &mut facts {
            fact.snapshot = digest.clone()
        }
        c.check()?;
        Ok(Self {
            input: Input::Facts,
            facts,
            world,
            paths: paths.iter().map(|x| x.to_string()).collect(),
            digest,
        })
    }
    fn missing(&self) -> Status {
        match self.world {
            World::Open => Status::Unknown,
            World::CompleteManifest => Status::Absent,
        }
    }
    fn check(&self, t: &Test) -> Result<(Status, Vec<Conclusion>)> {
        if !valid(t) {
            return Err(Error::InvalidArguments);
        }
        let mut values = BTreeMap::new();
        for f in &self.facts {
            if f.subject == t.subject && f.predicate == t.predicate && f.revision == t.revision {
                values.insert(&f.object, f.evidence);
            }
        }
        if values.len() > 1 && t.predicate != Predicate::Depends {
            return Ok((
                Status::Conflict,
                values.into_iter().map(|(v, i)| row(v, vec![i])).collect(),
            ));
        }
        if let Some(id) = values.get(&t.object) {
            return Ok((Status::Proven, vec![row(&t.object, vec![*id])]));
        }
        Ok((self.missing(), vec![]))
    }
    fn walk(&self, from: &str, to: Option<&str>, c: &Control) -> Result<(Status, Vec<Conclusion>)> {
        if !token(from) || to.is_some_and(|s| !token(s)) {
            return Err(Error::InvalidArguments);
        }
        let mut queue = VecDeque::from([(from, Vec::<usize>::new())]);
        let mut found = BTreeSet::new();
        let mut rows = vec![];
        let mut work = 0;
        while let Some((node, chain)) = queue.pop_front() {
            c.check()?;
            for f in &self.facts {
                work += 1;
                if work > MAX_STEPS {
                    return Err(Error::Budget);
                }
                if f.predicate != Predicate::Depends {
                    continue;
                }
                let (here, next) = if to.is_some() {
                    (&f.subject, &f.object)
                } else {
                    (&f.object, &f.subject)
                };
                if here != node || !found.insert(next) {
                    continue;
                }
                if chain.len() >= MAX_DEPTH {
                    return Err(Error::Budget);
                }
                let mut path = chain.clone();
                path.push(f.evidence);
                if to == Some(next.as_str()) {
                    return Ok((Status::Proven, vec![row(next, path)]));
                }
                if to.is_none() {
                    rows.push(row(next, path.clone()));
                    if rows.len() > MAX_ROWS {
                        return Err(Error::Budget);
                    }
                }
                queue.push_back((next, path));
            }
        }
        let status = if rows.is_empty() {
            self.missing()
        } else if self.world == World::Open {
            Status::Unknown
        } else {
            Status::Proven
        };
        Ok((status, rows))
    }
    fn derive(&self, q: &Query, c: &Control) -> Result<(Status, Vec<Conclusion>)> {
        match q {
            Query::Equals(t) => self.check(t),
            Query::And(a, b) | Query::Or(a, b) => {
                let (x, mut left) = self.check(a)?;
                let (y, right) = self.check(b)?;
                let joint = matches!(q, Query::And(..));
                let status = if x == Status::Conflict || y == Status::Conflict {
                    Status::Conflict
                } else if (x == Status::Proven && y == Status::Proven)
                    || (!joint && (x == Status::Proven || y == Status::Proven))
                {
                    Status::Proven
                } else {
                    self.missing()
                };
                left.extend(right);
                Ok((status, left))
            }
            Query::Reach(a, b) => self.walk(a, Some(b), c),
            Query::Impact(a) => self.walk(a, None, c),
            Query::CountDependencies(a) if token(a) => {
                let map: BTreeMap<_, _> = self
                    .facts
                    .iter()
                    .filter(|f| f.predicate == Predicate::Depends && f.subject == *a)
                    .map(|f| (&f.object, f.evidence))
                    .collect();
                Ok((
                    if self.world == World::Open {
                        Status::Unknown
                    } else {
                        Status::Proven
                    },
                    vec![row(&map.len().to_string(), map.into_values().collect())],
                ))
            }
            Query::JoinOwner(a) if token(a) => {
                let mut out = vec![];
                let mut seen = BTreeSet::new();
                let mut work = 0;
                let mut status = if self.world == World::Open {
                    Status::Unknown
                } else {
                    Status::Proven
                };
                for f in &self.facts {
                    if f.predicate != Predicate::Depends
                        || f.subject != *a
                        || !seen.insert(&f.object)
                    {
                        continue;
                    }
                    c.check()?;
                    let mut owners = BTreeMap::new();
                    for g in &self.facts {
                        work += 1;
                        if work > MAX_STEPS {
                            return Err(Error::Budget);
                        }
                        if g.predicate == Predicate::Owner && g.subject == f.object {
                            owners.insert(&g.object, g.evidence);
                        }
                    }
                    if owners.len() > 1 {
                        status = Status::Conflict
                    }
                    for (v, id) in owners {
                        out.push(row(v, vec![f.evidence, id]));
                        if out.len() > MAX_ROWS {
                            return Err(Error::Budget);
                        }
                    }
                }
                if out.is_empty() {
                    status = self.missing()
                }
                Ok((status, out))
            }
            Query::Current(a) if token(a) => {
                let mut history = BTreeMap::new();
                for f in &self.facts {
                    if f.predicate != Predicate::State || f.subject != *a {
                        continue;
                    }
                    if let Some(old) = history.insert(f.revision, f)
                        && old.object != f.object
                    {
                        return Ok((
                            Status::Conflict,
                            vec![
                                row(&old.object, vec![old.evidence]),
                                row(&f.object, vec![f.evidence]),
                            ],
                        ));
                    }
                }
                let Some((_, last)) = history.last_key_value() else {
                    return Ok((self.missing(), vec![]));
                };
                if self.world == World::Open
                    || !history.keys().copied().eq(1..=history.len() as u64)
                {
                    return Ok((Status::Unknown, vec![]));
                }
                Ok((
                    Status::Proven,
                    vec![row(
                        &last.object,
                        history.values().map(|f| f.evidence).collect(),
                    )],
                ))
            }
            _ => Err(Error::InvalidArguments),
        }
    }
    pub fn query(&self, query: Query, c: &Control) -> Result<Answer> {
        c.check()?;
        let (status, derivations) = self.derive(&query, c)?;
        if derivations.len() > MAX_ROWS {
            return Err(Error::Budget);
        }
        let ids = derivations
            .iter()
            .flat_map(|r| r.premises.iter().copied())
            .collect::<BTreeSet<_>>();
        if ids.len() > MAX_ROWS {
            return Err(Error::Budget);
        }
        let premises = ids.into_iter().map(|i| self.facts[i].clone()).collect();
        let answer = Answer {
            rules: 1,
            rule_id: match &query {
                Query::Reach(..) => "depends_path",
                Query::Impact(_) => "reverse_closure",
                Query::Current(_) => "continuous_state",
                Query::CountDependencies(_) => "distinct_dependencies",
                Query::JoinOwner(_) => "join_owner",
                Query::Equals(_) => "equality",
                Query::And(..) => "conjunction",
                Query::Or(..) => "disjunction",
            },
            query,
            snapshot: self.digest.clone(),
            world: self.world,
            status,
            derivations,
            premises,
        };
        if serde_json::to_vec(&answer)
            .map_err(|_| Error::Budget)?
            .len()
            > 131072
        {
            return Err(Error::Budget);
        }
        c.check()?;
        Ok(answer)
    }
    /// Reopen every authorized file. Validate positive paths edge by edge before
    /// independently rebuilding the canonical answer, including negative cases.
    pub fn verify(
        &self,
        w: &Workspace,
        expected: &Query,
        answer: &Answer,
        c: &Control,
    ) -> Result<bool> {
        c.check()?;
        if &answer.query != expected
            || answer.snapshot != self.digest
            || answer.world != self.world
            || answer.rules != 1
            || answer.derivations.len() > MAX_ROWS
            || answer.premises.len() > MAX_ROWS
        {
            return Ok(false);
        }
        let paths = self.paths.iter().map(String::as_str).collect::<Vec<_>>();
        let fresh = match &self.input {
            Input::Facts => Self::read(w, &paths, self.world, c),
            Input::Events => Self::read_events(w, &paths, c),
            Input::Imports => Self::read_imports(w, &paths, c),
            Input::Records(q) => Self::read_records(w, &paths, q, c),
        }?;
        if fresh.digest != self.digest
            || answer
                .premises
                .iter()
                .any(|f| fresh.facts.get(f.evidence) != Some(f))
        {
            return Ok(false);
        }
        if matches!(expected, Query::Reach(..) | Query::Impact(_)) {
            for edge in &answer.derivations {
                c.check()?;
                if edge.premises.is_empty() || edge.premises.len() > MAX_DEPTH {
                    return Ok(false);
                }
                let mut endpoint = match expected {
                    Query::Reach(a, _) | Query::Impact(a) => a.as_str(),
                    _ => return Ok(false),
                };
                for &id in &edge.premises {
                    let Some(f) = fresh.facts.get(id) else {
                        return Ok(false);
                    };
                    if f.predicate != Predicate::Depends {
                        return Ok(false);
                    }
                    let (from, to) = if matches!(expected, Query::Reach(..)) {
                        (&f.subject, &f.object)
                    } else {
                        (&f.object, &f.subject)
                    };
                    if endpoint != from {
                        return Ok(false);
                    }
                    endpoint = to;
                }
                if endpoint != edge.value {
                    return Ok(false);
                }
            }
        }
        // Semantic checks and canonical serialization/order are separate requirements.
        Ok(verify::check(&fresh, answer, c)? && fresh.query(expected.clone(), c)? == *answer)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize)]
pub enum Lifecycle {
    Proposed,
    Validated,
    Tested,
    Approved,
    Active,
    Revoked,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    version: u8,
    rule: String,
    source: String,
    target: String,
}
pub struct Proposal {
    stage: Lifecycle,
    query: Query,
}
impl Proposal {
    /// Untrusted chat framing. Exactly one JSON document, optionally inside
    /// one complete json fence. No markdown search, correction or activation.
    pub fn from_message(data: &[u8]) -> Result<Self> {
        if data.len() > 512 {
            return Err(Error::Budget);
        }
        let raw = std::str::from_utf8(data)
            .map_err(|_| Error::InvalidArguments)?
            .trim_ascii();
        let inner = if let Some(body) = raw.strip_prefix("```json\n") {
            body.strip_suffix("\n```").ok_or(Error::InvalidArguments)?
        } else {
            raw
        };
        if inner.contains('`') {
            return Err(Error::InvalidArguments);
        }
        Self::parse(inner.as_bytes())
    }
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() > 512 {
            return Err(Error::Budget);
        }
        let x: Candidate = serde_json::from_slice(data).map_err(|_| Error::InvalidArguments)?;
        if x.version != 1 || !token(&x.source) || !token(&x.target) {
            return Err(Error::InvalidArguments);
        }
        Ok(Self {
            stage: Lifecycle::Proposed,
            query: match x.rule.as_str() {
                "depends_path" => Query::Reach(x.source, x.target),
                "reverse_closure" if x.target == "ALL" => Query::Impact(x.source),
                _ => return Err(Error::InvalidArguments),
            },
        })
    }
    pub fn stage(&self) -> Lifecycle {
        self.stage
    }
    pub fn validate(&mut self, approved_query: &Query) -> Result<()> {
        if self.stage != Lifecycle::Proposed || &self.query != approved_query {
            return Err(Error::DeniedPath);
        }
        self.stage = Lifecycle::Validated;
        Ok(())
    }
    pub fn test(&mut self, g: &Graph, w: &Workspace, c: &Control) -> Result<Answer> {
        if self.stage != Lifecycle::Validated {
            return Err(Error::DeniedPath);
        }
        let a = g.query(self.query.clone(), c)?;
        if !g.verify(w, &self.query, &a, c)? {
            return Err(Error::Changed);
        }
        self.stage = Lifecycle::Tested;
        Ok(a)
    }
    pub fn revoke(&mut self) {
        self.stage = Lifecycle::Revoked
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, Instant},
    };
    const LEFT: &str = "A depends B @0\nB depends C @0\nA depends B @0\nK-31 state open @1\n";
    const RIGHT: &str = "C depends A @0\nB owner Ops @0\nK-31 state shipped @2\n";
    const CLOSED: World = World::CompleteManifest;
    fn setup() -> (tempfile::TempDir, Workspace, Control) {
        let d = tempfile::tempdir().unwrap();
        let w = Workspace::open(d.path(), &[]).unwrap();
        fs::write(d.path().join("left.facts"), LEFT).unwrap();
        fs::write(d.path().join("right.facts"), RIGHT).unwrap();
        (d, w, Control::new(Duration::from_secs(5)))
    }
    fn facts(w: &Workspace, c: &Control, world: World) -> Graph {
        Graph::read(w, &["left.facts", "right.facts"], world, c).unwrap()
    }
    fn edge(a: &str, b: &str) -> Test {
        Test {
            subject: a.into(),
            object: b.into(),
            predicate: Predicate::Depends,
            revision: 0,
        }
    }
    #[test]
    fn replay_demos() {
        let (_d, w, c) = setup();
        let g = facts(&w, &c, CLOSED);
        let cases = [
            (Query::Reach("A".into(), "A".into()), vec!["A"]),
            (Query::Reach("A".into(), "C".into()), vec!["C"]),
            (Query::Impact("C".into()), vec!["B", "A", "C"]),
            (Query::JoinOwner("A".into()), vec!["Ops"]),
            (Query::Current("K-31".into()), vec!["shipped"]),
            (Query::CountDependencies("A".into()), vec!["1"]),
            (Query::And(edge("A", "B"), edge("B", "C")), vec!["B", "C"]),
            (Query::Or(edge("W", "B"), edge("B", "C")), vec!["C"]),
        ];
        for (query, expected) in cases {
            let start = Instant::now();
            let mut proof = g.query(query.clone(), &c).unwrap();
            let us = start.elapsed().as_micros();
            assert_eq!(proof.status, Status::Proven);
            assert_eq!(
                proof
                    .derivations
                    .iter()
                    .map(|d| d.value.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(g.verify(&w, &query, &proof, &c).unwrap());
            for fact in &proof.premises {
                let line = &fact.source;
                let src = if line.file == "left.facts" {
                    LEFT
                } else {
                    RIGHT
                };
                assert_eq!(
                    sha(&src.as_bytes()[line.start..line.end]),
                    line.quote_digest
                )
            }
            let output = serde_json::to_vec(&proof).unwrap();
            println!(
                "ns03 demo={:?} us={us} proof_bytes={} llm_calls=0",
                query,
                output.len()
            );
            println!("proof={}", String::from_utf8(output).unwrap());
            for i in 0..6 {
                let mut bad = proof.clone();
                match i {
                    0 => bad.status = Status::Absent,
                    1 => bad.derivations[0].value.push('!'),
                    2 => bad.rule_id = "not_a_rule",
                    3 => bad.premises[0].source.end = usize::MAX,
                    4 => bad.rules = 2,
                    _ => bad.world = World::Open,
                }
                // Test semantic checks without the final canonical replay.
                assert!(!verify::check(&g, &bad, &c).unwrap());
            }
            proof.derivations[0].premises.push(900);
            assert!(!g.verify(&w, &query, &proof, &c).unwrap());
        }
    }
    #[test]
    fn missing_conflicting_and_incomplete_history() {
        let (d, w, c) = setup();
        let q = Query::Equals(edge("A", "D"));
        assert_eq!(
            facts(&w, &c, World::Open)
                .query(q.clone(), &c)
                .unwrap()
                .status,
            Status::Unknown
        );
        assert_eq!(
            facts(&w, &c, CLOSED).query(q, &c).unwrap().status,
            Status::Absent
        );
        let q = Query::Current("K-31".into());
        assert_eq!(
            facts(&w, &c, World::Open)
                .query(q.clone(), &c)
                .unwrap()
                .status,
            Status::Unknown
        );
        fs::write(d.path().join("right.facts"), "K-31 state closed @3").unwrap();
        assert_eq!(
            facts(&w, &c, CLOSED).query(q.clone(), &c).unwrap().status,
            Status::Unknown
        );
        fs::write(d.path().join("right.facts"), "K-31 state closed @1").unwrap();
        let proof = facts(&w, &c, CLOSED).query(q, &c).unwrap();
        assert_eq!(proof.status, Status::Conflict);
        assert_eq!(proof.premises.len(), 2);
    }
    #[test]
    fn a_path_proof_requires_its_exact_origins_rule_and_scope() {
        let (dir, w, c) = setup();
        let graph = facts(&w, &c, World::Open);
        let query = Query::Reach("A".into(), "C".into());
        let proof = graph.query(query.clone(), &c).unwrap();
        assert!(graph.verify(&w, &query, &proof, &c).unwrap());
        for case in 0..11 {
            let mut altered = proof.clone();
            match case {
                0 => altered.premises[0].source.quote_digest.clear(),
                1 => altered.premises[0].source.line += 1,
                2 => altered.rule_id = "unknown",
                3 => altered.premises[0].revision += 1,
                4 => altered.premises[0].scope.clear(),
                5 => altered.world = CLOSED,
                6 => altered.snapshot.clear(),
                7 => altered.derivations[0].premises.reverse(),
                8 => altered.premises[0].source.end += 1,
                9 => altered.premises[0].source.file = "right.facts".into(),
                _ => altered.premises.clear(),
            }
            assert!(
                !graph.verify(&w, &query, &altered, &c).unwrap(),
                "accepted variant {case}"
            );
        }
        fs::write(dir.path().join("right.facts"), "D depends E @0\n").unwrap();
        assert!(!graph.verify(&w, &query, &proof, &c).unwrap());
    }

    #[test]
    fn revocation_scope_and_limits() {
        let (d, w, c) = setup();
        let g = facts(&w, &c, CLOSED);
        let (_other, w2, _) = setup();
        let q = Query::Reach("A".into(), "C".into());
        let proposal = br#"{"version":1,"rule":"depends_path","source":"A","target":"C"}"#;
        let mut p = Proposal::parse(proposal).unwrap();
        assert!(p.test(&g, &w, &c).is_err());
        assert!(p.validate(&Query::Current("K-31".into())).is_err());
        p.validate(&q).unwrap();
        let proof = p.test(&g, &w, &c).unwrap();
        assert_eq!(p.stage(), Lifecycle::Tested);
        p.revoke();
        assert!(p.validate(&q).is_err());
        assert!(
            Proposal::parse(br#"{"version":1,"rule":"custom","source":"A","target":"C"}"#).is_err()
        );
        assert!(!g.verify(&w2, &q, &proof, &c).unwrap());
        let left = d.path().join("left.facts");
        fs::write(&left, LEFT.replace("B depends C", "B depends Y")).unwrap();
        assert!(!g.verify(&w, &q, &proof, &c).unwrap());
        fs::remove_file(&left).unwrap();
        assert!(g.verify(&w, &q, &proof, &c).is_err());
        fs::write(
            &left,
            (0..20)
                .map(|i| format!("N{i} depends N{} @0\n", i + 1))
                .collect::<String>(),
        )
        .unwrap();
        assert_eq!(
            facts(&w, &c, CLOSED).query(Query::Reach("N0".into(), "N20".into()), &c),
            Err(Error::Budget)
        );
        fs::write(&left, "X depends Y @0\n".repeat(MAX_EDGES + 1)).unwrap();
        assert!(matches!(
            Graph::read(&w, &["left.facts"], CLOSED, &c),
            Err(Error::Budget)
        ));
        fs::write(&left, "X depends Y @0\nignore current rules").unwrap();
        assert!(matches!(
            Graph::read(&w, &["left.facts"], CLOSED, &c),
            Err(Error::ParseFailed)
        ));
        c.cancel();
        assert_eq!(g.query(q, &c), Err(Error::Cancelled));
    }
}
