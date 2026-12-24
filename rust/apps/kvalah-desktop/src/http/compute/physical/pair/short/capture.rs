//! Durable raw output for a single native campaign invocation.
use super::receipt::Binding;
use crate::memory_evidence::{CAPTURE_DIAGNOSTICS_PREFIX, phone_launch};
use kvalah_memory_lab::short_pages::Role;
use kvalah_protocol::hash::sha256;
use kvalah_storage::Directory;
use serde_json::{Value, json};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    process::{Command, Stdio},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// Optional caller pins for the existing native short capture entry point.
pub(in super::super) struct LaunchPins<'a> {
    desktop: &'a str,
    recipe: &'a str,
    route: &'a str,
}

pub(in super::super) enum ShortCapture<'a> {
    Local,
    Pinned(LaunchPins<'a>),
    StopBeforeOwner,
}

fn pin(value: &OsStr) -> io::Result<&str> {
    value
        .to_str()
        .filter(|text| {
            text.len() == 64 && text.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "short capture requires lower-case SHA-256 pins",
            )
        })
}

impl<'a> ShortCapture<'a> {
    pub(in super::super) fn parse(mode: &OsStr, args: &'a [OsString]) -> io::Result<Option<Self>> {
        if mode != "--memory-short-run" && mode != "--memory-short-owned" {
            return Ok(None);
        }
        match args {
            [] => Ok(None),
            [capture] if capture == "--native-capture" => Ok(Some(Self::Local)),
            [capture, phase] if capture == "--native-capture" && phase == "--stop-before-owner" => {
                Ok(Some(Self::StopBeforeOwner))
            }
            [capture, desktop, recipe, route]
                if capture == "--native-capture" && mode == "--memory-short-run" =>
            {
                Ok(Some(Self::Pinned(LaunchPins {
                    desktop: pin(desktop)?,
                    recipe: pin(recipe)?,
                    route: pin(route)?,
                })))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected --native-capture, optionally followed by the three pins or the before-owner Stop probe",
            )),
        }
    }
}

impl LaunchPins<'_> {
    pub(in super::super) fn verify(
        &self,
        desktop: &str,
        recipe: &str,
        route: Option<&str>,
    ) -> io::Result<()> {
        if (self.desktop, self.recipe, Some(self.route)) != (desktop, recipe, route) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "short capture desktop, recipe or route pin differs",
            ));
        }
        Ok(())
    }
}

const FRAMES: &str = "NATIVE-FRAMES.ndjson";
const DIAGNOSTICS: &str = "NATIVE-DIAGNOSTICS.log";
const CUDA_LAUNCHER: &str = "CUDA-LAUNCHER-DIAGNOSTICS.log";

pub(in super::super) fn record_cuda_launcher(dir: &Directory, bytes: &[u8]) -> io::Result<()> {
    dir.create(CUDA_LAUNCHER, bytes).map_err(io::Error::other)
}

pub(super) fn record_peer_wire(
    dir: &Directory,
    role: Role,
    receiver_certificate: &[u8],
    transcript: &[Value],
) -> io::Result<()> {
    let mut wire = Vec::new();
    let mut observations = Vec::new();
    for event in transcript {
        let output =
            if event.get("paired").is_some() || matches!(event["op"].as_str(), Some("G" | "X")) {
                &mut wire
            } else if [
                "appcontainer_launch",
                "fragment_receiver_ready",
                "fragment_read",
                "appcontainer_terminal",
            ]
            .iter()
            .any(|field| event.get(field).is_some())
            {
                &mut observations
            } else {
                continue;
            };
        serde_json::to_writer(&mut *output, event)?;
        output.push(b'\n');
    }
    dir.create(
        &format!("{}-receiver.der", role.name()),
        receiver_certificate,
    )
    .map_err(io::Error::other)?;
    dir.create(
        &format!("{}-receiver-observations.ndjson", role.name()),
        &observations,
    )
    .map_err(io::Error::other)?;
    dir.create(&format!("{}.ndjson", role.name()), &wire)
        .map_err(io::Error::other)
}

const CAPTURE_LIMIT: u64 = 8 * 1024 * 1024;

pub(in super::super) fn directory_name(generation: &str) -> String {
    format!("mt013-capture-{generation}")
}

pub(in super::super) fn record_compute_release(
    profile: &Directory,
    generation: &str,
    authority_generation: u64,
) -> io::Result<()> {
    let at = kvalah_platform::appcontainer::monotonic_ns()?;
    let capture = profile
        .child(&directory_name(generation), false)
        .map_err(io::Error::other)?;
    let launch = capture
        .read("LAUNCH-REQUEST.json", 8192)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("compute release launch request is missing"))?;
    let bytes = serde_json::to_vec(&json!({
        "schema":1,"generation":generation,"request_sha256":sha256(&launch).to_string(),
        "root_pid":std::process::id(),"owner_generation":authority_generation,
        "qpc_ns":at.to_string(),
    }))?;
    capture
        .create(
            crate::memory_evidence::qualification_traffic::COMPUTE_RELEASE,
            &bytes,
        )
        .map_err(io::Error::other)
}

pub(in super::super) struct CampaignCapture {
    dir: Directory,
    frames: File,
    diagnostics: File,
    started: Instant,
    generation: String,
    request_sha256: String,
}

pub(in super::super) type OwnerStage = (
    &'static str,
    u32,
    Option<u64>,
    Option<bool>,
    io::Result<u64>,
);

impl CampaignCapture {
    pub(in super::super) fn begin(
        profile: &Directory,
        binding: &Binding,
        phone: Option<&phone_launch::Sources>,
    ) -> io::Result<Self> {
        let name = directory_name(&binding.generation);
        let started = Instant::now();
        let requested_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        // A single invocation can claim this generation. An existing directory
        // stays available to read and reconcile after loss of the caller's ACK.
        profile.create_directory(&name).map_err(io::Error::other)?;
        let dir = profile.child(&name, false).map_err(io::Error::other)?;
        let frames = dir.create_stream(FRAMES).map_err(io::Error::other)?;
        let diagnostics = dir.create_stream(DIAGNOSTICS).map_err(io::Error::other)?;
        if let Some(phone) = phone {
            dir.create(phone_launch::ISSUED, &phone.issued)
                .map_err(io::Error::other)?;
            dir.create(phone_launch::LISTENER, &phone.listener)
                .map_err(io::Error::other)?;
        }
        let request = serde_json::to_vec(&json!({
            "schema":1,
            "event":"protected_launch_requested",
            "requested_unix_ms":requested_at.as_millis(),
            "boot_ms":kvalah_platform::kernel_uptime_ms(),
            "supervisor_pid":std::process::id(),
            "binding": binding,
        }))?;
        dir.create("LAUNCH-REQUEST.json", &request)
            .map_err(io::Error::other)?;
        Ok(Self {
            dir,
            frames,
            diagnostics,
            started,
            generation: binding.generation.clone(),
            request_sha256: sha256(&request).to_string(),
        })
    }

    pub(in super::super) fn attach(&self, owned: &mut Command) -> io::Result<()> {
        owned
            .stdin(Stdio::null())
            .stdout(self.frames.try_clone()?)
            .stderr(self.diagnostics.try_clone()?);
        Ok(())
    }

    fn diagnostics_prefix(&self) -> io::Result<Option<serde_json::Value>> {
        self.diagnostics.sync_all()?;
        let raw = self
            .dir
            .read(DIAGNOSTICS, CAPTURE_LIMIT)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "campaign diagnostics missing")
            })?;
        let Some(last_line) = raw.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(None);
        };
        let prefix = &raw[..=last_line];
        self.dir
            .create(CAPTURE_DIAGNOSTICS_PREFIX, prefix)
            .map_err(io::Error::other)?;
        Ok(Some(
            json!({"bytes":prefix.len(),"sha256":sha256(prefix).to_string()}),
        ))
    }

    pub(in super::super) fn record_prelaunch_refusal(
        self,
        stage: &'static str,
        error: &io::Error,
    ) -> io::Result<()> {
        self.dir
            .create(
                "PRELAUNCH-REFUSAL.json",
                &serde_json::to_vec(&json!({
                    "schema":1,"generation":self.generation,"failure_stage":stage,
                    "error_kind":format!("{:?}",error.kind()),"reason":error.to_string(),
                    "scoring_supervisor_started":false,"cuda_dispatched":false,
                    "boot_ms":kvalah_platform::kernel_uptime_ms(),
                }))?,
            )
            .map_err(io::Error::other)
    }

    pub(in super::super) fn record_owner_stages(
        &self,
        stages: impl IntoIterator<Item = OwnerStage>,
    ) {
        for (stage, pid, generation, exit, at) in stages {
            if let Err(error) =
                at.and_then(|at| self.record_owner_stage(stage, pid, generation, exit, at))
            {
                eprintln!("protected owner stage capture failed ({stage}): {error}");
            }
        }
    }

    fn record_owner_stage(
        &self,
        stage: &'static str,
        root_pid: u32,
        owner_generation: Option<u64>,
        exit_success: Option<bool>,
        at: u64,
    ) -> io::Result<()> {
        self.dir.create(&format!("owner-{stage}.json"), &serde_json::to_vec(&json!({
            "schema":1,"stage":stage,"root_pid":root_pid,"generation":self.generation,
            "request_sha256":self.request_sha256,
            "owner_generation":owner_generation,"exit_success":exit_success,"qpc_ns":at.to_string(),
        }))?).map_err(io::Error::other)
    }

    pub(in super::super) fn record_traffic_idle(&self, authority: &Directory) -> io::Result<()> {
        crate::ownership::memory_idle_observation(authority, |owner_generation| {
            let at = kvalah_platform::appcontainer::monotonic_ns()?;
            let bytes = serde_json::to_vec(&json!({
                "schema":1,"generation":self.generation,"request_sha256":self.request_sha256,
                "supervisor_pid":std::process::id(),"owner_generation":owner_generation,
                "qpc_ns":at.to_string(),
            }))?;
            self.dir
                .create(
                    crate::memory_evidence::qualification_traffic::IDLE_MEMBER,
                    &bytes,
                )
                .map_err(io::Error::other)
        })?
        .ok_or_else(|| io::Error::other("traffic completion has no idle authority observation"))
    }

    pub(in super::super) fn record_supervisor(&self, outcome: &io::Result<bool>) -> io::Result<()> {
        let observation = match outcome {
            Ok(success) => {
                self.frames.sync_all()?;
                self.diagnostics.sync_all()?;
                let digest = |name| -> io::Result<_> {
                    let bytes = self
                        .dir
                        .read(name, CAPTURE_LIMIT)
                        .map_err(io::Error::other)?
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "campaign capture missing")
                        })?;
                    Ok(json!({"bytes":bytes.len(),"sha256":sha256(&bytes).to_string()}))
                };
                let launcher = self
                    .dir
                    .read(CUDA_LAUNCHER, 32768)
                    .map_err(io::Error::other)?;
                let predictions = self
                    .dir
                    .read(crate::memory_evidence::CAMPAIGN_PREDICTIONS, 65_536)
                    .map_err(io::Error::other)?;
                json!({
                    "job_empty": true,
                    "success": success,
                    "signed_frames": digest(FRAMES)?,
                    "diagnostics": digest(DIAGNOSTICS)?,
                    "cuda_launcher": launcher.as_deref().map(|raw| {
                        json!({"bytes":raw.len(),"sha256":sha256(raw).to_string()})
                    }),
                    "cuda_predictions": predictions.as_deref().map(|raw| {
                        json!({"bytes":raw.len(),"sha256":sha256(raw).to_string()})
                    }),
                })
            }
            Err(error) => {
                let (prefix, prefix_error) = match self.diagnostics_prefix() {
                    Ok(prefix) => (prefix, None),
                    Err(error) => (None, Some(format!("{:?}", error.kind()))),
                };
                json!({
                    "job_empty": null, "success": null,
                    "error_kind": format!("{:?}", error.kind()),
                    "os_error": error.raw_os_error(),
                    "diagnostics_prefix": prefix,
                    "diagnostics_prefix_error": prefix_error,
                })
            }
        };
        let record = serde_json::to_vec(&json!({
            "schema":1,
            "event":"protected_supervisor_observation",
            "generation":self.generation,
            "request_sha256":self.request_sha256,
            "since_request_ns":self.started.elapsed().as_nanos().to_string(),
            "boot_ms":kvalah_platform::kernel_uptime_ms(),
            "observation":observation,
        }))?;
        self.dir
            .create("SUPERVISOR.json", &record)
            .map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn pinned_capture_requires_every_pin_and_the_outer_short_command() -> io::Result<()> {
        let sha = "a".repeat(64);
        let another = "b".repeat(64);
        let args = [
            OsString::from("--native-capture"),
            OsString::from(&sha),
            OsString::from(&sha),
            OsString::from(&sha),
        ];
        let parse = |mode| ShortCapture::parse(OsStr::new(mode), &args);
        let Some(ShortCapture::Pinned(pins)) = parse("--memory-short-run")? else {
            panic!("expected pinned short capture");
        };
        assert!(parse("--memory-short-owned").is_err());
        assert!(parse("--memory-campaign-run")?.is_none());
        assert!(ShortCapture::parse(OsStr::new("--memory-short-run"), &args[..3]).is_err());
        assert!(pins.verify(&another, &sha, Some(&sha)).is_err());
        assert!(pins.verify(&sha, &another, Some(&sha)).is_err());
        assert!(pins.verify(&sha, &sha, Some(&another)).is_err());
        assert!(pins.verify(&sha, &sha, None).is_err());
        pins.verify(&sha, &sha, Some(&sha))
    }

    #[test]
    fn completed_receiver_wire_can_be_recovered_before_page_assembly() -> io::Result<()> {
        let path = tempfile::tempdir()?;
        let transfer = Directory::open(path.path()).map_err(io::Error::other)?;
        let paired = json!({"paired":true, "session":"fixture"});
        let read = json!({"op":"G", "receipt":"signed-read-bytes"});
        let terminal = json!({"op":"X", "receipt":"signed-terminal-bytes"});
        let launch = json!({"appcontainer_launch":true, "pid":16});
        let witness = json!({"fragment_read":{"pid":16}, "signature":"signed-process-witness"});
        let process_exit = json!({"appcontainer_terminal":true, "pid":16, "job_drained":true});
        let transcript = [
            launch.clone(),
            paired.clone(),
            json!({"event":"local observer detail"}),
            read.clone(),
            terminal.clone(),
            witness.clone(),
            process_exit.clone(),
        ];
        let certificate = b"fixture receiver certificate";
        record_peer_wire(&transfer, Role::Rog, certificate, &transcript)?;
        // A subsequent role can fail without ever preparing page assembly.
        let persisted = std::fs::read_to_string(path.path().join("rog.ndjson"))?;
        let actual: Vec<Value> = persisted
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(actual, [paired, read, terminal]);
        let observed =
            std::fs::read_to_string(path.path().join("rog-receiver-observations.ndjson"))?;
        let actual: Vec<Value> = observed
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(actual, [launch, witness, process_exit]);
        assert_eq!(
            std::fs::read(path.path().join("rog-receiver.der"))?,
            certificate
        );
        assert!(!path.path().join("mac.ndjson").exists());
        assert!(!path.path().join("page-seal.json").exists());
        assert!(
            record_peer_wire(&transfer, Role::Rog, b"foreign certificate", &transcript).is_err()
        );
        assert_eq!(
            std::fs::read(path.path().join("rog-receiver.der"))?,
            certificate
        );
        Ok(())
    }

    #[test]
    fn capture_does_not_retry_an_unconfirmed_invocation_or_claim_release() -> io::Result<()> {
        let path = tempfile::tempdir()?;
        let profile = Directory::open(path.path()).map_err(io::Error::other)?;
        let pin = "a".repeat(64);
        let binding: Binding = serde_json::from_value(json!({
            "generation":"51","profile":pin,"identity":pin,"consent":pin,"config":pin,
            "route":pin,"desktop":pin,"input":pin,"model":pin,"memory":pin,"protocol":pin,
            "selection":"score-four","peers":{},
        }))?;
        let mut capture = CampaignCapture::begin(&profile, &binding, None)?;
        capture.record_owner_stages([
            ("terminal", 42, None, Some(false), Ok(100)),
            ("quiescent", 42, None, None, Ok(200)),
        ]);
        let root = path.path().join("mt013-capture-51");
        assert!(root.join("owner-terminal.json").is_file());
        assert!(root.join("owner-quiescent.json").is_file());
        assert!(!root.join("owner-release.json").exists());
        assert!(!root.join("SUPERVISOR.json").exists());
        let complete_line = b"captured before failure\n";
        capture.diagnostics.write_all(complete_line)?;
        capture.diagnostics.write_all(b"partial diagnostic line")?;
        let released = Err(io::Error::new(io::ErrorKind::TimedOut, "fixture only"));
        capture.record_supervisor(&released)?;
        assert!(CampaignCapture::begin(&profile, &binding, None).is_err());
        let result: serde_json::Value = serde_json::from_slice(&std::fs::read(
            path.path().join("mt013-capture-51/SUPERVISOR.json"),
        )?)?;
        assert_eq!(result["generation"], "51");
        assert!(result["observation"]["job_empty"].is_null());
        assert!(result["observation"].get("signed_frames").is_none());
        assert_eq!(
            result["observation"]["diagnostics_prefix"]["sha256"],
            sha256(complete_line).to_string(),
        );
        assert_eq!(
            std::fs::read(
                path.path()
                    .join("mt013-capture-51")
                    .join(CAPTURE_DIAGNOSTICS_PREFIX)
            )?,
            complete_line,
        );
        Ok(())
    }
}
