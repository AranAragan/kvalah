//! Independent certificate checker. This module never invokes the planner.
//! It indexes ALL approved rows, validates completeness of the cited cut,
//! then evaluates the relation on that cut. A transitive result must show
//! both inclusion (edge witnesses) and maximality (closed under edges).
use super::{Claim, Intent, MAX_DEPTH, MAX_FACTS, Proof, Relation, Snapshot, World};
use crate::{Control, Result};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Index<'a> {
    edges: BTreeMap<&'a str, BTreeSet<&'a str>>,
    owner: BTreeMap<&'a str, Vec<&'a str>>,
    units: BTreeMap<&'a str, Vec<i64>>,
}

enum Lookup<T> {
    Absent,
    Value(T),
    Ambiguous,
}

fn unique<T: Eq + Copy>(items: Option<&Vec<T>>) -> Lookup<T> {
    match items.and_then(|v| v.split_first()) {
        None => Lookup::Absent,
        Some((&v, tail)) if tail.iter().all(|other| other == &v) => Lookup::Value(v),
        _ => Lookup::Ambiguous,
    }
}

fn binary<T>(x: Lookup<T>, y: Lookup<T>, op: impl FnOnce(T, T) -> Option<Claim>) -> Option<Claim> {
    match (x, y) {
        (Lookup::Ambiguous, _) | (_, Lookup::Ambiguous) => Some(Claim::Contradiction),
        (Lookup::Value(l), Lookup::Value(r)) => op(l, r),
        _ => Some(Claim::Unknown),
    }
}

impl Index<'_> {
    fn relevant(&self, proof: &Proof, entity: &str, rel: &Relation) -> bool {
        match (&proof.rule, rel) {
            (Intent::Owner(s), Relation::Owner(_))
            | (
                Intent::DependencyOwner(s) | Intent::Count(s) | Intent::Sum(s),
                Relation::Depends(_),
            ) => s == entity,
            (Intent::DependencyOwner(s), Relation::Owner(_))
            | (Intent::Sum(s), Relation::Units(_)) => self
                .edges
                .get(s.as_str())
                .is_some_and(|ds| ds.contains(entity)),
            (Intent::Add(a, b) | Intent::Greater(a, b), Relation::Units(_))
            | (Intent::BothOwnedBy(a, b, _), Relation::Owner(_)) => entity == a || entity == b,
            (Intent::Closure(s) | Intent::Reaches(s, _), Relation::Depends(_)) => {
                s == entity || proof.paths.contains_key(entity)
            }
            _ => false,
        }
    }

    fn result(&self, proof: &Proof, closed: bool) -> Option<Claim> {
        let q = &proof.rule;
        let team = |s: &str| unique(self.owner.get(s));
        let number = |s: &str| unique(self.units.get(s));
        let empty = BTreeSet::new();
        Some(match q {
            Intent::Owner(s) => match team(s) {
                Lookup::Absent => Claim::Unknown,
                Lookup::Value(t) => Claim::Team(t.to_owned()),
                Lookup::Ambiguous => Claim::Contradiction,
            },
            Intent::BothOwnedBy(a, b, owner) => {
                return binary(team(a), team(b), |l, r| {
                    Some(Claim::Truth(l == owner && r == owner))
                });
            }
            Intent::Greater(a, b) => {
                return binary(number(a), number(b), |l, r| Some(Claim::Truth(l > r)));
            }
            Intent::Add(a, b) => {
                return binary(number(a), number(b), |l, r| {
                    Some(Claim::Number(
                        i64::try_from(i128::from(l) + i128::from(r)).ok()?,
                    ))
                });
            }
            Intent::Count(s) if closed => {
                Claim::Number(self.edges.get(s.as_str()).map_or(0, BTreeSet::len) as i64)
            }
            Intent::Count(_) => Claim::Unknown,
            Intent::Sum(s) => {
                let mut known = closed;
                let mut sum = 0i128;
                for child in self.edges.get(s.as_str()).unwrap_or(&empty) {
                    match number(child) {
                        Lookup::Absent => known = false,
                        Lookup::Ambiguous => return Some(Claim::Contradiction),
                        Lookup::Value(v) => sum = sum.checked_add(v.into())?,
                    }
                }
                if known {
                    Claim::Number(i64::try_from(sum).ok()?)
                } else {
                    Claim::Unknown
                }
            }
            Intent::DependencyOwner(s) => {
                let children = self.edges.get(s.as_str()).unwrap_or(&empty);
                let mut candidate = None;
                let mut known = closed;
                for d in children {
                    match team(d) {
                        Lookup::Absent => known = false,
                        Lookup::Value(t) if candidate.is_none_or(|v| v == t) => candidate = Some(t),
                        _ => return Some(Claim::Contradiction),
                    }
                }
                match candidate {
                    Some(t) if known => Claim::Team(t.to_owned()),
                    _ => Claim::Unknown,
                }
            }
            Intent::Closure(_) if closed => Claim::Entities(proof.paths.keys().cloned().collect()),
            Intent::Reaches(_, goal) if proof.paths.contains_key(goal) => Claim::Truth(true),
            Intent::Reaches(..) if closed => Claim::Truth(false),
            Intent::Closure(_) | Intent::Reaches(..) => Claim::Unknown,
        })
    }

    fn complete_paths(&self, proof: &Proof) -> bool {
        let root = match &proof.rule {
            Intent::Closure(root) | Intent::Reaches(root, _) => root,
            _ => return proof.paths.is_empty(),
        };
        // A nonempty path justifies each reported member. Repeating an
        // internal node is forbidden. Only the last edge may close a cycle
        // back to the root, and only to justify root membership.
        for (target, path) in &proof.paths {
            if path.is_empty() || path.len() > MAX_DEPTH {
                return false;
            }
            let mut here = root;
            let mut seen = BTreeSet::from([root.as_str()]);
            for (step, id) in path.iter().enumerate() {
                let Some(f) = proof.support.get(id) else {
                    return false;
                };
                let Relation::Depends(next) = &f.row.relation else {
                    return false;
                };
                if &f.row.entity != here
                    || !(seen.insert(next.as_str()) || (step + 1 == path.len() && next == root))
                {
                    return false;
                }
                here = next;
            }
            if here != target {
                return false;
            }
        }
        // Every outgoing edge of every justified vertex must land in the
        // reported set. A valid but incomplete subset therefore fails.
        self.edges.iter().all(|(&from, neighbors)| {
            (from != root && !proof.paths.contains_key(from))
                || neighbors.iter().all(|&d| proof.paths.contains_key(d))
        })
    }
}

pub(super) fn verify(
    snapshot: &Snapshot,
    expected: &Intent,
    proof: &Proof,
    c: &Control,
) -> Result<bool> {
    c.check()?;
    expected.validate()?;
    if proof.schema != 2
        || proof.snapshot != snapshot.digest
        || &proof.rule != expected
        || proof.paths.len() > MAX_FACTS
        || proof.support.len() > MAX_FACTS
    {
        return Ok(false);
    }
    let mut index = Index::default();
    for (_, fact) in snapshot.active() {
        let s = fact.row.entity.as_str();
        match &fact.row.relation {
            Relation::Owner(t) => index.owner.entry(s).or_default().push(t),
            Relation::Depends(dep) => {
                index.edges.entry(s).or_default().insert(dep);
            }
            Relation::Units(n) => index.units.entry(s).or_default().push(*n),
        }
    }
    let mut required = 0;
    for (i, fact) in snapshot.active() {
        if index.relevant(proof, &fact.row.entity, &fact.row.relation) {
            required += 1;
            if proof.support.get(&i) != Some(fact) {
                return Ok(false);
            }
        }
    }
    c.check()?;
    Ok(proof.support.len() == required
        && index.complete_paths(proof)
        && index
            .result(proof, snapshot.world == World::CompleteManifest)
            .as_ref()
            == Some(&proof.claim))
}
