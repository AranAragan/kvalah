use super::*;
use serde_json::json;
use std::fs;
use std::time::Duration;

fn run(workspace: &Workspace, query: Value) -> Result<Value> {
    let mut result = workspace.execute(
        Request::parse(query)?,
        &Control::new(Duration::from_secs(4)),
    )?;
    result.as_object_mut().unwrap().remove("ms");
    Ok(result)
}

fn write(root: &Path, path: &str, source: &str) {
    fs::write(root.join(path), source).unwrap();
}

#[test]
fn cache_revalidates_content_identity_path_and_workspace() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let workspace = Workspace::open_with_analysis_cache(root.path(), &[]).unwrap();
    let isolated = Workspace::open_with_analysis_cache(other.path(), &[]).unwrap();
    let query = |name| json!({"op":"outline","path":name});
    write(root.path(), "a.ts", "export const one = 1;");
    let initial = run(&workspace, query("a.ts")).unwrap();
    let file = root.path().join("a.ts");
    let orig = fs::metadata(&file).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(orig - Duration::from_secs(300))
        .unwrap();
    assert_eq!(run(&workspace, query("a.ts")).unwrap(), initial);
    assert_eq!(workspace.analysis_cache_stats().unwrap().ast.hits, 1);
    let kept = fs::metadata(&file).unwrap().modified().unwrap();
    write(root.path(), "a.ts", "export const two = 2;");
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(kept)
        .unwrap();
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), kept);
    let changed = run(&workspace, query("a.ts")).unwrap();
    assert_eq!(changed["symbols"][0]["name"], "two");
    assert_eq!(workspace.analysis_cache_stats().unwrap().ast.misses, 2);
    // Keep the original inode alive so reuse cannot make the replacement ambiguous.
    fs::rename(&file, root.path().join("previous.ts")).unwrap();
    write(root.path(), "a.ts", "export const two = 2;");
    assert_eq!(run(&workspace, query("a.ts")).unwrap(), changed);
    assert_eq!(workspace.analysis_cache_stats().unwrap().ast.misses, 3);
    fs::rename(&file, root.path().join("moved.ts")).unwrap();
    assert_eq!(run(&workspace, query("a.ts")), Err(Error::NotFound));
    assert_eq!(
        run(&workspace, query("moved.ts")).unwrap()["path"],
        "moved.ts"
    );
    assert_eq!(workspace.analysis_cache_stats().unwrap().ast.misses, 4);
    write(other.path(), "moved.ts", "export const three = 3;");
    assert_eq!(
        run(&isolated, query("moved.ts")).unwrap()["symbols"][0]["name"],
        "three"
    );
    assert_eq!(isolated.analysis_cache_stats().unwrap().ast.hits, 0);
}

#[test]
fn graph_revalidates_read_failures_configs_and_import_changes() {
    let root = tempfile::tempdir().unwrap();
    let workspace = Workspace::open_with_analysis_cache(root.path(), &[]).unwrap();
    let cold = Workspace::open(root.path(), &[]).unwrap();
    let query = || json!({"op":"deps","full":true});
    write(root.path(), "a.ts", "import { b } from './b.js';");
    write(root.path(), "b.ts", "export const b = 1;");
    let before = run(&workspace, query()).unwrap();
    assert_eq!(before["complete"], true);
    assert_eq!(before["edges"], 1);
    assert_eq!(run(&workspace, query()).unwrap(), before);
    assert_eq!(workspace.analysis_cache_stats().unwrap().graph.hits, 1);
    write(root.path(), "a.ts", "import { b } from './c.js';");
    let after = run(&workspace, query()).unwrap();
    assert_eq!(after["complete"], false);
    assert_eq!(after["edges"], 0);
    assert_eq!(after["incomplete"]["unresolved"], 1);
    assert_eq!(run(&workspace, query()).unwrap(), after);
    assert_eq!(run(&cold, query()).unwrap(), after);
    assert_eq!(workspace.analysis_cache_stats().unwrap().graph.hits, 2);
    write(root.path(), "c.ts", "export const b = 1;");
    assert_eq!(run(&workspace, query()).unwrap()["edges"], 1);
    write(
        root.path(),
        "tsconfig.json",
        r#"{"compilerOptions":{"paths":{"@/*":["src/*"]}}}"#,
    );
    let config = run(&workspace, query()).unwrap();
    assert_eq!(config["complete"], false);
    assert_eq!(config, run(&cold, query()).unwrap());
    let bad = Workspace::open_with_analysis_cache(root.path(), &["^c\\.ts$".into()]).unwrap();
    let blocked = run(&bad, query()).unwrap();
    assert_eq!(blocked["edges"], 0);
    assert_eq!(blocked["complete"], false);
    // A rule change creates a fresh immutable grant. Neither cache is shared.
    assert_ne!(blocked, config);
    assert_eq!(bad.analysis_cache_stats().unwrap().graph.hits, 0);
    assert_eq!(run(&bad, query()).unwrap(), blocked);
}

#[test]
fn caches_enforce_secrets_and_links_after_a_warm_read() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let workspace = Workspace::open_with_analysis_cache(root.path(), &[]).unwrap();
    let query = || json!({"op":"outline","path":"a.ts"});
    write(root.path(), "a.ts", "export const publicNumber = 1;");
    run(&workspace, query()).unwrap();
    let file = root.path().join("a.ts");
    let marker = "synthetic-secret-for-filter";
    write(
        root.path(),
        "a.ts",
        &format!("export const user_password = '{marker}';"),
    );
    assert_eq!(run(&workspace, query()), Err(Error::Sensitive));
    fs::remove_file(&file).unwrap();
    write(outside.path(), "b.ts", "export const mustNotRead = 1;");
    fs::hard_link(outside.path().join("b.ts"), &file).unwrap();
    assert_eq!(run(&workspace, query()), Err(Error::Link));
    #[cfg(unix)]
    {
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(outside.path().join("b.ts"), &file).unwrap();
        assert_eq!(run(&workspace, query()), Err(Error::Link));
    }
    assert_eq!(workspace.analysis_cache_stats().unwrap().ast.hits, 0);
}

#[test]
fn concurrent_access_and_cancellation_keep_the_same_verified_result() {
    let root = tempfile::tempdir().unwrap();
    let workspace = Workspace::open_with_analysis_cache(root.path(), &[]).unwrap();
    write(root.path(), "a.ts", "export const one = 1;");
    let query = || json!({"op":"deps","full":true});
    let control = Control::new(Duration::from_secs(4));
    control.cancel();
    assert_eq!(
        workspace.execute(Request::parse(query()).unwrap(), &control),
        Err(Error::Cancelled)
    );
    assert_eq!(workspace.analysis_cache_stats().unwrap().ast.entries, 0);
    std::thread::scope(|scope| {
        let queries: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| run(&workspace, query()).unwrap()))
            .collect();
        let expected = run(&workspace, query()).unwrap();
        for thread in queries {
            assert_eq!(thread.join().unwrap(), expected);
        }
    });
    assert_eq!(workspace.analysis_cache_stats().unwrap().ast.entries, 1);
    assert_eq!(workspace.analysis_cache_stats().unwrap().graph.entries, 1);
    workspace.clear_analysis_cache();
    assert_eq!(workspace.analysis_cache_stats().unwrap().ast.entries, 0);
    assert_eq!(workspace.analysis_cache_stats().unwrap().graph.entries, 0);
}
