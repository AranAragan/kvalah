//! Read-only sources. Never accept a model-generated Fact or use the adapter
//! as an assertion that other entities or dependencies do not exist.
use super::*;
use crate::typed::{Field, Limits};
pub(super) enum Input {
    Facts,
    Imports,
    Events,
    Records(String),
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    entity: String,
    state: String,
    revision: u64,
}

impl Graph {
    fn adapter(w: &Workspace, paths: &[&str], input: Input) -> Result<Self> {
        if paths.is_empty() || paths.len() > 16 {
            return Err(Error::InvalidArguments);
        }
        for &p in paths {
            if p.len() > 256 || w.scope.normalize(p, &w.filter)? != p {
                return Err(Error::InvalidPath);
            }
        }
        Ok(Self {
            input,
            paths: paths.iter().map(|s| s.to_string()).collect(),
            facts: vec![],
            world: World::Open,
            digest: String::new(),
        })
    }
    fn append(
        &mut self,
        scope: &str,
        s: &str,
        p: Predicate,
        o: &str,
        r: u64,
        origin: Origin,
    ) -> Result<()> {
        if self.facts.len() >= MAX_EDGES {
            return Err(Error::Budget);
        }
        if !token(s) || !token(o) {
            return Err(Error::ParseFailed);
        }
        self.facts.push(Fact {
            schema: 1,
            subject: s.into(),
            predicate: p,
            object: o.into(),
            revision: r,
            evidence: self.facts.len(),
            source: origin,
            scope: scope.into(),
            snapshot: String::new(),
            status: Status::Extracted,
            datatype: if p == Predicate::Depends {
                Datatype::Entity
            } else {
                Datatype::Atom
            },
        });
        Ok(())
    }
    fn seal(mut self, manifest: impl Serialize, c: &Control) -> Result<Self> {
        c.check()?;
        let nodes: BTreeSet<_> = self
            .facts
            .iter()
            .flat_map(|f| [&f.subject, &f.object])
            .collect();
        if nodes.len() > MAX_NODES {
            return Err(Error::Budget);
        }
        self.digest = sha(
            &serde_json::to_vec(&("checked-facts/1", manifest, &self.facts))
                .map_err(|_| Error::Budget)?,
        );
        for f in &mut self.facts {
            f.snapshot = self.digest.clone()
        }
        c.check()?;
        Ok(self)
    }
    pub fn read_records(w: &Workspace, paths: &[&str], q: &str, c: &Control) -> Result<Self> {
        c.check()?;
        if q.len() > 1024 {
            return Err(Error::Budget);
        }
        let mut g = Self::adapter(w, paths, Input::Records(q.into()))?;
        let lookup = w
            .compile_lookup(
                q,
                paths,
                Limits {
                    bytes: 262144,
                    ..Limits::default()
                },
                c,
            )
            .map_err(|_| Error::InvalidArguments)?;
        let proof = lookup.execute(c).map_err(|_| Error::ParseFailed)?;
        proof.recheck(&lookup, c).map_err(|_| Error::Changed)?;
        for v in proof.values() {
            c.check()?;
            if v.field != Field::State {
                return Err(Error::InvalidArguments);
            }
            let src = &proof.sources()[v.source];
            g.append(
                proof.workspace(),
                &v.entity,
                Predicate::State,
                &v.value,
                v.revision.ok_or(Error::InvalidArguments)?,
                Origin {
                    file: src.path.clone(),
                    digest: src.digest.clone(),
                    line: v.line,
                    start: v.start,
                    end: v.end,
                    quote_digest: v.quote_digest.clone(),
                },
            )?;
        }
        g.seal(("lookup", q, proof.snapshot()), c)
    }
    pub fn read_imports(w: &Workspace, paths: &[&str], c: &Control) -> Result<Self> {
        Self::sources(w, paths, true, c)
    }
    pub fn read_events(w: &Workspace, paths: &[&str], c: &Control) -> Result<Self> {
        Self::sources(w, paths, false, c)
    }
    fn sources(w: &Workspace, paths: &[&str], code: bool, c: &Control) -> Result<Self> {
        c.check()?;
        let mut g = Self::adapter(w, paths, if code { Input::Imports } else { Input::Events })?;
        let mut remaining = 262144;
        let scope = w.delegation_scope();
        let mut seen = BTreeSet::new();
        let mut budget = Budget::default();
        let mut manifest = vec![];
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_javascript::LANGUAGE.into())
            .map_err(|_| Error::ParseFailed)?;
        for &p in paths {
            c.check()?;
            let f = w.scope.read_text(p, remaining, &w.filter, c, &mut budget)?;
            if !seen.insert((f.device, f.inode)) {
                return Err(Error::Link);
            }
            remaining -= f.bytes;
            let digest = sha(f.text.as_bytes());
            manifest.push((p, digest.clone(), f.device, f.inode));
            let origin = |line: usize, start: usize, end: usize| Origin {
                file: p.into(),
                digest: digest.clone(),
                start,
                end,
                line,
                quote_digest: sha(&f.text.as_bytes()[start..end]),
            };
            if code {
                let from = p
                    .strip_suffix(".js")
                    .filter(|x| token(x))
                    .ok_or(Error::InvalidPath)?;
                let tree = crate::syntax::parse_tree(&mut parser, &f.text, || c.check())?;
                let node = tree.root_node();
                if node.has_error() {
                    return Err(Error::ParseFailed);
                }
                let mut walk = node.walk();
                for n in node.named_children(&mut walk) {
                    c.check()?;
                    if !matches!(n.kind(), "import_statement" | "export_statement") {
                        continue;
                    }
                    let Some(source) = n.child_by_field_name("source") else {
                        continue;
                    };
                    if source.kind() != "string" {
                        continue;
                    }
                    let literal = &f.text[source.byte_range()];
                    if literal.len() < 3 {
                        continue;
                    }
                    let Some(file) = literal[1..literal.len() - 1].strip_prefix("./") else {
                        continue;
                    };
                    let Some(to) = file.strip_suffix(".js").filter(|m| token(m)) else {
                        continue;
                    };
                    if paths.contains(&file) {
                        g.append(
                            &scope,
                            from,
                            Predicate::Depends,
                            to,
                            0,
                            origin(
                                source.start_position().row + 1,
                                source.start_byte(),
                                source.end_byte(),
                            ),
                        )?;
                    }
                }
            } else {
                if !p.ends_with(".events.jsonl") {
                    return Err(Error::InvalidPath);
                }
                let mut start = 0;
                for (i, line) in f.text.split_inclusive('\n').enumerate() {
                    c.check()?;
                    let s = line.trim_end_matches(['\n', '\r']);
                    if s.len() > 1024 {
                        return Err(Error::Budget);
                    }
                    let e: Event = serde_json::from_str(s).map_err(|_| Error::ParseFailed)?;
                    if e.revision == 0 {
                        return Err(Error::ParseFailed);
                    }
                    g.append(
                        &scope,
                        &e.entity,
                        Predicate::State,
                        &e.state,
                        e.revision,
                        origin(i + 1, start, start + s.len()),
                    )?;
                    start += line.len();
                }
            }
        }
        g.seal((code, manifest, scope), c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Duration};
    #[test]
    fn compare_reverse_rule_to_boolean_transitive_closure() {
        let d = tempfile::tempdir().unwrap();
        let w = Workspace::open(d.path(), &[]).unwrap();
        let c = Control::new(Duration::from_secs(15));
        let nodes = ["A", "B", "C"];
        let files = ["A.js", "B.js", "C.js"];
        for mask in 0..64 {
            let mut m = [[false; 3]; 3];
            let mut bit = 1;
            for (i, row) in m.iter_mut().enumerate() {
                let mut src = "// import './A.js';\nimport('./B.js');\n".to_owned();
                for (j, edge) in row.iter_mut().enumerate() {
                    if i == j {
                        continue;
                    }
                    *edge = mask & bit != 0;
                    bit *= 2;
                    if *edge {
                        src.push_str(&format!("import './{}';\n", files[j]));
                    }
                }
                fs::write(d.path().join(files[i]), src).unwrap();
            }
            for k in 0..3 {
                for i in 0..3 {
                    for j in 0..3 {
                        m[i][j] |= m[i][k] && m[k][j]
                    }
                }
            }
            let g = Graph::read_imports(&w, &files, &c).unwrap();
            let mut p = Proposal::parse(
                br#"{"rule":"reverse_closure","version":1,"source":"A","target":"ALL"}"#,
            )
            .unwrap();
            p.validate(&Query::Impact("A".into())).unwrap();
            let r = p.test(&g, &w, &c).unwrap();
            assert_eq!(p.stage(), Lifecycle::Tested);
            for (i, s) in nodes.iter().enumerate() {
                assert_eq!(r.derivations.iter().any(|a| a.value == *s), m[i][0]);
                let q = Query::Reach(s.to_string(), "A".to_owned());
                let a = g.query(q.clone(), &c).unwrap();
                assert_eq!(
                    a.status,
                    if m[i][0] {
                        Status::Proven
                    } else {
                        Status::Unknown
                    }
                );
                assert!(g.verify(&w, &q, &a, &c).unwrap());
            }
        }
        let g = Graph::read_imports(&w, &files, &c).unwrap();
        let q = Query::Reach("A".into(), "A".into());
        let mut a = g.query(q.clone(), &c).unwrap();
        a.rule_id = "equality";
        assert!(!g.verify(&w, &q, &a, &c).unwrap());
        let a = g.query(q.clone(), &c).unwrap();
        fs::write(d.path().join("A.js"), "// stale").unwrap();
        assert!(!g.verify(&w, &q, &a, &c).unwrap());
    }
    #[test]
    fn fenced_proposal_is_never_authorized_by_its_frame() {
        let j = r#"{"rule":"reverse_closure","version":1,"source":"Core","target":"ALL"}"#;
        let raw = format!("```json\n{j}\n```");
        assert!(Proposal::parse(raw.as_bytes()).is_err());
        let mut p = Proposal::from_message(raw.as_bytes()).unwrap();
        assert_eq!(p.stage(), Lifecycle::Proposed);
        assert!(p.validate(&Query::Impact("Page".into())).is_err());
        for msg in [
            format!("run {raw}"),
            format!("{raw} {j}"),
            format!("{raw}{raw}"),
            raw.replace("json", "sh"),
            raw.replace("ALL", "Page"),
            raw.replace("Core", "../Core"),
        ] {
            assert!(Proposal::from_message(msg.as_bytes()).is_err());
        }
    }
    #[test]
    fn state_sources_are_bounded() {
        let d = tempfile::tempdir().unwrap();
        let w = Workspace::open(d.path(), &[]).unwrap();
        let c = Control::new(Duration::from_secs(2));
        fs::write(d.path().join("x.txt"), "Record P-1 state @2: cold.").unwrap();
        fs::write(d.path().join("y.txt"), "Record P-2 state @2: warm.").unwrap();
        let g =
            Graph::read_records(&w, &["x.txt", "y.txt"], "lookup P-1,P-2 state at 2", &c).unwrap();
        let q = Query::Equals(Test {
            subject: "P-1".into(),
            predicate: Predicate::State,
            object: "cold".into(),
            revision: 2,
        });
        let a = g.query(q.clone(), &c).unwrap();
        assert_eq!(a.status, Status::Proven);
        assert!(g.verify(&w, &q, &a, &c).unwrap());
        let log = "state.events.jsonl";
        let data = r#"{"entity":"P-1","state":"cold","revision":2}"#;
        fs::write(
            d.path().join(log),
            format!("{data}\n{}", data.replace("cold", "warm")),
        )
        .unwrap();
        let g = Graph::read_events(&w, &[log], &c).unwrap();
        assert_eq!(
            g.query(Query::Current("P-1".into()), &c).unwrap().status,
            Status::Conflict
        );
        fs::write(d.path().join(log), data).unwrap();
        let g = Graph::read_events(&w, &[log], &c).unwrap();
        assert_eq!(
            g.query(Query::Current("P-1".into()), &c).unwrap().status,
            Status::Unknown
        );
        c.cancel();
        assert!(matches!(
            Graph::read_events(&w, &[log], &c),
            Err(Error::Cancelled)
        ));
    }
}
