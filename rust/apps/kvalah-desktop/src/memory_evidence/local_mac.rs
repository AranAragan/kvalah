//! Native planning and bounded inspection of the already enrolled lab Mac.
mod development;
pub(crate) mod review;

use super::read_member;
use kvalah_memory_lab::{
    ci_evidence::{collection::roster, required_steps},
    ci_topology::MAC_JOBS,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::BTreeMap, ffi::OsString, io, path::Path};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Subject {
    repository: String,
    pr: u64,
    commit: String,
    tree: String,
    cargo_lock_sha256: String,
}

fn hex_id(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Subject {
    fn validate(&self) -> io::Result<()> {
        if self.repository != "AranAragan/kvalah"
            || self.pr != 37
            || !hex_id(&self.commit, 40)
            || !hex_id(&self.tree, 40)
            || !hex_id(&self.cargo_lock_sha256, 64)
        {
            return Err(io::Error::other("Mac CI candidate scope differs"));
        }
        Ok(())
    }
}

fn rows(raw: &[u8]) -> io::Result<BTreeMap<&str, &str>> {
    let mut fields = BTreeMap::new();
    for row in std::str::from_utf8(raw).map_err(io::Error::other)?.lines() {
        let (key, value) = row
            .split_once('=')
            .ok_or_else(|| io::Error::other("missing field in MacLab observation"))?;
        if !key
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || value.chars().any(char::is_control)
            || fields.insert(key, value).is_some()
        {
            return Err(io::Error::other(
                "invalid or duplicate MacLab observation field",
            ));
        }
    }
    Ok(fields)
}

fn qualified_architecture(fields: &BTreeMap<&str, &str>) -> bool {
    fields.get("architecture") == Some(&"arm64")
        && fields.get("process_architecture") == Some(&"arm64")
        && fields
            .get("rosetta")
            .is_some_and(|status| *status == "0" || status.starts_with("unavailable_exit_"))
}

pub(crate) fn plan(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (input, comparison) = match [args.next(), args.next(), args.next(), args.next()] {
        [Some(input), None, None, None] => (input, None),
        [Some(input), Some(repository), Some(base), None] => (input, Some((repository, base))),
        _ => {
            return Err(io::Error::other(
                "expected a Mac CI candidate description and optional Git checkout and base SHA",
            ));
        }
    };
    let subject: Subject = serde_json::from_slice(&read_member(Path::new(&input), 8192)?)?;
    subject.validate()?;
    let development = development::plan(&subject, comparison.as_ref())?;
    let mac: Vec<_> = MAC_JOBS
        .iter()
        .map(|job| {
            Ok(json!({
                "id":job.job,"workflow":job.workflow,"hosted_job":job.name,
                "hosted_runner_image":job.runner,"hosted_queue":job.queue,
                "required_step_labels":required_steps(job.workflow, job.name)?,
                "candidate_executor":"local_darwin_arm64","status":"not_run",
            }))
        })
        .collect::<io::Result<_>>()?;
    serde_json::to_writer_pretty(
        io::stdout().lock(),
        &json!({
            "contract":"kvalah-ci-origins/1","repository":subject.repository,"pr":subject.pr,
            "commit":subject.commit,"tree":subject.tree,"cargo_lock_sha256":subject.cargo_lock_sha256,
            "development":development,
            "qualification":{"executor":"local_darwin_arm64","mac_checks":mac,"hosted_credit":0},
            "pre_merge":{"executor":"github_hosted","required_logical_checks":roster().len()},
            "full_campaign_permission":false,
        }),
    )?;
    println!();
    Ok(())
}

#[cfg(windows)]
pub(crate) use inspect::cli as inspect;

#[cfg(windows)]
mod inspect {
    use super::*;
    use kvalah_platform::OwnedProcess;
    use kvalah_protocol::hash::sha256;
    use kvalah_storage::Directory;
    use std::{
        fs,
        io::{Read, Write},
        path::{Path, PathBuf},
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    const PROBE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../scripts/lab/mac-ci-inspect.sh",
    ));
    const LOG_LIMIT: u64 = 32 * 1024;
    const OBSERVATION: Duration = Duration::from_secs(24);

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Connection {
        target: String,
        #[serde(default)]
        hostname: String,
        #[serde(default)]
        host_key_alias: String,
        workspace: String,
        rust_bin: String,
        node_bin: String,
        python: String,
    }

    fn atom(value: &str, punctuation: &[u8]) -> bool {
        !value.is_empty()
            && value
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || punctuation.contains(&byte))
    }

    fn quoted_path(value: &str) -> io::Result<String> {
        if !(value.starts_with('/') || value.starts_with("~/"))
            || value.len() > 512
            || value.chars().any(char::is_control)
        {
            return Err(io::Error::other("invalid fixed MacLab path"));
        }
        Ok(format!("'{}'", value.replace('\'', "'\"'\"'")))
    }

    impl Connection {
        fn command(&self) -> io::Result<Command> {
            if !self.target.split_once('@').map_or_else(
                || atom(&self.target, b"._-"),
                |(user, host)| atom(user, b"._-") && atom(host, b"._-"),
            ) || [&self.hostname, &self.host_key_alias]
                .into_iter()
                .any(|value| !value.is_empty() && !atom(value, b".-:"))
            {
                return Err(io::Error::other("invalid enrolled Mac SSH settings"));
            }
            let root = std::env::var_os("SystemRoot")
                .ok_or_else(|| io::Error::other("system OpenSSH is unavailable"))?;
            let ssh = PathBuf::from(root).join("System32/OpenSSH/ssh.exe");
            if !ssh.is_absolute() || !ssh.symlink_metadata()?.is_file() {
                return Err(io::Error::other("system OpenSSH is unavailable"));
            }
            let paths = [
                &self.workspace,
                &self.rust_bin,
                &self.node_bin,
                &self.python,
            ]
            .into_iter()
            .map(|value| quoted_path(value))
            .collect::<io::Result<Vec<_>>>()?;
            let mut command = Command::new(ssh);
            command.args([
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "IPQoS=none",
                "-o",
                "ConnectTimeout=8",
                "-o",
                "ServerAliveInterval=5",
                "-o",
                "ServerAliveCountMax=2",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "RequestTTY=no",
                "-o",
                "UpdateHostKeys=no",
            ]);
            for (key, value) in [
                ("HostName", &self.hostname),
                ("HostKeyAlias", &self.host_key_alias),
            ] {
                if !value.is_empty() {
                    command.arg("-o").arg(format!("{key}={value}"));
                }
            }
            command
                .arg(&self.target)
                .arg(format!("/bin/bash -s -- {}", paths.join(" ")));
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            Ok(command)
        }
    }

    fn read_pipe(pipe: impl Read) -> io::Result<Vec<u8>> {
        let mut raw = Vec::new();
        pipe.take(LOG_LIMIT + 1).read_to_end(&mut raw)?;
        if raw.len() as u64 > LOG_LIMIT {
            return Err(io::Error::other("MacLab Inspect log exceeds its limit"));
        }
        Ok(raw)
    }

    fn phase(exit: Option<i32>, expired: bool, raw: &[u8]) -> &'static str {
        let error = String::from_utf8_lossy(raw).to_lowercase();
        if expired {
            "local_observation_deadline"
        } else if exit == Some(0) {
            "remote_completed"
        } else if exit == Some(255) {
            if error.contains("host key verification failed") {
                "host_key"
            } else if error.contains("permission denied") {
                "authentication"
            } else if error.contains("connect to host") && error.contains("timed out") {
                "connect_timeout"
            } else {
                "ssh_transport_unconfirmed"
            }
        } else {
            "remote_read_only_probe"
        }
    }

    fn now_ms() -> io::Result<u64> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        u64::try_from(now.as_millis()).map_err(io::Error::other)
    }

    pub(crate) fn cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
        let [Some(settings), Some(output), None] = [args.next(), args.next(), args.next()] else {
            return Err(io::Error::other(
                "expected a private MacLab connection file and fresh output directory",
            ));
        };
        let config = read_member(Path::new(&settings), 8192)?;
        let connection: Connection = serde_json::from_slice(&config)?;
        let command = connection.command()?;
        let probe = PROBE.replace("\r\n", "\n");
        fs::create_dir(&output)?;
        let directory = Directory::open(Path::new(&output)).map_err(io::Error::other)?;
        directory
            .create(
                "REQUEST.json",
                &serde_json::to_vec_pretty(&json!({
                    "origin":"local_mac","action":"read_only_inspect","issued_ms":now_ms()?,
                    "config_sha256":sha256(&config).to_string(),
                    "probe_sha256":sha256(probe.as_bytes()).to_string(),
                }))?,
            )
            .map_err(io::Error::other)?;
        let started = Instant::now();
        let mut child = OwnedProcess::spawn(command)?;
        let (mut stdin, stdout, stderr) = child.take_pipes()?;
        let writer = thread::spawn(move || stdin.write_all(probe.as_bytes()));
        let out = thread::spawn(move || read_pipe(stdout));
        let err = thread::spawn(move || read_pipe(stderr));
        let (status, expired) = loop {
            if let Some(exit) = child.try_wait()? {
                child.drain_after_exit(Duration::from_secs(3))?;
                break (exit, false);
            }
            if started.elapsed() >= OBSERVATION {
                let exit = child
                    .terminate()?
                    .ok_or_else(|| io::Error::other("SSH Job outcome remains unknown"))?;
                break (exit, true);
            }
            thread::sleep(Duration::from_millis(30));
        };
        let written = writer
            .join()
            .map_err(|_| io::Error::other("MacLab probe writer panicked"))?;
        let raw = out
            .join()
            .map_err(|_| io::Error::other("MacLab stdout reader panicked"))??;
        let error = err
            .join()
            .map_err(|_| io::Error::other("MacLab stderr reader panicked"))??;
        directory
            .create("stdout.log", &raw)
            .map_err(io::Error::other)?;
        directory
            .create("stderr.log", &error)
            .map_err(io::Error::other)?;
        let exit = status.code();
        let phase = phase(exit, expired, &error);
        let observed = if phase == "remote_completed" {
            written?;
            Some(rows(&raw)?)
        } else {
            None
        };
        let native_arm64 = observed.as_ref().is_some_and(qualified_architecture);
        let original_checkout_verified = observed.as_ref().is_some_and(|fields| {
            ["original_head", "original_tree"]
                .into_iter()
                .all(|key| fields.get(key).is_some_and(|digest| hex_id(digest, 40)))
                && fields
                    .get("tracked_diff_sha256")
                    .is_some_and(|digest| hex_id(digest, 64))
        });
        let report = json!({
            "origin":"local_mac","action":"read_only_inspect","observed_ms":now_ms()?,
            "elapsed_ms":started.elapsed().as_millis(),"exit":exit,"phase":phase,
            "local_ssh_job_empty":true,"native_arm64_verified":native_arm64,
            "original_checkout_verified":original_checkout_verified,
            "workspace_observation":observed,"physical_ci_checks_executed":0,"hosted_credit":0,
            "stdout_sha256":sha256(&raw).to_string(),"stderr_sha256":sha256(&error).to_string(),
        });
        directory
            .create("OBSERVATION.json", &serde_json::to_vec_pretty(&report)?)
            .map_err(io::Error::other)?;
        serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
        println!();
        if native_arm64 && original_checkout_verified {
            Ok(())
        } else {
            Err(io::Error::other(
                "native MacLab checkout inspection was not confirmed",
            ))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn rejects_rosetta_and_duplicate_identity_fields() -> io::Result<()> {
            let raw = b"architecture=arm64\nprocess_architecture=arm64\nrosetta=0\n";
            assert!(qualified_architecture(&rows(raw)?));
            assert!(!qualified_architecture(&rows(
                b"architecture=arm64\nprocess_architecture=i386\nrosetta=1\n"
            )?));
            assert!(rows(&[raw.as_slice(), b"architecture=x86_64\n"].concat()).is_err());
            assert!(quoted_path("~/ lab\n--flag").is_err());
            assert_eq!(
                quoted_path("~/ lab's checkout")?,
                "'~/ lab'\"'\"'s checkout'"
            );
            assert_eq!(
                phase(
                    Some(255),
                    false,
                    b"ssh: connect to host lab port 22: Connection timed out"
                ),
                "connect_timeout"
            );
            assert_eq!(
                phase(Some(255), false, b"Permission denied (publickey)."),
                "authentication"
            );
            assert_eq!(
                phase(Some(1), false, b"remote command timed out"),
                "remote_read_only_probe"
            );
            Ok(())
        }
    }
}
