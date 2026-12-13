//! Isolated proposal acceptance. No registry, no activation, no user file input.
use kvalah_offload::{
    Control, Workspace,
    logic::{Graph, Lifecycle, Proposal, Query},
};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Read},
    time::Duration,
};
fn main() {
    let index = std::env::args().nth(1).unwrap().parse::<usize>().unwrap();
    let mut bytes = vec![];
    io::stdin().take(513).read_to_end(&mut bytes).unwrap();
    let d = tempfile::tempdir().unwrap();
    let w = Workspace::open(d.path(), &[]).unwrap();
    let c = Control::new(Duration::from_secs(3));
    let mut files = vec![];
    for (path, source) in [
        ("Core.js", "export const base=1;"),
        ("Api.js", "import './Core.js';"),
        ("Page.js", "import './Api.js';"),
        ("Other.js", "// import './Core.js';"),
    ] {
        fs::write(d.path().join(path), source).unwrap();
        files.push(path);
    }
    let g = Graph::read_imports(&w, &files, &c).unwrap();
    let verdict = Proposal::from_message(&bytes).and_then(|mut p| {
        p.validate(&Query::Impact("Core".into()))?;
        let result = p.test(&g, &w, &c)?;
        assert_eq!(p.stage(), Lifecycle::Tested);
        let values = result
            .derivations
            .iter()
            .map(|v| v.value.as_str())
            .collect::<BTreeSet<_>>();
        assert_eq!(values, BTreeSet::from(["Api", "Page"]));
        p.revoke();
        assert_eq!(p.stage(), Lifecycle::Revoked);
        Ok(result)
    });
    println!(
        "{}",
        serde_json::json!({"index":index,"executed":verdict.is_ok(),"owner_review":verdict.is_ok(),"active":false,"proof":verdict.ok()})
    );
}
