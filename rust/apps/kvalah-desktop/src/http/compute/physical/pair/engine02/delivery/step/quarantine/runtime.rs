//! The isolated child never receives the credential or delivery directories.
//! A one-use scratch capability contains exactly three pinned data files.
use super::*;
use std::fs;
const BOX: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../compute/python/kvalah_compute/engine_box.py"
));
const BOOT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../compute/python/kvalah_compute/engine_quarantine.py"
));
const COHORT_KERNEL: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../compute/python/kvalah_compute/cohort_stage.py"
));
const TAIL: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../compute/python/kvalah_compute/engine_tail.py"
));

fn kernel() -> io::Result<String> {
    // Compile from the same functions, without the full-model loader, tokenizer,
    // free-form commands, or train and evaluation data readers.
    fn part<'a>(s: &'a str, from: &str, to: &str) -> io::Result<&'a str> {
        let start = s.find(from).ok_or_else(invalid)?;
        let end = s[start..].find(to).ok_or_else(invalid)?;
        Ok(&s[start..start + end])
    }
    let cohort = COHORT_KERNEL.replace("\r\n", "\n");
    let tail = TAIL.replace("\r\n", "\n");
    let mut code = BOOT.replace("\r\n", "\n");
    code.push('\n');
    for piece in [
        part(&cohort, "def check(ok):", "def unpack(")?,
        "\nsite = isolation()\nimport numpy as np\n",
        part(
            &cohort,
            "if apple:\n    import mlx.core as xp",
            "def load():",
        )?,
        part(&tail, "tail_pin =", "def boundary_inputs(")?,
        part(&tail, "def load_tail():", "def export_batch(")?,
        part(&tail, "def tail_batch(", "def checked_en02(")?,
        part(&cohort, "def f32(", "def train(")?,
        "\nexecute_one()\n",
    ] {
        code.push_str(piece);
    }
    check(code.len() < 20000)?;
    Ok(code)
}

fn digest(file: &Path) -> io::Result<String> {
    let mut f = File::open(file)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 16384];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex_digest(h))
}

#[cfg(windows)]
fn runtime_pin(root: &Path, poll: &impl Fn() -> io::Result<()>) -> io::Result<String> {
    let mut files = std::collections::BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for e in fs::read_dir(dir)? {
            let p = e?.path();
            let ty = p.symlink_metadata()?.file_type();
            use std::os::windows::fs::MetadataExt;
            check(!ty.is_symlink() && p.symlink_metadata()?.file_attributes() & 0x400 == 0)?;
            if ty.is_dir() {
                pending.push(p);
            } else {
                check(ty.is_file())?;
                let key = p
                    .strip_prefix(root)
                    .map_err(|_| invalid())?
                    .to_str()
                    .ok_or_else(invalid)?
                    .replace('\\', "/");
                files.insert(key, p);
            }
            check(files.len() + pending.len() < 6000)?;
        }
    }
    check(matches!(files.len(), 4644 | 4647))?;
    let mut h = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    for (i, (k, p)) in files.into_iter().enumerate() {
        if i % 128 == 0 {
            poll()?;
        }
        h.update(k.as_bytes());
        h.update([0]);
        let mut f = File::open(p)?;
        let mut part = Sha256::new();
        let mut total = 0;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            part.update(&buf[..n]);
            total += n;
            if total > 32 << 20 {
                poll()?;
                total = 0;
            }
        }
        h.update(part.finalize());
    }
    Ok(hex_digest(h))
}

impl Spec {
    pub(in super::super) fn validate(&self) -> io::Result<()> {
        check(
            self.python.is_absolute()
                && self.rx.is_absolute()
                && hex(&self.runtime_digest, 64)
                && self
                    .excluded
                    .iter()
                    .all(|p| p.is_absolute() && !p.starts_with(&self.rx)),
        )?;
        #[cfg(windows)]
        check(
            self.uuid.starts_with("GPU-")
                && self.uuid.len() == 40
                && self.uuid[4..]
                    .bytes()
                    .all(|b| b == b'-' || b.is_ascii_hexdigit())
                && self
                    .container
                    .as_ref()
                    .and_then(|s| s.strip_prefix("Kvalah.NE02."))
                    .is_some_and(|s| hex(s, 32))
                && self.sid_hash.as_ref().is_some_and(|x| hex(x, 64))
                && matches!(
                    self.runtime_digest.as_str(),
                    "acb7b904f1f6040afd9afecaf6e04960c9a8f215671c1b80af1ff822b9677ae5"
                        | "0b4a3f0c7270066721ca9c2e6952476a4c3e8db86db92fd1308a77bb5ad6926a"
                ),
        )?;
        #[cfg(target_os = "macos")]
        check(
            self.container.is_none()
                && self.sid_hash.is_none()
                && self.uuid == "M1 Pro"
                && self.runtime_digest
                    == "9ac4ea19e8daa270c3560179bb0d1b778fffd22a656fc51baa2645895e333465",
        )?;
        Ok(())
    }
    pub(super) fn verify(&self, poll: &impl Fn() -> io::Result<()>) -> io::Result<()> {
        self.validate()?;
        poll()?;
        check(
            self.rx.symlink_metadata()?.is_dir()
                && self.excluded.iter().all(|p| p.is_file())
                && self.excluded[0].metadata()?.len() == 988097824,
        )?;
        #[cfg(windows)]
        {
            check(
                digest(&self.python)?
                    == "0b471133e110cfb53a061cad528ce8e517d7b9ac41a0a396c39ad795a487fc14",
            )?;
            check(runtime_pin(&self.rx, poll)? == self.runtime_digest)?;
        }
        #[cfg(target_os = "macos")]
        check(digest(&self.python)? == self.runtime_digest)?;
        Ok(())
    }
    pub(super) fn command(
        &self,
        t: &Ticket,
        remote: bool,
        #[cfg(target_os = "macos")] compiler: &super::metal_cache::Scratch,
    ) -> io::Result<Command> {
        self.validate()?;
        let root = self.rx.join("en-pack");
        let packet = json!({"assignment":t.assignment,"root":root,"activation":t.input.activation,
            "batch_pin":lab::digest(&encode(&t.input.packet)?),"a":A,"manifest":tail::MANIFEST,"device":device(remote,t.shard)});
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new(kvalah_platform::interpreter(&self.python)?);
            c.args(["-I", "-B", "-S", "-u", "-c", BOX])
                .arg(self.container.as_ref().ok_or_else(invalid)?)
                .arg(self.sid_hash.as_ref().ok_or_else(invalid)?)
                .arg(&self.rx)
                .env("CUDA_VISIBLE_DEVICES", &self.uuid);
            c
        };
        #[cfg(target_os = "macos")]
        let mut cmd = {
            let _ = BOX;
            let mut c = Command::new("/usr/bin/sandbox-exec");
            let mut policy = self.sandbox(&root)?;
            c.env_clear();
            compiler.configure(&mut c, &mut policy)?;
            c.arg("-p")
                .arg(policy)
                .arg(&self.python)
                .args(["-I", "-B", "-S", "-u", "-c"])
                .current_dir(&root)
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &root)
                .env("TMPDIR", &root)
                .env("OMP_NUM_THREADS", "1")
                .env("OPENBLAS_NUM_THREADS", "1");
            c
        };
        cmd.arg(kernel()?)
            .arg(packet.to_string())
            .args(&self.excluded);
        Ok(cmd)
    }
    #[cfg(target_os = "macos")]
    fn sandbox(&self, root: &Path) -> io::Result<String> {
        let py = self.python.canonicalize()?;
        let framework = py.parent().and_then(Path::parent).ok_or_else(invalid)?;
        let app = framework.join("Resources/Python.app/Contents/MacOS/Python");
        check(digest(&app)? == "7d14619c650b70385701c6ebc2fe0abd20de6b8c1d03ec841c5354da738d4103")?;
        let env = self
            .python
            .parent()
            .and_then(Path::parent)
            .ok_or_else(invalid)?;
        let home = PathBuf::from(std::env::var_os("HOME").ok_or_else(invalid)?);
        check(
            env.join("pyvenv.cfg").is_file()
                && env.join("lib/python3.12/site-packages").is_dir()
                && env.canonicalize()? == env
                && root.canonicalize()? == root
                && home.canonicalize()? == home
                && self.excluded.iter().all(|path| {
                    path.canonicalize()
                        .as_ref()
                        .is_ok_and(|resolved| resolved == path)
                }),
        )?;
        sandbox_rules(&home, env, root, &py, &app, &self.excluded)
    }
}

// Keep policy construction available to non-Apple contract tests.
#[cfg(any(test, target_os = "macos"))]
fn sandbox_rules(
    home: &Path,
    env: &Path,
    root: &Path,
    py: &Path,
    app: &Path,
    excluded: &[PathBuf; 3],
) -> io::Result<String> {
    let framework = py.parent().and_then(Path::parent).ok_or_else(invalid)?;
    check(
        home.is_absolute()
            && home.parent().is_some()
            && env.starts_with(home)
            && env != home
            && root.starts_with(home)
            && root != home
            && !root.starts_with(env)
            && !env.starts_with(root)
            && root.file_name().is_some_and(|name| name == "en-pack")
            && framework.is_absolute()
            && !framework.starts_with(home)
            && excluded.iter().all(|p| !p.starts_with(root)),
    )?;
    let mut rules = String::from(
        "(version 1)(deny default)(import \"system.sb\")(deny network*)(deny process-fork)(allow sysctl-read)(allow file-read-metadata)(allow file-read* (literal \"/dev/urandom\")(literal \"/dev/random\")(literal \"/dev/null\"))",
    );
    // A home-wide deny also matches later read grants on Darwin. Keep
    // writes forbidden, and exclude only the two verified read roots.
    rules.push_str(&format!(
            "(deny file-write* (subpath {0}))(deny file-read-data (require-all (subpath {0})(require-not (subpath {1}))(require-not (subpath {2}))))",
            json!(home), json!(env), json!(root)
        ));
    // Restrict the hardware grant to Metal's accelerator and surfaces.
    // No WindowServer, network, preference or general IOKit access.
    rules.push_str(concat!(
            "(allow iokit-open-service (iokit-registry-entry-class \"IOAccelerator\" \"IOSurfaceRoot\"))",
            "(allow iokit-open-user-client (iokit-connection \"IOAccelerator\")",
            "(iokit-user-client-class \"IOAccelerationUserClient\" \"IOSurfaceAcceleratorClient\" ",
            "\"IOSurfaceRootUserClient\" \"IOSurfaceSendRight\"))"
        ));
    for f in [py, app] {
        rules.push_str(&format!("(allow process-exec (literal {}))", json!(f)));
    }
    for p in [
        framework,
        env,
        Path::new("/System"),
        Path::new("/usr/lib"),
        Path::new("/usr/share"),
        Path::new("/Library/Apple"),
    ] {
        check(
            p.has_root()
                && p != home
                && p.parent().is_some()
                && excluded.iter().all(|f| !f.starts_with(p)),
        )?;
        rules.push_str(&format!(
            "(allow file-read* file-map-executable (subpath {}))",
            json!(p)
        ));
    }
    rules.push_str(&format!("(allow file-read* (subpath {}))", json!(root)));
    for p in excluded {
        rules.push_str(&format!(
            "(deny file-read* file-write* (literal {}))",
            json!(p)
        ));
    }
    Ok(rules)
}

pub(super) struct Workspace {
    root: PathBuf,
    files: [String; 4],
}
impl Workspace {
    pub(super) fn stage(
        spec: &Spec,
        t: &Ticket,
        manifest: &[u8],
        weights: &mut File,
        data: &[u8],
        poll: &impl Fn() -> io::Result<()>,
    ) -> io::Result<Self> {
        let root = spec.rx.join("en-pack");
        fs::create_dir(&root)?;
        let files = [
            "manifest.json".into(),
            "tail.safetensors".into(),
            format!("x{}.bin", t.input.packet.indices[0]),
            "batch.json".into(),
        ];
        let create = |i: usize| File::create_new(root.join(&files[i]));
        create(0)?.write_all(manifest)?;
        create(2)?.write_all(data)?;
        create(3)?.write_all(&encode(&t.input.packet)?)?;
        let mut f = create(1)?;
        weights.rewind()?;
        let mut h = Sha256::new();
        let mut buf = vec![0; 1 << 20];
        let mut total = 0;
        loop {
            if total % (16 << 20) == 0 {
                poll()?;
            }
            let n = weights.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total += n;
            check(total <= WEIGHT_BYTES as usize)?;
            h.update(&buf[..n]);
            f.write_all(&buf[..n])?;
        }
        f.sync_all()?;
        check(total == WEIGHT_BYTES as usize && hex_digest(h) == tail::FILE)?;
        Ok(Self { root, files })
    }
    pub(super) fn finish(self) -> io::Result<()> {
        check(self.root.symlink_metadata()?.is_dir())?;
        for file in self.files {
            fs::remove_file(self.root.join(file))?;
        }
        fs::remove_dir(self.root)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn metal_reads_only_disjoint_lab_roots_under_home() {
        use std::path::Path;
        let base = std::env::temp_dir();
        let home = base.join("qa");
        let env = home.join("venv");
        let pack = home.join("job/en-pack");
        let py = base.join("runtime/bin/python");
        let app = base.join("runtime/app");
        let denied = [
            home.join("snapshot"),
            home.join("enrollment"),
            home.join("policy"),
        ];
        let build =
            |v: &Path, data: &Path| super::sandbox_rules(&home, v, data, &py, &app, &denied);
        let policy = build(&env, &pack).unwrap();
        for p in [&env, &pack] {
            assert!(policy.contains(&format!("(require-not (subpath {}))", serde_json::json!(p))));
        }
        for p in &denied {
            assert!(policy.contains(&format!(
                "(deny file-read* file-write* (literal {}))",
                serde_json::json!(p)
            )));
        }
        for rule in [
            "(deny default)",
            "(deny network*)",
            "(deny process-fork)",
            "(deny file-write* (subpath",
            "IOAccelerator",
            "IOSurfaceRoot",
        ] {
            assert!(policy.contains(rule));
        }
        for bad in [
            "(allow file-write",
            "(allow network",
            "(allow mach-lookup",
            "(allow iokit-open)",
        ] {
            assert!(!policy.contains(bad));
        }
        assert!(build(&home, &pack).is_err());
        assert!(build(&env, &env.join("en-pack")).is_err());
        assert!(build(&env, &home).is_err());
        assert!(build(&base, &pack).is_err());
        assert!(build(&denied[0], &pack).is_err());
    }

    #[test]
    fn embedded_tail_has_no_snapshot_or_external_inputs() {
        let src = super::kernel().unwrap();
        assert_eq!(src.matches("def step(").count(), 1);
        assert!(src.contains("xp.autograd.grad(loss, t)") && src.contains("xp.value_and_grad"));
        for bad in [
            "def load():",
            "tokenizers",
            "tickets.json",
            "model.safetensors",
            "def train(",
            "import socket",
        ] {
            assert!(!src.contains(bad));
        }
    }
}
