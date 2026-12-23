//! Select development checks from a Git comparison without changing the acceptance roster.

use super::{Subject, hex_id};
use kvalah_memory_lab::ci_topology::MAC_JOBS;
use serde::Serialize;
use std::{collections::BTreeSet, ffi::OsString, io, path::Path, process::Command};

#[derive(Serialize)]
pub(super) struct Plan {
    verdict: &'static str,
    basis: &'static str,
    base: Option<String>,
    changed_paths_count: Option<usize>,
    mac_checks: &'static str,
    suggested_mac_jobs: BTreeSet<&'static str>,
}

fn all_mac_checks() -> BTreeSet<&'static str> {
    MAC_JOBS.iter().map(|job| job.job).collect()
}

fn by_paths(paths: &[&str]) -> Option<BTreeSet<&'static str>> {
    let mut selected = BTreeSet::new();
    for path in paths {
        if path.contains(['\\', ':'])
            || path.chars().any(char::is_control)
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            return None;
        }
        if path.starts_with("docs/") && path.ends_with(".md") {
            continue;
        }
        match *path {
            "scripts/build-macos.mjs"
            | "scripts/mac-update-smoke.mjs"
            | "scripts/verify-mac-packages.sh"
            | "scripts/verify-mac-archive.py"
            | "test/mac-updater.test.mjs"
            | "test/test_mac_archive.py" => {
                selected.insert("mac-update");
                selected.insert("verify");
            }
            _ => return None,
        }
    }
    Some(selected)
}

fn git(repository: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            "Git could not verify the local development comparison",
        ));
    }
    Ok(output.stdout)
}

pub(super) fn plan(
    subject: &Subject,
    comparison: Option<&(OsString, OsString)>,
) -> io::Result<Plan> {
    let all = |basis, base, changed_paths_count| Plan {
        verdict: "diagnostic",
        basis,
        base,
        changed_paths_count,
        mac_checks: "affected checks",
        suggested_mac_jobs: all_mac_checks(),
    };
    let Some((repository, base)) = comparison else {
        return Ok(all("no_git_comparison", None, None));
    };
    let base = base
        .to_str()
        .filter(|base| hex_id(base, 40))
        .ok_or_else(|| {
            io::Error::other("development comparison requires an exact base commit SHA")
        })?;
    let repository = Path::new(repository);
    let resolved = git(
        repository,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{}^{{tree}}", subject.commit),
        ],
    )?;
    if std::str::from_utf8(&resolved).ok().map(str::trim) != Some(subject.tree.as_str()) {
        return Err(io::Error::other(
            "development comparison candidate tree differs",
        ));
    }
    let origin = git(repository, &["remote", "get-url", "origin"])?;
    if !matches!(
        std::str::from_utf8(&origin).ok().map(str::trim),
        Some(
            "https://github.com/AranAragan/kvalah"
                | "https://github.com/AranAragan/kvalah.git"
                | "git@github.com:AranAragan/kvalah.git"
        )
    ) {
        return Ok(all("unrecognized_origin", Some(base.to_owned()), None));
    }
    if git(
        repository,
        &["merge-base", "--is-ancestor", base, &subject.commit],
    )
    .is_err()
    {
        return Ok(all("no_verified_ancestry", Some(base.to_owned()), None));
    }
    let raw = git(
        repository,
        &[
            "diff",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--name-only",
            "-z",
            base,
            &subject.commit,
            "--",
        ],
    )?;
    let Some(diff) = std::str::from_utf8(&raw).ok() else {
        return Ok(all("ambiguous_changed_paths", Some(base.to_owned()), None));
    };
    let paths: Vec<_> = diff.split_terminator('\0').collect();
    let Some(mac_checks) = by_paths(&paths) else {
        return Ok(all(
            "shared_or_unclassified_changes",
            Some(base.to_owned()),
            Some(paths.len()),
        ));
    };
    Ok(Plan {
        verdict: "diagnostic",
        basis: if mac_checks.is_empty() {
            "no_identified_mac_code_changes"
        } else {
            "mac_packaging_files_changed"
        },
        base: Some(base.to_owned()),
        changed_paths_count: Some(paths.len()),
        mac_checks: "affected checks",
        suggested_mac_jobs: mac_checks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_only_unambiguous_development_comparisons() {
        assert_eq!(all_mac_checks().len(), 6);
        assert_eq!(
            by_paths(&["docs/compute/fusion/RUST_PHYSICAL_LAB.md"]),
            Some(BTreeSet::new())
        );
        assert_eq!(
            by_paths(&[
                "scripts/mac-update-smoke.mjs",
                "docs/README.md",
                "test/mac-updater.test.mjs"
            ]),
            Some(BTreeSet::from(["mac-update", "verify"])),
        );
        for paths in [
            &["scripts/mac-update-smoke.mjs", "rust/Cargo.lock"][..],
            &[".github/workflows/ci.yml"][..],
            &["docs/../source.md"][..],
            &["docs//source.md"][..],
            &["rust/apps/kvalah-desktop/src/main.rs"][..],
        ] {
            assert!(by_paths(paths).is_none());
        }
    }
}
