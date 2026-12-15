//! Semantic cross-check for the eight existing rules only. The graph has
//! already been reread under workspace authority. Do not call derive/query.
use super::*;

fn truth(facts: &[Fact], t: &Test, missing: Status) -> Status {
    let mut values = BTreeSet::new();
    for f in facts {
        if f.subject == t.subject && f.predicate == t.predicate && f.revision == t.revision {
            values.insert(f.object.as_str());
        }
    }
    if t.predicate != Predicate::Depends && values.len() > 1 {
        Status::Conflict
    } else if values.contains(t.object.as_str()) {
        Status::Proven
    } else {
        missing
    }
}

pub(super) fn check(g: &Graph, a: &Answer, c: &Control) -> Result<bool> {
    c.check()?;
    let rows = &a.derivations;
    if a.snapshot != g.digest
        || a.world != g.world
        || a.rules != 1
        || rows.len() > MAX_ROWS
        || rows.iter().any(|r| r.premises.len() > MAX_ROWS)
    {
        return Ok(false);
    }
    let ids: BTreeSet<_> = rows
        .iter()
        .flat_map(|r| r.premises.iter().copied())
        .collect();
    if !ids
        .iter()
        .copied()
        .eq(a.premises.iter().map(|f| f.evidence))
        || a.premises.iter().any(|f| {
            f.source.start >= f.source.end
                || f.snapshot != a.snapshot
                || f.status != Status::Extracted
                || g.facts.get(f.evidence) != Some(f)
        })
    {
        return Ok(false);
    }
    let closed = g.world == World::CompleteManifest;
    let missing = if closed {
        Status::Absent
    } else {
        Status::Unknown
    };
    let full = if closed {
        Status::Proven
    } else {
        Status::Unknown
    };
    let deps = |s: &str| {
        g.facts
            .iter()
            .filter(|f| f.subject == s && f.predicate == Predicate::Depends)
            .map(|f| f.object.as_str())
            .collect::<BTreeSet<_>>()
    };
    let (rule, status) = match &a.query {
        Query::Reach(root, _) | Query::Impact(root) => {
            // Compare a depth-first closure to the producer's BFS witnesses.
            // Nonempty paths only, including cycles back to the start.
            let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
            for f in &g.facts {
                if f.predicate == Predicate::Depends {
                    let (l, r) = if matches!(a.query, Query::Reach(..)) {
                        (&f.subject, &f.object)
                    } else {
                        (&f.object, &f.subject)
                    };
                    adj.entry(l).or_default().push(r);
                }
            }
            let mut todo = vec![root.as_str()];
            let mut found = BTreeSet::new();
            while let Some(node) = todo.pop() {
                c.check()?;
                if let Some(next) = adj.get(node) {
                    for &v in next {
                        if found.insert(v) {
                            todo.push(v)
                        }
                    }
                }
            }
            if let Query::Reach(_, dst) = &a.query {
                let yes = found.contains(dst.as_str());
                if rows.len() != usize::from(yes) || rows.iter().any(|r| r.value != *dst) {
                    return Ok(false);
                }
                ("depends_path", if yes { Status::Proven } else { missing })
            } else {
                if rows.len() != found.len() || rows.iter().any(|r| !found.remove(r.value.as_str()))
                {
                    return Ok(false);
                }
                (
                    "reverse_closure",
                    if rows.is_empty() { missing } else { full },
                )
            }
        }
        Query::CountDependencies(s) => {
            let expected = deps(s);
            let [v] = rows.as_slice() else {
                return Ok(false);
            };
            if v.value != expected.len().to_string()
                || v.premises.len() != expected.len()
                || a.premises
                    .iter()
                    .any(|f| f.subject != *s || f.predicate != Predicate::Depends)
                || a.premises
                    .iter()
                    .map(|f| f.object.as_str())
                    .collect::<BTreeSet<_>>()
                    != expected
            {
                return Ok(false);
            }
            ("distinct_dependencies", full)
        }
        Query::JoinOwner(s) => {
            let children = deps(s);
            let mut owners: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
            for f in &g.facts {
                if f.predicate == Predicate::Owner && children.contains(f.subject.as_str()) {
                    owners.entry(&f.subject).or_default().insert(&f.object);
                }
            }
            let conflict = owners.values().any(|o| o.len() > 1);
            for r in rows {
                let [dep, owner] = r.premises.as_slice() else {
                    return Ok(false);
                };
                let (dep, owner) = (&g.facts[*dep], &g.facts[*owner]);
                if dep.predicate != Predicate::Depends
                    || dep.subject != *s
                    || dep.object != owner.subject
                    || owner.predicate != Predicate::Owner
                    || owner.object != r.value
                    || !owners
                        .get_mut(owner.subject.as_str())
                        .is_some_and(|v| v.remove(r.value.as_str()))
                {
                    return Ok(false);
                }
            }
            if owners.values().any(|o| !o.is_empty()) {
                return Ok(false);
            }
            (
                "join_owner",
                if conflict {
                    Status::Conflict
                } else if rows.is_empty() {
                    missing
                } else {
                    full
                },
            )
        }
        Query::Current(s) => {
            let mut history = BTreeSet::new();
            let mut versions = BTreeSet::new();
            for f in &g.facts {
                if f.subject == *s && f.predicate == Predicate::State {
                    history.insert((f.revision, f.object.as_str()));
                    versions.insert(f.revision);
                }
            }
            let status = if versions.len() != history.len() {
                Status::Conflict
            } else if history.is_empty() {
                missing
            } else if !closed
                || versions.first() != Some(&1)
                || versions.last() != Some(&(versions.len() as u64))
            {
                Status::Unknown
            } else {
                let [r] = rows.as_slice() else {
                    return Ok(false);
                };
                if history.last().is_none_or(|(_, v)| *v != r.value)
                    || r.premises.len() != versions.len()
                {
                    return Ok(false);
                }
                Status::Proven
            };
            match status {
                Status::Proven => {
                    if rows[0].premises.iter().enumerate().any(|(i, id)| {
                        let f = &g.facts[*id];
                        f.subject != *s
                            || f.predicate != Predicate::State
                            || f.revision != 1 + i as u64
                    }) {
                        return Ok(false);
                    }
                }
                Status::Conflict => {
                    let [a, b] = rows.as_slice() else {
                        return Ok(false);
                    };
                    let ([i], [j]) = (a.premises.as_slice(), b.premises.as_slice()) else {
                        return Ok(false);
                    };
                    let (x, y) = (&g.facts[*i], &g.facts[*j]);
                    if x.revision != y.revision
                        || a.value == b.value
                        || a.value != x.object
                        || b.value != y.object
                        || [x, y]
                            .iter()
                            .any(|f| f.subject != *s || f.predicate != Predicate::State)
                    {
                        return Ok(false);
                    }
                }
                _ if !rows.is_empty() => return Ok(false),
                _ => {}
            }
            ("continuous_state", status)
        }
        Query::Equals(t) => ("equality", truth(&g.facts, t, missing)),
        Query::And(l, r) | Query::Or(l, r) => {
            let both = matches!(a.query, Query::And(..));
            let statuses = [truth(&g.facts, l, missing), truth(&g.facts, r, missing)];
            let status = if statuses.contains(&Status::Conflict) {
                Status::Conflict
            } else if statuses.iter().filter(|s| **s == Status::Proven).count()
                >= if both { 2 } else { 1 }
            {
                Status::Proven
            } else {
                missing
            };
            (if both { "conjunction" } else { "disjunction" }, status)
        }
    };
    if let Query::Equals(l) | Query::Or(l, _) | Query::And(l, _) = &a.query {
        let mut tests = vec![l];
        if let Query::Or(_, r) | Query::And(_, r) = &a.query {
            tests.push(r)
        }
        let mut expected = vec![];
        for t in tests {
            let state = truth(&g.facts, t, missing);
            let matching = g
                .facts
                .iter()
                .filter(|f| {
                    f.subject == t.subject
                        && f.revision == t.revision
                        && f.predicate == t.predicate
                        && (state == Status::Conflict || t.object == f.object.as_str())
                })
                .map(|f| (f.object.as_str(), f.evidence))
                .collect::<BTreeMap<_, _>>();
            expected.extend(matching);
        }
        if rows.len() != expected.len()
            || rows
                .iter()
                .zip(expected)
                .any(|(r, (v, id))| r.value != v || r.premises != [id])
        {
            return Ok(false);
        }
    }
    Ok(a.rule_id == rule && a.status == status)
}
