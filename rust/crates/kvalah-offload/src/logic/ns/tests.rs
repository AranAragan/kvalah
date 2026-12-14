use super::*;
use std::time::Duration;

fn time() -> Control {
    Control::new(Duration::from_secs(3))
}
fn row(entity: &str, relation: Relation) -> Row {
    Row {
        entity: entity.into(),
        relation,
    }
}
fn source(name: &str, rows: Vec<Row>) -> Source {
    Source {
        name: name.into(),
        revision: 1,
        rows,
    }
}
fn graph(world: World, rows: Vec<Row>) -> Snapshot {
    let src = source("ledger", rows);
    Snapshot::approved("test", world, &[src.pin("test").unwrap()], &[src]).unwrap()
}
fn sample() -> Vec<Row> {
    use Relation::*;
    vec![
        row("P", Depends("Q".into())),
        row("P", Depends("R".into())),
        row("Q", Owner("A".into())),
        row("R", Owner("A".into())),
        row("Q", Units(7)),
        row("R", Units(-2)),
        row("P", Depends("Q".into())),
        row("Q", Depends("S".into())),
        row("R", Units(-2)),
    ]
}
fn proven(g: &Snapshot, q: Intent, answer: Claim) -> Proof {
    let c = time();
    let p = g.answer(&q, &q, &c).unwrap();
    assert_eq!(p.claim, answer);
    assert!(g.accepts_claim(&q, &p, &answer, &c).unwrap());
    assert!(
        !g.accepts_claim(&q, &p, &Claim::Team("forged".into()), &c)
            .unwrap()
    );
    let mut bad = p.clone();
    bad.claim = Claim::Number(8123);
    assert!(!g.verify(&q, &bad, &c).unwrap());
    bad = p.clone();
    if bad.support.pop_first().is_some() {
        assert!(!g.verify(&q, &bad, &c).unwrap());
    }
    p
}

#[test]
fn every_operator_has_a_positive_and_a_tamper_case() {
    use Claim::*;
    use Intent::*;
    let g = graph(World::CompleteManifest, sample());
    for (q, result) in [
        (Owner("Q".into()), Team("A".into())),
        (DependencyOwner("P".into()), Team("A".into())),
        (Count("P".into()), Number(2)),
        (Sum("P".into()), Number(5)),
        (Greater("Q".into(), "R".into()), Truth(true)),
        (Add("R".into(), "Q".into()), Number(5)),
        (BothOwnedBy("Q".into(), "R".into(), "A".into()), Truth(true)),
        (Reaches("P".into(), "S".into()), Truth(true)),
        (Reaches("S".into(), "P".into()), Truth(false)),
        (
            Closure("P".into()),
            Entities(vec!["Q".into(), "R".into(), "S".into()]),
        ),
    ] {
        proven(&g, q, result);
    }
}

#[test]
fn incorrect_arguments_rules_and_foreign_evidence_are_rejected() {
    let c = time();
    let g = graph(World::CompleteManifest, sample());
    let q = Intent::Owner("Q".into());
    let p = g.prove(&q, &c).unwrap();
    let other = Intent::Owner("R".into());
    assert!(!g.verify(&other, &p, &c).unwrap());
    assert!(g.answer(&q, &other, &c).is_err());
    let mut bad = p.clone();
    bad.schema = 1;
    assert!(!g.verify(&q, &bad, &c).unwrap());
    bad = p.clone();
    bad.rule = Intent::DependencyOwner("P".into());
    assert!(!g.verify(&q, &bad, &c).unwrap());
    bad = p.clone();
    bad.support.get_mut(&2).unwrap().grant.revision = 8;
    assert!(!g.verify(&q, &bad, &c).unwrap());
    bad = p.clone();
    bad.support.get_mut(&2).unwrap().row.relation = Relation::Owner("C".into());
    assert!(!g.verify(&q, &bad, &c).unwrap());
    bad = p.clone();
    bad.paths.insert("Q".into(), vec![2]);
    assert!(!g.verify(&q, &bad, &c).unwrap());
    assert!(g.prove(&Intent::Count("P;run".into()), &c).is_err());
    assert!(Intent::proposal("A\n").is_err());
    assert!(serde_json::from_str::<Intent>(r#"{"Shell":"op"}"#).is_err());
}

#[test]
fn open_world_missing_and_contradictory_evidence() {
    use Claim::*;
    use Intent::*;
    let open = graph(World::Open, sample());
    for q in [
        Count("P".into()),
        Sum("P".into()),
        Closure("P".into()),
        DependencyOwner("P".into()),
        Owner("P".into()),
        Reaches("S".into(), "P".into()),
    ] {
        proven(&open, q, Unknown);
    }
    proven(&open, Reaches("P".into(), "S".into()), Truth(true));
    let mut rows = sample();
    rows.push(row("Q", Relation::Owner("B".into())));
    rows.push(row("R", Relation::Units(3)));
    let g = graph(World::CompleteManifest, rows);
    for q in [
        Owner("Q".into()),
        DependencyOwner("P".into()),
        Sum("P".into()),
        BothOwnedBy("Q".into(), "R".into(), "A".into()),
        Add("Q".into(), "R".into()),
    ] {
        proven(&g, q, Contradiction);
    }
    proven(&g, Owner("S".into()), Unknown);
    proven(&g, Sum("Q".into()), Unknown);
    proven(&g, Count("S".into()), Number(0));
}

#[test]
fn grant_digest_scope_revision_revocation_and_transitive_staleness() {
    let c = time();
    let mut left = source("a", vec![row("P", Relation::Depends("Q".into()))]);
    let right = source("b", vec![row("Q", Relation::Depends("R".into()))]);
    let grants = [left.pin("scope").unwrap(), right.pin("scope").unwrap()];
    let build = |scope: &str, a: Source| {
        Snapshot::approved(scope, World::CompleteManifest, &grants, &[a, right.clone()])
    };
    assert!(build("other", left.clone()).is_err());
    let mut g = build("scope", left.clone()).unwrap();
    left.revision += 1;
    assert!(build("scope", left.clone()).is_err());
    left.revision -= 1;
    left.rows.clear();
    assert!(build("scope", left).is_err());
    let q = Intent::Reaches("P".into(), "R".into());
    let p = proven(&g, q.clone(), Claim::Truth(true));
    g.revoke("b").unwrap();
    assert!(!g.verify(&q, &p, &c).unwrap());
    proven(&g, q, Claim::Unknown);
    proven(&g, Intent::Count("P".into()), Claim::Unknown);
}

#[test]
fn graph_cut_and_nonempty_cycle_witnesses() {
    let c = time();
    let mut rows = sample();
    rows.push(row("S", Relation::Depends("P".into())));
    let g = graph(World::CompleteManifest, rows);
    let q = Intent::Reaches("P".into(), "P".into());
    let p = proven(&g, q.clone(), Claim::Truth(true));
    let mut bad = p.clone();
    bad.paths.remove("R");
    assert!(!g.verify(&q, &bad, &c).unwrap());
    for path in [
        vec![],
        vec![0, 7, 9, 0, 7, 9],
        vec![0, 9],
        vec![999],
        vec![0; MAX_DEPTH + 1],
    ] {
        let mut bad = p.clone();
        bad.paths.insert("P".into(), path);
        assert!(!g.verify(&q, &bad, &c).unwrap());
    }
}

#[test]
fn exhaustions_and_overflow_never_return_partial_answers() {
    let mut rows = sample();
    rows[4].relation = Relation::Units(i64::MIN);
    let g = graph(World::CompleteManifest, rows);
    let c = time();
    for q in [Intent::Add("Q".into(), "R".into()), Intent::Sum("P".into())] {
        assert_eq!(g.prove(&q, &c), Err(Error::Budget));
    }
    let long = (0..=MAX_DEPTH)
        .map(|i| row(&i.to_string(), Relation::Depends((i + 1).to_string())))
        .collect();
    let g = graph(World::CompleteManifest, long);
    let q = Intent::Closure("0".into());
    assert_eq!(g.prove(&q, &c), Err(Error::Budget));
    assert_eq!(
        source("x", vec![row("A", Relation::Units(0)); MAX_FACTS + 1]).pin("test"),
        Err(Error::Budget)
    );
    c.cancel();
    assert_eq!(g.prove(&q, &c), Err(Error::Cancelled));
}
