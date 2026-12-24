use super::{invalid, package_policy::read, package_smoke, require};
use serde::Deserialize;
use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Deserialize)]
struct HelperResult {
    ok: bool,
    version: String,
}

fn version_syntax(version: &str) -> bool {
    let (core, suffix) = version
        .split_once('-')
        .map_or((version, None), |(core, suffix)| (core, Some(suffix)));
    let parts: Vec<_> = core.split('.').collect();
    version.len() <= 100
        && parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        && suffix.is_none_or(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_'))
        })
}

fn inspect(root: &Path, version: &str, helper_status: &OsStr) -> io::Result<PathBuf> {
    require(
        version_syntax(version),
        "invalid expected macOS update version",
    )?;
    let apps = root.join("Applications");
    let app = apps.join("kvalah.app");
    let profile = root.join("profile");
    let updates = profile.join("updates");
    for directory in [root, &apps, &app, &profile, &updates] {
        require(
            fs::symlink_metadata(directory)?.is_dir(),
            "invalid disposable macOS update directory",
        )?;
    }
    let log = read(&updates.join("install.log"), 4 << 20)?;
    let log = std::str::from_utf8(&log).map_err(io::Error::other)?;
    print!("{log}");
    require(
        helper_status == "0",
        "the macOS update helper did not exit successfully",
    )?;
    let result: HelperResult =
        serde_json::from_slice(&read(&updates.join("result.json"), 64 << 10)?)?;
    require(
        result.ok && result.version == version,
        "the macOS update helper did not accept the expected version",
    )?;
    let done = format!("update to {version} done");
    require(
        log.lines()
            .filter_map(|line| line.split_once("] "))
            .filter(|(_, message)| *message == done)
            .count()
            == 1,
        "missing or ambiguous macOS update terminal event",
    )?;
    package_smoke::verify_result(&read(&profile.join("smoke-result.json"), 1 << 20)?)?;
    let marker = read(&updates.join(format!("launched-{version}")), 64)?;
    let marker = std::str::from_utf8(&marker).map_err(io::Error::other)?;
    require(
        marker.parse::<u64>().is_ok_and(|millis| millis > 0),
        "invalid launch marker for the updated macOS application",
    )?;
    match fs::symlink_metadata(app.join("Contents/old-marker")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
        Ok(_) => return Err(invalid("the old macOS application is still installed")),
    }
    let files = fs::read_dir(&apps)?.collect::<io::Result<Vec<_>>>()?;
    require(
        files.len() == 1 && files[0].file_name() == "kvalah.app",
        "an unexpected application, staging directory or backup remains",
    )?;
    Ok(app)
}

pub(super) fn check(root: &Path, version: &str, helper_status: &OsStr) -> io::Result<()> {
    require(
        cfg!(target_os = "macos") && root.is_absolute(),
        "macOS self-update verification requires an absolute native test directory",
    )?;
    let app = inspect(root, version, helper_status)?;
    let signature = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app)
        .status()?;
    require(
        signature.success(),
        "updated macOS bundle signature check failed",
    )?;
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        arch => arch,
    };
    println!("✔ macOS self-update smoke test passed ({arch}, {version})");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_needs_a_terminal_observation_and_clean_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let app = root.join("Applications/kvalah.app");
        let profile = root.join("profile");
        let updates = profile.join("updates");
        fs::create_dir_all(app.join("Contents")).unwrap();
        fs::create_dir_all(&updates).unwrap();
        fs::write(
            profile.join("smoke-result.json"),
            r#"{"composer":true,"review":true}"#,
        )
        .unwrap();
        fs::write(
            updates.join("result.json"),
            r#"{"ok":true,"version":"1.2.3-test.4"}"#,
        )
        .unwrap();
        let done = b"2026-12-24T01:09:15 [95] update to 1.2.3-test.4 done\n";
        let log = updates.join("install.log");
        fs::write(&log, done).unwrap();
        let marker = updates.join("launched-1.2.3-test.4");
        let status = OsStr::new("0");
        assert!(inspect(root, "1.2.3-test.4", status).is_err());
        fs::write(&marker, b"1798074555234").unwrap();
        assert_eq!(inspect(root, "1.2.3-test.4", status).unwrap(), app);
        assert!(inspect(root, "1.2.3-test.4", OsStr::new("signal")).is_err());
        assert!(inspect(root, "1.2.4", status).is_err());
        assert!(inspect(root, "../1.2.3-test.4", status).is_err());
        fs::write(&log, [done.as_slice(), done].concat()).unwrap();
        assert!(inspect(root, "1.2.3-test.4", status).is_err());
        fs::write(&log, done).unwrap();
        fs::write(app.join("Contents/old-marker"), b"old").unwrap();
        assert!(inspect(root, "1.2.3-test.4", status).is_err());
        fs::remove_file(app.join("Contents/old-marker")).unwrap();
        fs::create_dir(root.join("Applications/.kvalah-backup")).unwrap();
        assert!(inspect(root, "1.2.3-test.4", status).is_err());
    }
}
