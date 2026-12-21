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

#[cfg(feature = "lab-engine")]
#[test]
fn continuation_inspect_uses_a_coordinator_acceptance_and_an_independent_live_grant()
-> io::Result<()> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use kvalah_coordinator::paired::engine01::{adam::BYTES, sync_continue};
    use ring::{
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
    };
    use serde_json::Value;
    use std::time::{SystemTime, UNIX_EPOCH};

    let temporary = kvalah_platform::private_tempdir()?;
    let fixture = temporary.path();
    let authority = fixture.join("authority");
    host(&authority)?;
    let openssl = std::env::var_os("KVALAH_TEST_OPENSSL")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let bundled = PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_default())
                .join("Git")
                .join("usr")
                .join("bin")
                .join("openssl.exe");
            if bundled.is_file() {
                bundled
            } else {
                PathBuf::from("openssl")
            }
        });
    let run_openssl = |args: &[&str]| -> io::Result<()> {
        let output = Command::new(&openssl)
            .args(args)
            .current_dir(fixture)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-nodes",
        "-days",
        "1",
        "-subj",
        "/CN=Kvalah continuation QA",
        "-keyout",
        "private.pem",
        "-outform",
        "DER",
        "-out",
        "coordinator.der",
        "-addext",
        "basicConstraints=critical,CA:FALSE",
        "-addext",
        "keyUsage=critical,digitalSignature",
        "-addext",
        "extendedKeyUsage=serverAuth",
    ])?;
    run_openssl(&[
        "pkcs8",
        "-topk8",
        "-nocrypt",
        "-in",
        "private.pem",
        "-outform",
        "DER",
        "-out",
        "key.der",
    ])?;
    let leaf = fs::read(fixture.join("coordinator.der"))?;
    let randomness = SystemRandom::new();
    let key = EcdsaKeyPair::from_pkcs8(
        &ECDSA_P256_SHA256_ASN1_SIGNING,
        &fs::read(fixture.join("key.der"))?,
        &randomness,
    )
    .unwrap();
    let accepted_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 10;
    let members = ["ab".repeat(32), "cd".repeat(32), "ef".repeat(32)];
    let cohort = "25".repeat(32);
    let parent = digest(&vec![0; BYTES]);
    let weights = vec![0.25f32.to_le_bytes(); BYTES / 4].concat();
    let child = digest(&weights);
    let manifest = serde_json::to_vec(&json!({
        "version":sync_continue::FIRST,"cohort":cohort,"parent":parent,"child":child,"generation":42,
        "dtype":"f32le","shape":[4,896,8],"weights":STANDARD.encode(&weights),
        "roles":members.iter().enumerate().map(|(slot,member)| json!({"slot":slot,"member":member})).collect::<Vec<_>>(),
    }))?;
    let signature = key
        .sign(
            &randomness,
            &[b"kvalah\0en-delivery-v2\0".as_slice(), &manifest].concat(),
        )
        .unwrap();
    // Match the existing Signed canonical field order.
    let seal = format!(
        r#"{{"leaf":"{}","payload":"{}","signature":"{}"}}"#,
        STANDARD.encode(&leaf),
        STANDARD.encode(&manifest),
        STANDARD.encode(signature.as_ref()),
    );
    let acceptance = authority.join(format!("engine-accepted-{cohort}.json"));
    let save = |value: &str| {
        fs::write(
            &acceptance,
            format!(
                r#"{{"format":"kvalah.en.accepted-a0/1","accepted_at":{accepted_at},"seal":{value}}}"#
            ),
        )
    };
    let clock = accepted_at + 10;
    let request = json!({
        "version":sync_continue::CONTINUE,"checkpoint":digest(seal.as_bytes()),"cohort":cohort,
        "parent":child,"round":2,"participant":members[0],"issued":clock-6,"expires":clock+70,
        "steps":1,"moments":null,
    });
    let install = |label: &str, request: &Value| -> io::Result<Profile> {
        let mut profile = setup(fixture.join(label))?;
        let raw =
            serde_json::to_vec(&json!({"operation":"en-a0-continue/2","continuation":request}))?;
        fs::write(profile.path.join("engine02.json"), &raw)?;
        fs::write(profile.path.join("leaf.der"), &leaf)?;
        profile.engine = digest(&raw);
        profile.leaf = digest(&leaf);
        profile.command(
            Some(&authority),
            &[
                "--engine-consent",
                &profile.engine,
                &profile.leaf,
                "en-a0-continue/2",
                "90",
            ],
            true,
        );
        Ok(profile)
    };
    let owner_before = fs::read(authority.join("resource-ownership.json"))?;
    let budget_before = fs::read(authority.join("compute-budget-v1.json"))?;
    let profile = install("correct", &request)?;
    let status: Value = serde_json::from_slice(
        &profile
            .command(Some(&authority), &["--engine-status"], true)
            .stdout,
    )?;
    assert!(
        status["generation"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > 0
    );
    assert_eq!(status["round"], 2);
    profile.command(Some(&authority), &["--engine-inspect"], false);
    save(&seal)?;
    for _ in 0..2 {
        let inspected: Value = serde_json::from_slice(
            &profile
                .command(Some(&authority), &["--engine-inspect"], true)
                .stdout,
        )?;
        assert_eq!(inspected["round"], 2);
        assert_eq!(inspected["parent"], child);
        assert_eq!(inspected["apply"], false);
        assert_eq!(inspected["gpu_dispatched"], false);
        assert_eq!(inspected["moments_mixed"], false);
    }
    for (label, field, wrong) in [
        ("expired", "expires", json!(clock - 1)),
        ("future", "issued", json!(clock + 30)),
        ("skip", "round", json!(3)),
        ("old-parent", "parent", json!("01".repeat(32))),
        ("foreign-participant", "participant", json!("09".repeat(32))),
        (
            "unverified-adam",
            "moments",
            json!({"owner":members[0],"first":"11".repeat(32),"second":"22".repeat(32)}),
        ),
    ] {
        let mut changed = request.clone();
        changed[field] = wrong;
        install(label, &changed)?.command(Some(&authority), &["--engine-inspect"], false);
    }
    let mut damaged: Value = serde_json::from_str(&seal)?;
    damaged["signature"] = json!(STANDARD.encode([1; 36]));
    save(&serde_json::to_string(&damaged)?)?;
    profile.command(Some(&authority), &["--engine-inspect"], false);
    save(&seal)?;
    let config = profile.path.join("engine02.json");
    let original = fs::read(&config)?;
    let mut changed = original.clone();
    changed.push(b' ');
    fs::write(&config, changed)?;
    profile.command(Some(&authority), &["--engine-inspect"], false);
    fs::write(&config, original)?;
    profile.command(Some(&authority), &["--pair-compute", "train", "24"], false);
    profile.command(Some(&authority), &["--engine-stop"], true);
    profile.command(Some(&authority), &["--engine-inspect"], false);
    assert_eq!(
        fs::read(authority.join("resource-ownership.json"))?,
        owner_before
    );
    assert_eq!(
        fs::read(authority.join("compute-budget-v1.json"))?,
        budget_before
    );
    Ok(())
}
