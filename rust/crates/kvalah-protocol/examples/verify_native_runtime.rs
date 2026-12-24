//! Verify the candidate checkout and the toolchain used by the Native CI job.
use kvalah_protocol::hash::{sha256, sha256_file};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read},
    path::Path,
    process::Command,
};

const ORACLE_COMMIT: &str = "76599d18ae4961f756ec72a06d94ed9ebf9eb95a";
const ORACLE_LOCK: &str = "24a7e49a95e6d306d4c1828fd661915d06e818205080427bbdb581a22bdc3002";
const RUST_RELEASE: &str = "1.100.1";
const NODE_RELEASE: &str = "v24.20.0";
const LOCKFILE: &str = "rust/Cargo.lock";

#[derive(Serialize)]
struct Runtime<'a> {
    node: &'a str,
    node_arch: &'a str,
    cargo_lock_sha256: String,
}

fn require(ok: bool, reason: &'static str) -> io::Result<()> {
    ok.then_some(())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, reason))
}

fn git_id(id: &str) -> bool {
    id.len() == 40
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_text(path: &Path, limit: u64) -> io::Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    require(
        metadata.is_file() && metadata.len() <= limit,
        "not a bounded text file",
    )?;
    let mut text = String::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_string(&mut text)?;
    require(text.len() as u64 <= limit, "text record exceeded its bound")?;
    Ok(text)
}

fn git(root: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .output()?;
    require(
        output.status.success(),
        "Git could not read the pinned object",
    )?;
    Ok(output.stdout)
}

fn field<'a>(log: &'a str, prefix: &str) -> io::Result<&'a str> {
    let mut matches = log.lines().filter_map(|line| line.strip_prefix(prefix));
    let found = matches.next().unwrap_or_default();
    require(
        !found.is_empty() && matches.next().is_none(),
        "ambiguous rustc witness",
    )?;
    Ok(found)
}

fn platform(
    witness: &str,
    toolchain: &str,
    target: &str,
    commit: &str,
    tree: &str,
    node: &str,
    node_arch: &str,
) -> io::Result<()> {
    let (runner_os, runner_arch, machine, oracle_arch) = match target {
        "x86_64-pc-windows-msvc" => ("Windows", "X64", "x86_64", "x64"),
        "x86_64-unknown-linux-gnu" => ("Linux", "X64", "x86_64", "x64"),
        "aarch64-apple-darwin" => ("macOS", "ARM64", "arm64", "arm64"),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported Native CI host",
            ));
        }
    };
    let mut values = BTreeMap::new();
    for line in witness.lines() {
        let item = line.split_once('=');
        require(
            item.is_some_and(|(key, value)| {
                !key.is_empty() && !value.is_empty() && values.insert(key, value).is_none()
            }),
            "invalid or repeated Native CI observation",
        )?;
    }
    require(
        values.get("commit") == Some(&commit) && values.get("tree") == Some(&tree),
        "Native CI witness describes a different checkout",
    )?;
    require(
        values.get("runner_os") == Some(&runner_os)
            && values.get("runner_arch") == Some(&runner_arch)
            && values.get("machine") == Some(&machine),
        "Native CI runner or architecture differs",
    )?;
    require(
        field(toolchain, "host: ")? == target && field(toolchain, "release: ")? == RUST_RELEASE,
        "Rust compiler host or release differs",
    )?;
    require(
        node == NODE_RELEASE && node_arch == oracle_arch,
        "Node oracle version or architecture differs",
    )
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [
        root,
        commit,
        target,
        platform_log,
        compiler_log,
        node,
        node_arch,
    ] = args.as_slice()
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected repository, commit, host triple, platform log, compiler log, Node version and Node architecture",
        ));
    };
    let text = |arg: &std::ffi::OsStr| {
        arg.to_str().map(str::to_owned).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a UTF-8 Native CI value",
            )
        })
    };
    let (commit, target, node, node_arch) =
        (text(commit)?, text(target)?, text(node)?, text(node_arch)?);
    require(git_id(&commit), "expected a pinned candidate SHA")?;
    let root = Path::new(root);
    let observed = git(root, &["rev-parse", "--verify", "HEAD"])?;
    require(
        std::str::from_utf8(&observed).is_ok_and(|oid| oid.trim_end() == commit),
        "Git HEAD differs from the candidate",
    )?;
    let tree = git(root, &["rev-parse", "--verify", "HEAD^{tree}"])?;
    let tree = std::str::from_utf8(&tree)
        .map_err(io::Error::other)?
        .trim_end();
    require(git_id(tree), "invalid Native CI checkout tree")?;
    platform(
        &read_text(Path::new(platform_log), 4096)?,
        &read_text(Path::new(compiler_log), 64 * 1024)?,
        &target,
        &commit,
        tree,
        &node,
        &node_arch,
    )?;
    let lockfile = root.join(LOCKFILE);
    require(
        fs::symlink_metadata(&lockfile)?.is_file(),
        "candidate Cargo.lock is not a regular file",
    )?;
    let cargo_lock_sha256 = sha256_file(&lockfile)?;
    require(
        cargo_lock_sha256
            == sha256(&git(
                root,
                &["cat-file", "blob", &format!("{commit}:{LOCKFILE}")],
            )?),
        "checked-out Cargo.lock differs from the candidate",
    )?;
    require(
        sha256(&git(
            root,
            &["cat-file", "blob", &format!("{ORACLE_COMMIT}:{LOCKFILE}")],
        )?)
        .to_string()
            == ORACLE_LOCK,
        "historical Cargo.lock differs from the registered oracle",
    )?;
    serde_json::to_writer(
        io::stdout().lock(),
        &Runtime {
            node: &node,
            node_arch: &node_arch,
            cargo_lock_sha256: cargo_lock_sha256.to_string(),
        },
    )?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_native_runner_matches_its_rust_and_oracle_architecture() -> io::Result<()> {
        for (os, runner, machine, target, node_arch) in [
            ("Windows", "X64", "x86_64", "x86_64-pc-windows-msvc", "x64"),
            ("Linux", "X64", "x86_64", "x86_64-unknown-linux-gnu", "x64"),
            ("macOS", "ARM64", "arm64", "aarch64-apple-darwin", "arm64"),
        ] {
            let witness = format!(
                "commit=commit\r\ntree=tree\r\nrunner_os={os}\r\nrunner_arch={runner}\r\nmachine={machine}\r\n"
            );
            let toolchain =
                format!("Default host: {target}\nhost: {target}\nrelease: {RUST_RELEASE}\n");
            let verify = |witness: &str, toolchain: &str, node, architecture| {
                platform(
                    witness,
                    toolchain,
                    target,
                    "commit",
                    "tree",
                    node,
                    architecture,
                )
            };
            verify(&witness, &toolchain, NODE_RELEASE, node_arch)?;
            for invalid in [
                witness.replace("commit=commit", "commit=other"),
                witness.replace("tree=tree", "tree=other"),
                witness.replace(os, "unknown"),
                witness.replace(&format!("runner_arch={runner}"), "runner_arch=unknown"),
                witness.replace(&format!("machine={machine}"), "machine=unknown"),
                format!("{witness}commit=commit\n"),
            ] {
                assert!(verify(&invalid, &toolchain, NODE_RELEASE, node_arch).is_err());
            }
            for invalid in [
                toolchain.replace(RUST_RELEASE, "1.89.0"),
                toolchain.replace(&format!("\nhost: {target}"), ""),
                format!("{toolchain}host: {target}\n"),
            ] {
                assert!(verify(&witness, &invalid, NODE_RELEASE, node_arch).is_err());
            }
            assert!(verify(&witness, &toolchain, "v22.0.0", node_arch).is_err());
            assert!(verify(&witness, &toolchain, NODE_RELEASE, "ia32").is_err());
        }
        Ok(())
    }
}
