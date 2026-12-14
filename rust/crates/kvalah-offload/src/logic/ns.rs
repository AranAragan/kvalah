//! Scoped, in-memory rule schema 2. Source approval and the expected query
//! are inputs from the caller. A prediction can supply neither of them.
use super::{World, sha, token};
use crate::{Control, Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

mod checker;
#[cfg(test)]
mod tests;

const MAX_FACTS: usize = 128;
const MAX_DEPTH: usize = 12;
const MAX_SOURCES: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Relation {
    Depends(String),
    Owner(String),
    Units(i64),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub entity: String,
    pub relation: Relation,
}

#[derive(Clone, Debug)]
pub struct Source {
    pub name: String,
    pub revision: u64,
    pub rows: Vec<Row>,
}

/// An exact reference. The host, never a document or model, chooses the
/// complete allow-list. A digest alone does not establish authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub scope: String,
    pub source: String,
    pub revision: u64,
    pub digest: String,
}

impl Source {
    pub fn pin(&self, scope: &str) -> Result<Grant> {
        if self.rows.len() > MAX_FACTS {
            return Err(Error::Budget);
        }
        if !token(scope)
            || !token(&self.name)
            || self.revision == 0
            || self.rows.iter().any(|r| {
                !token(&r.entity)
                    || match &r.relation {
                        Relation::Depends(v) | Relation::Owner(v) => !token(v),
                        Relation::Units(_) => false,
                    }
            })
        {
            return Err(Error::InvalidArguments);
        }
        let bytes = serde_json::to_vec(&("ns/2", scope, &self.name, self.revision, &self.rows))
            .map_err(|_| Error::Budget)?;
        Ok(Grant {
            scope: scope.into(),
            source: self.name.clone(),
            revision: self.revision,
            digest: sha(&bytes),
        })
    }
}

/// Origin is the approved source and its zero-based row. Derived facts are
/// represented by proofs, never inserted into this set of primary facts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Premise {
    pub grant: Grant,
    pub ordinal: usize,
    pub row: Row,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Intent {
    Owner(String),
    DependencyOwner(String),
    Count(String),
    Sum(String),
    Greater(String, String),
    Add(String, String),
    BothOwnedBy(String, String, String),
    Reaches(String, String),
    Closure(String),
}

impl Intent {
    /// Four fixed proposals for the paired QA benchmark. No free text
    /// parser, model-defined rule or post-hoc correction of bad output.
    pub fn proposal(code: &str) -> Result<Self> {
        match code {
            "A" => Ok(Self::Owner("P".into())),
            "B" => Ok(Self::Owner("R".into())),
            "C" => Ok(Self::DependencyOwner("P".into())),
            "X" => Ok(Self::DependencyOwner("R".into())),
            _ => Err(Error::InvalidArguments),
        }
    }

    fn validate(&self) -> Result<()> {
        let ok = match self {
            Self::Owner(a)
            | Self::DependencyOwner(a)
            | Self::Count(a)
            | Self::Sum(a)
            | Self::Closure(a) => token(a),
            Self::Add(a, b) | Self::Greater(a, b) | Self::Reaches(a, b) => token(a) && token(b),
            Self::BothOwnedBy(a, b, owner) => token(a) && token(b) && token(owner),
        };
        ok.then_some(()).ok_or(Error::InvalidArguments)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Claim {
    Team(String),
    Number(i64),
    Truth(bool),
    Entities(Vec<String>),
    Unknown,
    Contradiction,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    pub schema: u8,
    pub snapshot: String,
    pub rule: Intent,
    pub claim: Claim,
    /// Keys are immutable, zero-based indices in the original manifest.
    pub support: BTreeMap<usize, Premise>,
    /// For reachability, one nonempty path for every reachable vertex.
    pub paths: BTreeMap<String, Vec<usize>>,
}

pub struct Snapshot {
    world: World,
    grants: Vec<Grant>,
    revoked: BTreeSet<String>,
    facts: Vec<Premise>,
    digest: String,
}

impl Snapshot {
    pub fn approved(
        scope: &str,
        world: World,
        grants: &[Grant],
        sources: &[Source],
    ) -> Result<Self> {
        if grants.is_empty() || grants.len() > MAX_SOURCES || grants.len() != sources.len() {
            return Err(Error::InvalidArguments);
        }
        let mut names = BTreeSet::new();
        let mut facts = vec![];
        for (src, grant) in sources.iter().zip(grants) {
            if &src.pin(scope)? != grant || !names.insert(&src.name) {
                return Err(Error::DeniedPath);
            }
            if facts.len() + src.rows.len() > MAX_FACTS {
                return Err(Error::Budget);
            }
            facts.extend(src.rows.iter().enumerate().map(|(ordinal, row)| Premise {
                grant: grant.clone(),
                ordinal,
                row: row.clone(),
            }));
        }
        let mut snapshot = Self {
            grants: grants.to_vec(),
            world,
            revoked: BTreeSet::new(),
            facts,
            digest: String::new(),
        };
        snapshot.seal()?;
        Ok(snapshot)
    }

    fn seal(&mut self) -> Result<()> {
        self.digest = sha(
            &serde_json::to_vec(&("ns/2", self.world, &self.grants, &self.revoked))
                .map_err(|_| Error::Budget)?,
        );
        Ok(())
    }

    /// The remaining sources can no longer certify complete enumeration.
    pub fn revoke(&mut self, name: &str) -> Result<()> {
        if !self.grants.iter().any(|g| g.source == name) {
            return Err(Error::InvalidArguments);
        }
        self.revoked.insert(name.to_owned());
        self.world = World::Open;
        self.seal()
    }

    fn active(&self) -> impl Iterator<Item = (usize, &Premise)> {
        self.facts
            .iter()
            .enumerate()
            .filter(|(_, f)| !self.revoked.contains(&f.grant.source))
    }

    pub fn prove(&self, query: &Intent, c: &Control) -> Result<Proof> {
        c.check()?;
        query.validate()?;
        let mut plan = Plan {
            snapshot: self,
            support: BTreeMap::new(),
            paths: BTreeMap::new(),
        };
        let claim = plan.run(query, c)?;
        c.check()?;
        Ok(Proof {
            schema: 2,
            snapshot: self.digest.clone(),
            rule: query.clone(),
            claim,
            support: plan.support,
            paths: plan.paths,
        })
    }

    pub fn verify(&self, expected: &Intent, proof: &Proof, c: &Control) -> Result<bool> {
        checker::verify(self, expected, proof, c)
    }

    /// Do not expose a proof if either the routing or the independent check
    /// failed. Never grant a model authority to modify the snapshot.
    pub fn answer(&self, expected: &Intent, proposal: &Intent, c: &Control) -> Result<Proof> {
        if expected != proposal {
            return Err(Error::InvalidArguments);
        }
        let proof = self.prove(proposal, c)?;
        self.verify(expected, &proof, c)?
            .then_some(proof)
            .ok_or(Error::Changed)
    }

    /// Only structured claims can be attributed to an explanation.
    pub fn accepts_claim(
        &self,
        expected: &Intent,
        proof: &Proof,
        proposed: &Claim,
        c: &Control,
    ) -> Result<bool> {
        Ok(proposed == &proof.claim && self.verify(expected, proof, c)?)
    }
}

struct Plan<'a> {
    snapshot: &'a Snapshot,
    support: BTreeMap<usize, Premise>,
    paths: BTreeMap<String, Vec<usize>>,
}

impl Plan<'_> {
    fn select<T: Ord>(
        &mut self,
        entity: &str,
        project: impl Fn(&Relation) -> Option<T>,
    ) -> BTreeSet<T> {
        let mut out = BTreeSet::new();
        for (i, p) in self.snapshot.active() {
            if p.row.entity != entity {
                continue;
            }
            if let Some(v) = project(&p.row.relation) {
                self.support.insert(i, p.clone());
                out.insert(v);
            }
        }
        out
    }

    fn owners(&mut self, key: &str) -> BTreeSet<String> {
        self.select(key, |r| match r {
            Relation::Owner(v) => Some(v.clone()),
            _ => None,
        })
    }

    fn units(&mut self, key: &str) -> BTreeSet<i64> {
        self.select(key, |r| match r {
            Relation::Units(n) => Some(*n),
            _ => None,
        })
    }

    fn deps(&mut self, key: &str) -> BTreeSet<String> {
        self.select(key, |r| match r {
            Relation::Depends(v) => Some(v.clone()),
            _ => None,
        })
    }

    fn walk(&mut self, root: &str, c: &Control) -> Result<()> {
        let mut queue = VecDeque::from([(root.to_owned(), Vec::<usize>::new())]);
        let mut expanded = BTreeSet::new();
        while let Some((at, prefix)) = queue.pop_front() {
            c.check()?;
            if !expanded.insert(at.clone()) {
                continue;
            }
            for (id, p) in self.snapshot.active() {
                let Relation::Depends(child) = &p.row.relation else {
                    continue;
                };
                if p.row.entity != at {
                    continue;
                }
                self.support.insert(id, p.clone());
                if !self.paths.contains_key(child) {
                    if prefix.len() == MAX_DEPTH {
                        return Err(Error::Budget);
                    }
                    let mut path = prefix.clone();
                    path.push(id);
                    self.paths.insert(child.clone(), path.clone());
                    queue.push_back((child.clone(), path));
                }
            }
        }
        Ok(())
    }

    fn run(&mut self, q: &Intent, c: &Control) -> Result<Claim> {
        let closed = self.snapshot.world == World::CompleteManifest;
        Ok(match q {
            Intent::Owner(s) => {
                let owners = self.owners(s);
                match owners.len() {
                    0 => Claim::Unknown,
                    1 => Claim::Team(owners.into_iter().next().ok_or(Error::Changed)?),
                    _ => Claim::Contradiction,
                }
            }
            Intent::BothOwnedBy(a, b, team) => {
                let (x, y) = (self.owners(a), self.owners(b));
                if x.len() > 1 || y.len() > 1 {
                    Claim::Contradiction
                } else if x.is_empty() || y.is_empty() {
                    Claim::Unknown
                } else {
                    Claim::Truth(x.contains(team) && y.contains(team))
                }
            }
            Intent::Count(s) => {
                let n = self.deps(s).len();
                if closed {
                    Claim::Number(n as i64)
                } else {
                    Claim::Unknown
                }
            }
            Intent::DependencyOwner(s) | Intent::Sum(s) => {
                let deps = self.deps(s);
                let join = matches!(q, Intent::DependencyOwner(_));
                let mut missing = !closed || (join && deps.is_empty());
                let mut conflict = false;
                let mut teams = BTreeSet::new();
                let mut total = 0i128;
                for child in deps {
                    c.check()?;
                    if join {
                        let found = self.owners(&child);
                        missing |= found.is_empty();
                        teams.extend(found);
                    } else {
                        let values = self.units(&child);
                        missing |= values.is_empty();
                        conflict |= values.len() > 1;
                        total += values.into_iter().map(i128::from).sum::<i128>();
                    }
                }
                if conflict || teams.len() > 1 {
                    Claim::Contradiction
                } else if missing {
                    Claim::Unknown
                } else if join {
                    Claim::Team(teams.into_iter().next().ok_or(Error::Changed)?)
                } else {
                    Claim::Number(i64::try_from(total).map_err(|_| Error::Budget)?)
                }
            }
            Intent::Add(a, b) | Intent::Greater(a, b) => {
                let (x, y) = (self.units(a), self.units(b));
                if x.len() > 1 || y.len() > 1 {
                    Claim::Contradiction
                } else if let (Some(i), Some(j)) = (x.first(), y.first()) {
                    if matches!(q, Intent::Add(..)) {
                        Claim::Number(i.checked_add(*j).ok_or(Error::Budget)?)
                    } else {
                        Claim::Truth(i > j)
                    }
                } else {
                    Claim::Unknown
                }
            }
            Intent::Closure(root) | Intent::Reaches(root, _) => {
                self.walk(root, c)?;
                match q {
                    Intent::Reaches(_, x) if self.paths.contains_key(x) => Claim::Truth(true),
                    _ if !closed => Claim::Unknown,
                    Intent::Reaches(..) => Claim::Truth(false),
                    _ => Claim::Entities(self.paths.keys().cloned().collect()),
                }
            }
        })
    }
}
