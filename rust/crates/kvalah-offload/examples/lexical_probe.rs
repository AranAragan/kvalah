//! Test-only bounded probe. No configuration loading or external processes.
use kvalah_offload::{
    Control, Workspace,
    semantic::{Index, Resolution},
};
use std::{
    io::BufRead,
    path::Path,
    time::{Duration, Instant},
};
fn main() {
    let mut args = std::env::args_os().skip(1);
    let dir = args.next().unwrap();
    assert!(args.next().is_none());
    let w = Workspace::open(Path::new(&dir), &[]).unwrap();
    let mut idx = Index::default();
    for line in std::io::stdin().lock().lines().take(128) {
        let line = line.unwrap();
        let c = Control::new(Duration::from_secs(4));
        let t = Instant::now();
        let first = idx.refresh(&w, &[&line], Resolution::SameDirectoryExact, &c);
        match first {
            Ok(v) => {
                let micros = t.elapsed().as_micros();
                let t = Instant::now();
                let second = idx
                    .refresh(&w, &[&line], Resolution::SameDirectoryExact, &c)
                    .unwrap();
                assert_eq!(v.snapshot, second.snapshot);
                let links: Vec<_> = v
                    .references
                    .iter()
                    .filter_map(|r| {
                        let def = v.definition_at(&r.location.path, r.location.byte)?;
                        Some([r.location.byte, def.location.byte])
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::json!({"links":links,"partial":v.partial,"unsupported":v.unsupported,"definitions":v.definitions.len(),"references":v.references.len(),"resolved":v.references.iter().filter(|r|r.target.is_some()).count(),"coldUs":micros,"hotUs":t.elapsed().as_micros(),"hits":second.cache_hits,"bytes":serde_json::to_vec(&v).unwrap().len()})
                );
            }
            Err(e) => println!("{}", serde_json::json!({"error":e.code()})),
        }
    }
}
