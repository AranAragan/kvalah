use kvalah_python::identity::{checked_probe, confirm, hash_package};
use serde_json::json;
use std::fs;

#[test]
fn observed_package_and_age() {
    let t = tempfile::tempdir().unwrap();
    let file = t.path().join("модуль.py");
    fs::write(&file, b"# line\n").unwrap();
    let lf = hash_package(t.path()).unwrap();
    fs::write(&file, b"# line\r\n").unwrap();
    let crlf = hash_package(t.path()).unwrap();
    assert_ne!(lf, crlf);
    fs::write(t.path().join("log.txt"), b"irrelevant").unwrap();
    assert_eq!(hash_package(t.path()).unwrap(), crlf);
    let path = t.path().join("python");
    let mut probe = json!({"python":"3.12","prefix":t.path(),"executable":path,"fusion_protocol":1,
       "package_sha256":lf,"platform":"win32","sidecar":"0.4.0","backend_ok":true});
    let id = checked_probe(&probe, path.to_str().unwrap(), "mock", "test").unwrap();
    assert!(confirm(&id, &id, 10, 20, 10).is_ok());
    assert_eq!(
        confirm(&id, &id, 10, 21, 10).unwrap_err().code(),
        "RUNTIME_STALE"
    );
    assert_eq!(
        confirm(&id, &id, 30, 21, 10).unwrap_err().code(),
        "RUNTIME_STALE"
    );
    probe["package_sha256"] = json!(crlf);
    let changed = checked_probe(&probe, path.to_str().unwrap(), "mock", "test").unwrap();
    assert_eq!(
        confirm(&id, &changed, 10, 11, 10).unwrap_err().code(),
        "RUNTIME_MISMATCH"
    );
    probe["backend_ok"] = json!(false);
    assert!(checked_probe(&probe, path.to_str().unwrap(), "mock", "test").is_none());
    let bad = json!({"fingerprint":"z".repeat(64)});
    assert!(confirm(&bad, &bad, 10, 11, 10).is_err());
}
#[cfg(unix)]
#[test]
fn symlinked_venv_keeps_lexical_identity() {
    use std::os::unix::fs::symlink;
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("python3");
    let alias = t.path().join("python");
    fs::write(&path, b"fixture").unwrap();
    symlink(&path, &alias).unwrap();
    assert_eq!(kvalah_platform::interpreter(&alias).unwrap(), alias);
    let probe = json!({"python":"3.12","prefix":t.path(),"executable":alias,"fusion_protocol":1,
       "package_sha256":"0".repeat(64),"platform":"linux","sidecar":"0.4.0","backend_ok":true});
    assert!(checked_probe(&probe, alias.to_str().unwrap(), "mock", "test").is_some());
    assert!(checked_probe(&probe, path.to_str().unwrap(), "mock", "test").is_none());
}
