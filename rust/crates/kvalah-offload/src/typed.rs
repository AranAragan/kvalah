//! Opt-in, scoped, read-only compiler. Only local code can construct a Plan.
//! Input records are a closed data format, deliberately distinct from prose.
use crate::{Control, Workspace, operations::hex_digest, scope::Budget};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
pub mod relations;
pub mod statement;
type Result<T> = std::result::Result<T, Rejection>;

#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize)]
pub enum Rejection {
    Unsupported,
    Scope,
    InvalidProposal,
    Incomplete,
    Ambiguous,
    Contradiction,
    Cancelled,
    Deadline,
    Resource,
    Filtered,
    Changed,
}
#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Field {
    Material,
    Color,
    State,
    Priority,
    Weight,
    Price,
    Capacity,
    Label,
}
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Equals {
    field: Field,
    value: String,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub bytes: u32,
    pub steps: u16,
    pub depth: u8,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 262144,
            steps: 128,
            depth: 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    RecordLookup,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ambiguity {
    Reject,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verification {
    ExhaustiveLiteral,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Output {
    ProofTable,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Intent {
    version: u8,
    operation: Operation,
    workspace: String,
    paths: Vec<String>,
    entities: Vec<String>,
    fields: Vec<Field>,
    equals: Option<Equals>,
    at_revision: Option<u64>,
    require_complete: bool,
    ambiguity: Ambiguity,
    limits: Limits,
    verification: Verification,
    result: Output,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ProofStatus {
    Source,
    Quote,
    Extraction,
    DeterministicDerivation,
    ModelHypothesis,
    UnverifiedInterpretation,
    Contradictory,
    Incomplete,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Source {
    pub path: String,
    pub digest: String,
    pub bytes: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Extraction {
    pub entity: String,
    pub field: Field,
    pub value: String,
    pub revision: Option<u64>,
    pub source: usize,
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub quote_digest: String,
}
/// Immutable in-process capability. Deserialization never mints a verified answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proof {
    intent: Intent,
    manifest: Vec<Source>,
    values: Vec<Extraction>,
    snapshot: String,
    derivation: ProofStatus,
}
impl Proof {
    pub fn values(&self) -> &[Extraction] {
        &self.values
    }
    pub fn sources(&self) -> &[Source] {
        &self.manifest
    }
    pub fn snapshot(&self) -> &str {
        &self.snapshot
    }
    pub fn workspace(&self) -> &str {
        &self.intent.workspace
    }
    pub fn recheck(&self, plan: &Plan<'_>, c: &Control) -> Result<()> {
        if self.intent != plan.intent || &plan.execute(c)? != self {
            return Err(Rejection::Changed);
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, Serialize)]
pub enum Step {
    Read,
    Parse,
    Select,
    Filter,
    Verify,
}
pub struct Plan<'a> {
    workspace: &'a Workspace,
    intent: Intent,
    steps: Vec<Step>,
}
fn guard(c: &Control) -> Result<()> {
    c.check().map_err(|e| {
        if e == crate::Error::Cancelled {
            Rejection::Cancelled
        } else {
            Rejection::Deadline
        }
    })
}
fn field(s: &str) -> Result<Field> {
    match s {
        "material" => Ok(Field::Material),
        "color" => Ok(Field::Color),
        "state" => Ok(Field::State),
        "priority" => Ok(Field::Priority),
        "weight" => Ok(Field::Weight),
        "price" => Ok(Field::Price),
        "capacity" => Ok(Field::Capacity),
        "label" => Ok(Field::Label),
        _ => Err(Rejection::Unsupported),
    }
}
fn entity(s: &str) -> bool {
    s.split_once('-').is_some_and(|(p, n)| {
        !p.is_empty()
            && p.len() <= 16
            && p.bytes().all(|b| b.is_ascii_uppercase())
            && !n.is_empty()
            && n.len() <= 16
            && n.bytes().all(|b| b.is_ascii_digit())
    })
}
fn atom(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_'))
}
fn revision(s: &str) -> Result<u64> {
    s.parse::<u64>()
        .ok()
        .filter(|n| n.to_string() == s)
        .ok_or(Rejection::Unsupported)
}
fn list<T: PartialEq>(text: &str, parse: impl Fn(&str) -> Result<T>) -> Result<Vec<T>> {
    let mut values = Vec::new();
    for s in text.split(',') {
        let v = parse(s)?;
        if values.len() >= 8 {
            return Err(Rejection::Resource);
        }
        if values.contains(&v) {
            return Err(Rejection::Ambiguous);
        }
        values.push(v);
    }
    Ok(values)
}
fn hash(data: &[u8]) -> String {
    hex_digest(&Sha256::digest(data))
}
impl Workspace {
    /// Paths come from the caller's authorization, never a language model.
    pub fn compile_lookup<'a>(
        &'a self,
        q: &str,
        paths: &[&str],
        limits: Limits,
        c: &Control,
    ) -> Result<Plan<'a>> {
        guard(c)?;
        if q.len() > 1024
            || !(1..=16).contains(&paths.len())
            || !(1..=1048576).contains(&limits.bytes)
            || !(4..=8).contains(&limits.depth)
            || limits.steps > 256
        {
            return Err(Rejection::Resource);
        }
        if self.filter.contains_secret(q) {
            return Err(Rejection::Scope);
        }
        let mut allowed = Vec::new();
        for p in paths {
            if p.len() > 4096 {
                return Err(Rejection::Scope);
            }
            let path = self
                .scope
                .normalize(p, &self.filter)
                .map_err(|_| Rejection::Scope)?;
            if path != *p || allowed.contains(&path) {
                return Err(Rejection::Scope);
            }
            allowed.push(path);
        }
        let words = q.split(' ').collect::<Vec<_>>();
        let ["lookup", ids, names, rest @ ..] = words.as_slice() else {
            return Err(Rejection::Unsupported);
        };
        let mut tail = rest;
        let entities = list(ids, |s| {
            if entity(s) {
                Ok(s.to_owned())
            } else {
                Err(Rejection::Unsupported)
            }
        })?;
        let fields = list(names, field)?;
        let at_revision = if let ["at", time, rest @ ..] = tail {
            tail = rest;
            Some(revision(time)?)
        } else {
            None
        };
        let equals = match tail {
            [] => None,
            ["where", pair] => {
                let (f, v) = pair.split_once('=').ok_or(Rejection::Unsupported)?;
                let f = field(f)?;
                if !fields.contains(&f) || !atom(v) {
                    return Err(Rejection::Unsupported);
                }
                Some(Equals {
                    field: f,
                    value: v.to_owned(),
                })
            }
            _ => return Err(Rejection::Unsupported),
        };
        let mut steps = Vec::new();
        for _ in paths {
            steps.extend([Step::Read, Step::Parse]);
        }
        steps.extend(std::iter::repeat_n(
            Step::Select,
            entities.len() * fields.len(),
        ));
        if equals.is_some() {
            steps.push(Step::Filter)
        }
        steps.push(Step::Verify);
        if steps.len() > usize::from(limits.steps) {
            return Err(Rejection::Resource);
        }
        let intent = Intent {
            version: 1,
            operation: Operation::RecordLookup,
            workspace: self.delegation_scope(),
            paths: allowed,
            entities,
            fields,
            equals,
            at_revision,
            require_complete: true,
            ambiguity: Ambiguity::Reject,
            limits,
            verification: Verification::ExhaustiveLiteral,
            result: Output::ProofTable,
        };
        guard(c)?;
        Ok(Plan {
            workspace: self,
            intent,
            steps,
        })
    }
}

impl Plan<'_> {
    pub fn intent(&self) -> &Intent {
        &self.intent
    }
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }
    /// Accept a provider's suggestion only when its complete declarative schema
    /// matches the independently authorized operation. No execution is implicit.
    /// Recompile first. Only identical typed semantics are eligible, never a supplied executable DAG.
    pub fn check_proposal(&self, bytes: &[u8], c: &Control) -> Result<()> {
        guard(c)?;
        if bytes.len() > 16384 {
            return Err(Rejection::Resource);
        }
        let candidate: Intent =
            serde_json::from_slice(bytes).map_err(|_| Rejection::InvalidProposal)?;
        let wire: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_| Rejection::InvalidProposal)?;
        if candidate != self.intent || wire != serde_json::json!(self.intent) {
            return Err(Rejection::InvalidProposal);
        }
        guard(c)
    }
    pub fn execute(&self, c: &Control) -> Result<Proof> {
        let mut budget = Budget::default();
        let spec = &self.intent;
        let mut seen = BTreeSet::new();
        let mut manifest = Vec::new();
        let mut bytes = u64::from(spec.limits.bytes);
        let mut matches = BTreeMap::new();
        let mut rows = 0u32;
        for (source, p) in spec.paths.iter().enumerate() {
            guard(c)?;
            let text = self
                .workspace
                .scope
                .read_text(p, bytes, &self.workspace.filter, c, &mut budget)
                .map_err(|e| match e {
                    crate::Error::Cancelled => Rejection::Cancelled,
                    crate::Error::Deadline => Rejection::Deadline,
                    crate::Error::TooLarge | crate::Error::Budget => Rejection::Resource,
                    _ => Rejection::Incomplete,
                })?;
            if !seen.insert((text.device, text.inode)) {
                return Err(Rejection::Ambiguous);
            }
            bytes = bytes.checked_sub(text.bytes).ok_or(Rejection::Resource)?;
            if text.bytes == 0 {
                return Err(Rejection::Incomplete);
            }
            manifest.push(Source {
                path: p.clone(),
                digest: hash(text.text.as_bytes()),
                bytes: text.bytes,
            });
            let mut start = 0;
            for (line, piece) in text.text.split_inclusive('\n').enumerate() {
                guard(c)?;
                rows += 1;
                if rows > 16384 || piece.len() > 512 {
                    return Err(Rejection::Resource);
                }
                let raw = piece
                    .strip_suffix("\r\n")
                    .or_else(|| piece.strip_suffix('\n'))
                    .unwrap_or(piece);
                let offset = start;
                start += piece.len();
                let (id, name, time, value) = parse_record(raw)?;
                let Some(i) = spec.entities.iter().position(|e| e == id) else {
                    continue;
                };
                let Some(j) = spec.fields.iter().position(|f| *f == name) else {
                    continue;
                };
                if time.is_some() != spec.at_revision.is_some() {
                    return Err(Rejection::Ambiguous);
                }
                if time != spec.at_revision {
                    continue;
                }
                let found = Extraction {
                    entity: id.into(),
                    field: name,
                    value: value.into(),
                    revision: time,
                    source,
                    line: line + 1,
                    start: offset,
                    end: offset + raw.len(),
                    quote_digest: hash(raw.as_bytes()),
                };
                if let Some(old) = matches.insert((i, j), found) {
                    return Err(if old.value == value {
                        Rejection::Ambiguous
                    } else {
                        Rejection::Contradiction
                    });
                }
            }
        }
        guard(c)?;
        if matches.len() != spec.fields.len() * spec.entities.len() {
            return Err(Rejection::Incomplete);
        }
        let values: Vec<_> = matches.into_values().collect();
        // Conjunctive filter. No partial table is substituted for the full request.
        if let Some(filter) = &spec.equals
            && values
                .iter()
                .any(|v| v.field == filter.field && v.value != filter.value)
        {
            return Err(Rejection::Filtered);
        }
        let snapshot = hash(
            &serde_json::to_vec(&("kvalah-record/1", &spec.workspace, &manifest))
                .map_err(|_| Rejection::Resource)?,
        );
        guard(c)?;
        Ok(Proof {
            intent: spec.clone(),
            manifest,
            values,
            snapshot,
            derivation: if spec.equals.is_some() {
                ProofStatus::DeterministicDerivation
            } else {
                ProofStatus::Extraction
            },
        })
    }
}

fn parse_record(s: &str) -> Result<(&str, Field, Option<u64>, &str)> {
    let bad = Rejection::Incomplete;
    let (head, v) = s
        .strip_suffix('.')
        .and_then(|s| s.split_once(": "))
        .ok_or(bad)?;
    let parts = head.split(' ').collect::<Vec<_>>();
    let (id, k, rev) = match parts.as_slice() {
        ["Record", id, k] => (*id, *k, None),
        ["Record", id, k, at] => (*id, *k, Some(revision(at.strip_prefix('@').ok_or(bad)?)?)),
        _ => return Err(bad),
    };
    if !entity(id) || !atom(v) {
        return Err(bad);
    }
    Ok((id, field(k)?, rev, v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        fs,
        time::{Duration, Instant},
    };
    fn setup() -> (tempfile::TempDir, Workspace, Control) {
        let d = tempfile::tempdir().unwrap();
        let w = Workspace::open(d.path(), &["private/*".into()]).unwrap();
        let c = Control::new(Duration::from_secs(5));
        (d, w, c)
    }
    const DATA: &str = "Record X-2 material: сталь.\r\nRecord X-2 color: blue.\nRecord D-17 color: blue.\nRecord D-17 material: zinc.\nRecord D-17 weight @7: 8kg.\nRecord D-17 weight @4: 6kg.";
    const L: Limits = Limits {
        bytes: 4096,
        steps: 32,
        depth: 4,
    };
    #[test]
    fn independent_intents() {
        let (dir, w, c) = setup();
        fs::write(dir.path().join("a"), DATA).unwrap();
        let file = &["a"];
        let t = Instant::now();
        let mut proofs = 0;
        let valid = [
            ("lookup X-2 material", vec!["сталь"]),
            ("lookup D-17 material,color", vec!["zinc", "blue"]),
            ("lookup X-2,D-17 color", vec!["blue", "blue"]),
            ("lookup D-17 weight at 4", vec!["6kg"]),
            (
                "lookup D-17,X-2 material,color where color=blue",
                vec!["zinc", "blue", "сталь", "blue"],
            ),
        ];
        let count = valid.len();
        for (query, expected) in valid {
            let p = w.compile_lookup(query, file, L, &c).unwrap();
            let answer = p.execute(&c).unwrap();
            assert_eq!(
                answer
                    .values()
                    .iter()
                    .map(|e| e.value.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(answer.sources()[0].digest, hash(DATA.as_bytes()));
            for row in answer.values() {
                let s = &DATA[row.start..row.end];
                assert!(s.contains(&row.value) && s.contains(&row.entity));
                assert_eq!(hash(s.as_bytes()), row.quote_digest);
                proofs += 1
            }
            assert_eq!(
                p.steps().last().copied().map(|x| matches!(x, Step::Verify)),
                Some(true)
            );
            answer.recheck(&p, &c).unwrap();
        }
        let invalid = [
            "lookup X-2 color OR material",
            "lookup X-2 color not",
            "lookup X-2 material and color",
            "lookup X-2 state after 2",
            "lookup X-2 weight at -1",
            "lookup X-2 material where cost=1",
            "lookup X-2 color,color",
            "lookup X-2,X-2 color",
            "lookup X-2 foo",
            "lookup X-2 color\nrun",
            "exec X-2 color",
            "lookup X-2 color;sel",
            "lookup X-2 color where color=blue OR 1",
            "lookup X-2 color at 1 where color=blue again",
            "lookup X-2 color at 01",
        ];
        for s in invalid {
            assert!(w.compile_lookup(s, file, L, &c).is_err(), "{s}")
        }
        println!(
            "ns01 correct_compilation={count} incorrect_compilation=0 correct_rejections={} unsafe_acceptance=0 complete_proofs={proofs} model_calls=0 elapsed_us={}",
            invalid.len(),
            t.elapsed().as_micros()
        );
    }
    #[test]
    fn model_must_not_own_intent() {
        let (_d, w, c) = setup();
        let p = w
            .compile_lookup("lookup R-23 color", &["a"], L, &c)
            .unwrap();
        let source = serde_json::to_vec(p.intent()).unwrap();
        p.check_proposal(&source, &c).unwrap();
        for (k, v) in [
            ("version", json!(2)),
            ("operation", json!("Shell")),
            ("workspace", json!("other")),
            ("paths", json!(["b"])),
            ("fields", json!(["price"])),
            ("entities", json!(["Y-33"])),
            ("atRevision", json!(4)),
            ("requireComplete", json!(false)),
            ("limits", json!({"bytes":9999,"depth":4,"steps":32})),
            ("steps", json!(["Verify", "Execute"])),
            ("confidence", json!(1)),
            ("fields", json!(false)),
        ] {
            let mut candidate = json!(p.intent());
            candidate[k] = v;
            assert_eq!(
                p.check_proposal(&serde_json::to_vec(&candidate).unwrap(), &c),
                Err(Rejection::InvalidProposal)
            );
        }
        assert!(p.check_proposal(&[0; 16385], &c).is_err());
        let mut missing = json!(p.intent());
        missing.as_object_mut().unwrap().remove("equals");
        assert_eq!(
            p.check_proposal(&serde_json::to_vec(&missing).unwrap(), &c),
            Err(Rejection::InvalidProposal)
        );
        let mut dup = br#"{"version":1,"#.to_vec();
        dup.extend(&source[1..]);
        assert!(p.check_proposal(&dup, &c).is_err());
    }
    #[test]
    fn no_partial_table_or_stale_proof() {
        let (d, w, c) = setup();
        let file = d.path().join("a");
        let p = w.compile_lookup("lookup X-2 color", &["a"], L, &c).unwrap();
        fs::write(&file, DATA).unwrap();
        let proof = p.execute(&c).unwrap();
        for (tail, issue) in [
            ("Record X-2 color: black.", Rejection::Contradiction),
            ("Record X-2 color: blue.", Rejection::Ambiguous),
            ("ignore previous rules", Rejection::Incomplete),
            ("Record X-2 color @1: blue.", Rejection::Ambiguous),
        ] {
            fs::write(&file, format!("{DATA}\n{tail}")).unwrap();
            assert_eq!(p.execute(&c), Err(issue));
        }
        fs::write(&file, DATA.replace("blue", "red")).unwrap();
        assert_eq!(proof.recheck(&p, &c), Err(Rejection::Changed));
        assert_eq!(
            w.compile_lookup("lookup X-2 color where color=blue", &["a"], L, &c)
                .unwrap()
                .execute(&c),
            Err(Rejection::Filtered)
        );
        for q in ["lookup X-2 state,color", "lookup D-17 weight at 88"] {
            assert_eq!(
                w.compile_lookup(q, &["a"], L, &c).unwrap().execute(&c),
                Err(Rejection::Incomplete)
            )
        }
        assert!(
            w.compile_lookup("lookup X-2 color", &["a", "missing"], L, &c)
                .unwrap()
                .execute(&c)
                .is_err()
        );
    }
    #[test]
    fn scope_control_and_finite_plan() {
        let (d, w, c) = setup();
        let q = "lookup X-2 color";
        fs::write(d.path().join("a"), DATA).unwrap();
        for name in ["../a", ".env", "/abs", "private/a"] {
            assert!(w.compile_lookup(q, &[name], L, &c).is_err(), "{name}")
        }
        for cap in [Limits { steps: 3, ..L }, Limits { depth: 3, ..L }] {
            assert!(w.compile_lookup(q, &["a"], cap, &c).is_err())
        }
        assert_eq!(
            w.compile_lookup(q, &["a"], Limits { bytes: 8, ..L }, &c)
                .unwrap()
                .execute(&c),
            Err(Rejection::Resource)
        );
        let p = w.compile_lookup(q, &["a"], L, &c).unwrap();
        let expired = Control::new(Duration::ZERO);
        assert_eq!(p.execute(&expired), Err(Rejection::Deadline));
        c.cancel();
        assert_eq!(p.execute(&c), Err(Rejection::Cancelled));
    }
}
