//! Verify the candidate checkout and the toolchain used by the Native CI job.
use kvalah_protocol::hash::{sha256, sha256_file};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs,
    io::{self, Read, Seek, SeekFrom},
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

#[derive(Serialize)]
struct TestedBuild<'a> {
    source: &'a str,
    name: &'static str,
    arch: &'static str,
    platform: &'static str,
    profile: &'static str,
    sha256: String,
    licenses: BTreeMap<&'static str, String>,
    package_sha256: String,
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

fn checked_tree(root: &Path, commit: &str) -> io::Result<String> {
    require(git_id(commit), "expected a pinned candidate SHA")?;
    let head = git(root, &["rev-parse", "--verify", "HEAD"])?;
    require(
        std::str::from_utf8(&head).is_ok_and(|oid| oid.trim_end() == commit),
        "Git HEAD differs from the candidate",
    )?;
    let tree = git(root, &["rev-parse", "--verify", "HEAD^{tree}"])?;
    let tree = std::str::from_utf8(&tree)
        .map_err(io::Error::other)?
        .trim_end();
    require(git_id(tree), "invalid Native CI checkout tree")?;
    Ok(tree.to_owned())
}

fn verify_image(mut image: impl Read + Seek, target: &str) -> io::Result<()> {
    let mut header = [0_u8; 64];
    image.read_exact(&mut header)?;
    let matches = match target {
        "x86_64-pc-windows-msvc" => {
            let offset = u32::from_le_bytes(header[60..64].try_into().expect("PE offset width"));
            if !header.starts_with(b"MZ") || !(64..=1024 * 1024).contains(&offset) {
                return Err(io::Error::other("Native Desktop PE header is invalid"));
            }
            image.seek(SeekFrom::Start(u64::from(offset)))?;
            let mut pe = [0; 6];
            image.read_exact(&mut pe)?;
            pe == *b"PE\0\0\x64\x86"
        }
        "x86_64-unknown-linux-gnu" => {
            header.starts_with(b"\x7fELF\x02\x01\x01") && header[18..20] == [62, 0]
        }
        "aarch64-apple-darwin" => {
            header.starts_with(&[0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01])
        }
        _ => false,
    };
    require(
        matches,
        "Native Desktop executable has a different architecture",
    )
}

fn tested_build<'a>(root: &Path, source: &'a str, target: &str) -> io::Result<TestedBuild<'a>> {
    checked_tree(root, source)?;
    let (name, arch, platform) = match target {
        "x86_64-pc-windows-msvc" => ("kvalah-desktop.exe", "x64", "win32"),
        "x86_64-unknown-linux-gnu" => ("kvalah-desktop", "x64", "linux"),
        "aarch64-apple-darwin" => ("kvalah-desktop", "arm64", "darwin"),
        _ => return Err(io::Error::other("unsupported Native Desktop build target")),
    };
    let open = |path: &Path| {
        require(
            fs::symlink_metadata(path)?.is_file(),
            "Native build input is not a regular file",
        )?;
        fs::File::open(path)
    };
    let mut binary = open(&root.join("rust/target/release").join(name))?;
    verify_image(&mut binary, target)?;
    binary.rewind()?;
    let sha256 = kvalah_protocol::hash::sha256_reader(binary)?.to_string();
    let mut licenses = BTreeMap::new();
    for license in ["LICENSE", "LICENSE-MIT"] {
        let digest = kvalah_protocol::hash::sha256_reader(open(&root.join(license))?)?;
        require(
            digest
                == kvalah_protocol::hash::sha256(&git(
                    root,
                    &["cat-file", "blob", &format!("{source}:{license}")],
                )?),
            "packaged license differs from the candidate checkout",
        )?;
        licenses.insert(license, digest.to_string());
    }
    let package = root.join("rust/target/rust01-evidence/desktop-test-build.tar.gz");
    let package_sha256 = kvalah_protocol::hash::sha256_reader(open(&package)?)?.to_string();
    Ok(TestedBuild {
        source,
        name,
        arch,
        platform,
        profile: "release",
        sha256,
        licenses,
        package_sha256,
    })
}

fn text(arg: &OsStr) -> io::Result<&str> {
    arg.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a UTF-8 Native CI value",
        )
    })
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
    if let [flag, root, source, target] = args.as_slice()
        && flag == "--record-desktop-build"
    {
        let report = tested_build(Path::new(root), text(source)?, text(target)?)?;
        serde_json::to_writer(io::stdout().lock(), &report)?;
        println!();
        return Ok(());
    }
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
    let (commit, target, node, node_arch) =
        (text(commit)?, text(target)?, text(node)?, text(node_arch)?);
    let root = Path::new(root);
    let tree = checked_tree(root, commit)?;
    platform(
        &read_text(Path::new(platform_log), 4096)?,
        &read_text(Path::new(compiler_log), 64 * 1024)?,
        target,
        commit,
        &tree,
        node,
        node_arch,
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
            node,
            node_arch,
            cargo_lock_sha256: cargo_lock_sha256.to_string(),
        },
    )?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn release_images_must_match_the_native_target() -> io::Result<()> {
        let mut pe = [0; 80];
        pe[..2].copy_from_slice(b"MZ");
        pe[60..64].copy_from_slice(&64_u32.to_le_bytes());
        pe[64..70].copy_from_slice(b"PE\0\0\x64\x86");
        let mut elf = [0; 80];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[18] = 62;
        let mut mach = [0; 80];
        mach[..8].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01]);
        for (file, target, wrong_target) in [
            (pe, "x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"),
            (elf, "x86_64-unknown-linux-gnu", "aarch64-apple-darwin"),
            (mach, "aarch64-apple-darwin", "x86_64-pc-windows-msvc"),
        ] {
            verify_image(Cursor::new(file), target)?;
            assert!(verify_image(Cursor::new(file), wrong_target).is_err());
            assert!(verify_image(Cursor::new(&file[..40]), target).is_err());
        }
        pe[60..64].copy_from_slice(&0_u32.to_le_bytes());
        assert!(verify_image(Cursor::new(pe), "x86_64-pc-windows-msvc").is_err());
        Ok(())
    }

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
