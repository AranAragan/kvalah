use super::{invalid, package_policy::read, require};
use serde::Deserialize;
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

const DEADLINE: Duration = Duration::from_secs(90);
const DIAGNOSTIC_TAIL: u64 = 5000;

#[derive(Deserialize)]
struct SmokeResult {
    composer: bool,
    review: bool,
}

pub(super) fn verify_result(bytes: &[u8]) -> io::Result<()> {
    let result: SmokeResult = serde_json::from_slice(bytes)?;
    require(
        result.composer && result.review,
        "the shipped Desktop UI did not initialize",
    )
}

fn output_tail(path: &Path) -> io::Result<Vec<u8>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    require(
        metadata.is_file(),
        "unexpected LaunchServices diagnostic file",
    )?;
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(
        metadata.len().saturating_sub(DIAGNOSTIC_TAIL),
    ))?;
    let mut bytes = Vec::new();
    file.take(DIAGNOSTIC_TAIL).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn until_exit(mut command: Command, timeout: Duration) -> io::Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn()?;
    let failure = loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break io::Error::new(io::ErrorKind::TimedOut, "LaunchServices did not exit");
                }
                thread::sleep(remaining.min(Duration::from_millis(25)));
            }
            Err(error) => break error,
        }
    };
    let _ = child.kill();
    child.wait()?;
    Err(failure)
}

pub(super) fn launch(bundle: &Path, profile: &Path) -> io::Result<()> {
    require(cfg!(target_os = "macos"), "LaunchServices requires macOS")?;
    require(
        bundle.is_absolute()
            && bundle
                .file_name()
                .is_some_and(|name| name == "kvalah 4.app")
            && fs::symlink_metadata(bundle)?.is_dir()
            && profile.is_absolute(),
        "expected the renamed package and an absolute disposable profile",
    )?;
    fs::create_dir(profile)?;
    let native_stderr = profile.join("native-stderr.log");
    let open_stderr = profile.join("launchservices-stderr.log");
    let mut test_root = OsString::from("KVALAH_TEST_ROOT=");
    test_root.push(profile);
    let mut command = Command::new("/usr/bin/open");
    command
        .args(["-n", "-g", "-W", "--env"])
        .arg(test_root)
        .args(["--env", "KVALAH_SMOKE_TEST=1", "--stderr"])
        .arg(&native_stderr)
        .arg(bundle)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create_new(&open_stderr)?);
    let status = until_exit(command, DEADLINE);
    for log in [
        &native_stderr,
        &profile.join("smoke-error.txt"),
        &open_stderr,
    ] {
        match output_tail(log) {
            Ok(bytes) => io::stderr().lock().write_all(&bytes)?,
            Err(error) => eprintln!("Could not read a LaunchServices diagnostic: {error}"),
        }
    }
    let status = status?;
    if !status.success() {
        return Err(invalid(format!("LaunchServices exited with {status}")));
    }
    let result = read(&profile.join("smoke-result.json"), 1 << 20)?;
    verify_result(&result)?;
    println!("LaunchServices and Desktop smoke passed from the extracted ZIP");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_requires_both_renderer_observations() {
        assert!(verify_result(br#"{"composer":true,"review":true,"title":"Kvalah"}"#).is_ok());
        for broken in [
            br#"{"composer":true}"#.as_slice(),
            br#"{"composer":true,"review":false}"#,
            br#"{"composer":true,"review":"true"}"#,
            br#"{"composer":false,"composer":true,"review":true}"#,
        ] {
            assert!(verify_result(broken).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn process_status_and_deadline_are_distinct() {
        let mut refusal = Command::new("/bin/sh");
        refusal.args(["-c", "exit 7"]);
        assert_eq!(until_exit(refusal, DEADLINE).unwrap().code(), Some(7));
        let mut blocked = Command::new("/bin/sh");
        blocked.args(["-c", "exec /bin/sleep 30"]);
        let error = until_exit(blocked, Duration::from_millis(50)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
