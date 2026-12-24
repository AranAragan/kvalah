use kvalah_protocol::hash::sha256_file;
use serde::Serialize;
use std::{
    env,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

const SUFFIX: &str = "-mac-arm64";

#[derive(Serialize)]
struct Source<'a> {
    source: &'a str,
    tree: &'a str,
    cargo_lock_sha256: String,
}

struct Package<'a> {
    digest: &'a str,
    name: &'a str,
    stem: &'a str,
    extension: &'a str,
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn package_record(line: &str) -> io::Result<Package<'_>> {
    let (digest, name) = line
        .split_once("  ")
        .ok_or_else(|| invalid("invalid macOS package checksum record"))?;
    let (stem, extension) = name
        .rsplit_once('.')
        .ok_or_else(|| invalid("package extension is absent"))?;
    if !is_hex(digest, 64)
        || !matches!(extension, "zip" | "dmg")
        || !stem.strip_suffix(SUFFIX).is_some_and(|base| {
            !base.is_empty()
                && base.as_bytes()[0].is_ascii_alphanumeric()
                && base
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
    {
        return Err(invalid("invalid ARM64 package name or SHA-256"));
    }
    Ok(Package {
        digest,
        name,
        stem,
        extension,
    })
}

fn package_checksums(sums: &str) -> io::Result<[Package<'_>; 2]> {
    let mut lines = sums.lines();
    let first = package_record(lines.next().unwrap_or_default())?;
    let second = package_record(lines.next().unwrap_or_default())?;
    if lines.next().is_some() || first.stem != second.stem || first.extension == second.extension {
        return Err(invalid("expected one matching ARM64 ZIP and DMG"));
    }
    Ok([first, second])
}

fn digest_regular(path: &Path) -> io::Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(invalid("expected a nonempty regular artifact or lockfile"));
    }
    sha256_file(path).map(|digest| digest.to_string())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [release, sums, lock, source, tree] = args.as_slice() else {
        return Err(io::Error::other(
            "expected package directory, checksum file, Cargo.lock, checkout SHA and tree",
        ));
    };
    let (source, tree) = source
        .to_str()
        .zip(tree.to_str())
        .filter(|(source, tree)| is_hex(source, 40) && is_hex(tree, 40))
        .ok_or_else(|| invalid("invalid package checkout or tree SHA"))?;
    let sums = Path::new(sums);
    if !fs::symlink_metadata(sums)?.is_file() {
        return Err(invalid("invalid package checksum file"));
    }
    let mut manifest = String::new();
    File::open(sums)?.take(4097).read_to_string(&mut manifest)?;
    if manifest.len() > 4096 {
        return Err(invalid("package checksum file exceeds its bound"));
    }
    for package in package_checksums(&manifest)? {
        if digest_regular(&Path::new(release).join(package.name))? != package.digest {
            return Err(invalid(&format!(
                "package digest differs: {}",
                package.name
            )));
        }
    }
    let cargo_lock_sha256 = digest_regular(Path::new(lock))?;
    serde_json::to_writer(
        io::stdout().lock(),
        &Source {
            source,
            tree,
            cargo_lock_sha256,
        },
    )?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_one_matching_zip_dmg_pair() -> io::Result<()> {
        let zip = format!(
            "{}  kvalah-0.10.0-fusion.1.dev.8-mac-arm64.zip",
            "1".repeat(64)
        );
        let dmg = format!(
            "{}  kvalah-0.10.0-fusion.1.dev.8-mac-arm64.dmg",
            "e".repeat(64)
        );
        let both = format!("{zip}\n{dmg}\n");
        assert_eq!(package_checksums(&both)?.len(), 2);
        for changed in [
            format!("{zip}\n{zip}\n"),
            format!("{dmg}\n"),
            format!("{both}{dmg}\n"),
            both.replace("dev.8-mac-arm64.zip", "dev.7-mac-arm64.zip"),
            both.replace("-arm64.dmg", "-x64.dmg"),
            both.replace("  kvalah-", "  ../kvalah-"),
            both.replace("  kvalah-", "  subdir\\kvalah-"),
        ] {
            assert!(package_checksums(&changed).is_err());
        }
        Ok(())
    }
}
