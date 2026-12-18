//! Exercise the built binary with an isolated authority and no work launch.
#![cfg(windows)]

use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const ENGINE: bool = cfg!(feature = "lab-engine");
const MEMORY: bool = cfg!(feature = "memory-transfer-lab");
const AUTHORITY: &str = "KVALAH_LAB_AUTHORITY_DIR";

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|value| format!("{value:02x}"))
        .collect()
}

fn host(path: &Path) -> io::Result<()> {
    fs::create_dir(path)?;
    fs::write(path.join(".kvalah-authority-lab"), b"kvalah-host-lab/1")?;
    fs::write(path.join("pool-id"), [4; 32])?;
    fs::write(
        path.join("resource-ownership.json"),
        br#"{"generation":0,"owner":null}"#,
    )?;
    fs::write(
        path.join("compute-budget-v1.json"),
        br#"{"revision":0,"settled":0,"pending":null,"day":0,"sources":{},"provider_ms":0}"#,
    )
}

struct Profile {
    path: PathBuf,
    engine: String,
    memory: String,
    leaf: String,
}

fn setup(path: PathBuf) -> io::Result<Profile> {
    fs::create_dir(&path)?;
    let engine = serde_json::to_vec(&json!({"operation":"en-prefix/2",
        "python":path.join("unopened-python.exe"),"model":path.join("unopened-model"),
        "uuid":"GPU-test","shard":0,"batch":0}))?;
    let memory = serde_json::to_vec(&json!({"endpoint":"10.0.0.1:45891","peer":"10.0.0.2",
        "rendezvous":false,"pin":"a".repeat(64),"uuid":"GPU-test",
        "protocol":"728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51"}))?;
    let leaf = b"temporary consent identity fixture without network use";
    fs::write(path.join(".kvalah-desktop-lab"), b"kvalah-desktop-lab/1")?;
    fs::write(path.join("engine02.json"), &engine)?;
    fs::write(path.join("cache.json"), &memory)?;
    fs::write(path.join("leaf.der"), leaf)?;
    fs::write(path.join("identity.der"), leaf)?;
    Ok(Profile {
        path,
        engine: digest(&engine),
        memory: digest(&memory),
        leaf: digest(leaf),
    })
}

impl Profile {
    fn command(&self, authority: Option<&Path>, args: &[&str], allowed: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kvalah-desktop"));
        command
            .current_dir(&self.path)
            .arg(&self.path)
            .args(args)
            .env_remove(AUTHORITY);
        if let Some(root) = authority {
            command.env(AUTHORITY, root);
        }
        let result = command.output().expect("native Desktop command");
        assert_eq!(
            result.status.success(),
            allowed,
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result
    }

    fn enroll_engine(&self, authority: Option<&Path>, allowed: bool) {
        self.command(
            authority,
            &[
                "--engine-consent",
                &self.engine,
                &self.leaf,
                "en-prefix/2",
                "90",
            ],
            allowed,
        );
    }

    fn enroll_memory(&self, authority: Option<&Path>, allowed: bool) {
        self.command(
            authority,
            &[
                "--cache-consent",
                &self.memory,
                &self.leaf,
                "mt01-cache",
                "90",
            ],
            allowed,
        );
    }
}

#[test]
fn laboratory_features_require_their_own_profile_consent() -> io::Result<()> {
    let temporary = kvalah_platform::private_tempdir()?;
    let root = temporary.path().join("authority");
    let other = temporary.path().join("unbound-authority");
    host(&root)?;
    host(&other)?;
    let p = setup(temporary.path().join("engine-profile"))?;
    let q = setup(temporary.path().join("memory-profile"))?;
    let detached = setup(temporary.path().join("unmarked-profile"))?;
    fs::remove_file(detached.path.join(".kvalah-desktop-lab"))?;
    let fence = fs::read(root.join("resource-ownership.json"))?;
    let ledger = fs::read(root.join("compute-budget-v1.json"))?;
    detached.enroll_engine(Some(&root), false);
    detached.enroll_memory(Some(&root), false);
    p.enroll_engine(None, false);
    q.enroll_memory(None, false);
    p.command(Some(&root), &["--engine-status"], false);
    p.command(Some(&root), &["--cache-stop"], false);
    p.enroll_engine(Some(&root), ENGINE);
    p.command(Some(&root), &["--engine-status"], ENGINE);
    p.command(Some(&other), &["--engine-status"], false);
    p.command(Some(&root), &["--cache-stop"], false);
    if ENGINE {
        p.enroll_memory(Some(&root), false);
        p.enroll_engine(Some(&root), false);
    }
    q.enroll_memory(Some(&root), MEMORY);
    q.command(Some(&root), &["--engine-status"], false);
    q.command(Some(&root), &["--engine-stop"], false);
    q.command(Some(&other), &["--cache-stop"], false);
    if MEMORY {
        q.enroll_engine(Some(&root), false);
        q.enroll_memory(Some(&root), false);
    }
    p.command(Some(&root), &["--engine-stop"], ENGINE);
    p.command(Some(&root), &["--engine-status"], false);
    p.command(Some(&root), &["--engine-stop"], ENGINE);
    q.command(Some(&root), &["--cache-stop"], MEMORY);
    assert_eq!(p.path.join("engine-consent-v2.json").is_file(), ENGINE);
    assert!(!p.path.join("memory-consent-v2.json").exists());
    assert_eq!(q.path.join("memory-consent-v2.json").is_file(), MEMORY);
    assert!(!q.path.join("engine-consent-v2.json").exists());
    assert_eq!(fs::read(root.join("resource-ownership.json"))?, fence);
    assert_eq!(fs::read(root.join("compute-budget-v1.json"))?, ledger);
    Ok(())
}
