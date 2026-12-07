use std::path::{Path, PathBuf};
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
fn watch(path: &str) {
    if let Some(p) = git(&["rev-parse", "--git-path", path]) {
        let p = Path::new(&p).canonicalize().unwrap_or(PathBuf::from(p));
        println!("cargo:rerun-if-changed={}", p.display());
    }
}
fn main() {
    watch("HEAD");
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watch(&reference);
    }
    let commit = git(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=KVALAH_DAEMON_COMMIT={commit}");
}
