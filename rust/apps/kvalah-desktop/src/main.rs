use kvalah_agent::store::ChatStore;
use kvalah_inference::provider::{Endpoint, Provider};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
mod http;
mod local_workspace;
#[cfg(feature = "memory-transfer-lab")]
mod memory_archive;
#[cfg(feature = "memory-transfer-lab")]
mod memory_evidence;
#[cfg(all(windows, feature = "memory-transfer-lab"))]
mod memory_nvml;
mod ownership;
mod profile_migration;

const LIMIT: usize = 32 << 20;
const PROTOCOL: &str = "kvalah-desktop-lab/1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    id: u64,
    command: Command,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    ProjectDirectory {
        path: PathBuf,
    },
    Access {
        root: PathBuf,
        target: PathBuf,
        mode: kvalah_agent::grants::Mode,
        grants: Vec<kvalah_agent::grants::Grant>,
    },
    Attachment {
        attachment_id: String,
        preview: bool,
        contents: Option<String>,
    },
    Inventory {
        entries: Vec<kvalah_agent::inventory::Entry>,
        complete: bool,
        index_complete: bool,
        used: Option<u64>,
    },
    Usage,
    Hybrid {
        budget: kvalah_inference::hybrid::Budget,
    },
    SubagentStep {
        input: kvalah_agent::subagent::Step,
    },
    RepeatBlocked {
        journal: kvalah_agent::journal::Journal,
        key: String,
    },
    RecordOutcome {
        journal: kvalah_agent::journal::Journal,
        outcome: kvalah_agent::journal::Outcome,
    },
    Route {
        candidates: Vec<kvalah_inference::routing::Endpoint>,
        task: kvalah_inference::routing::Task,
    },
    Git {
        path: PathBuf,
        operation: kvalah_agent::git::Operation,
    },
    FileRead {
        path: PathBuf,
    },
    DirectoryList {
        path: PathBuf,
    },
    FileChange {
        path: PathBuf,
        expected: Option<String>,
        contents: Option<String>,
    },
    DeviceObservation {
        observation: kvalah_inference::inventory::Observation,
    },
    PoolPlan {
        plan: kvalah_inference::pool::PoolPlan,
    },
    Hello,
    ListChats,
    SaveChat {
        chat: Value,
    },
    RemoveChat {
        chat_id: String,
    },
    SaveSettings {
        settings: Value,
    },
    Generate {
        endpoint: Endpoint,
        input: Value,
    },
    Cancel {
        target: u64,
    },
}

fn profile(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::other("laboratory profile required"));
    }
    let real = path.canonicalize()?;
    let marker = real.join(".kvalah-desktop-lab");
    if !fs::symlink_metadata(&marker)?.is_file() || fs::read(marker)? != PROTOCOL.as_bytes() {
        return Err(io::Error::other("laboratory marker required"));
    }
    Ok(real)
}

fn result(id: u64, v: io::Result<Value>) -> Value {
    match v {
        Ok(value) => json!({"id":id,"result":value}),
        Err(_) => json!({"id":id,"error":"DESKTOP_STORE_FAILED"}),
    }
}

async fn read_frame(input: &mut BufReader<tokio::io::Stdin>) -> io::Result<Option<Vec<u8>>> {
    let mut length = [0u8; 4];
    if input.read(&mut length[..1]).await? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut length[1..]).await?;
    let n = u32::from_be_bytes(length) as usize;
    if n == 0 || n > LIMIT {
        return Err(io::Error::new(ErrorKind::InvalidData, "frame length"));
    }
    let mut bytes = vec![0; n];
    input.read_exact(&mut bytes).await?;
    Ok(Some(bytes))
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let first = args
        .next()
        .ok_or_else(|| io::Error::other("missing lab profile"))?;
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    if first == "--memory-nvml-sensor" {
        return memory_nvml::worker(args);
    }
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    if first == http::SANDBOX_WORKER {
        return http::fragment_sandbox_worker(args);
    }
    if first == "--version" {
        if args.next().is_some() {
            return Err(io::Error::other("unexpected version argument"));
        }
        println!("Kvalah Workspace service 0.10.0");
        return Ok(());
    }
    #[cfg(feature = "memory-transfer-lab")]
    if let Some(operation) = match first.to_str() {
        Some("--memory-evidence-inspect") => Some(memory_evidence::Operation::Inspect),
        Some("--memory-evidence-prepare") => Some(memory_evidence::Operation::Prepare),
        Some("--memory-evidence-verify") => Some(memory_evidence::Operation::Verify),
        _ => None,
    } {
        return memory_evidence::cli(operation, args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-attempt-outcome" {
        return memory_evidence::outcome::cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-review-campaign-traffic" {
        return memory_evidence::campaign_traffic_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-stage-build-input" {
        return memory_evidence::build::stage(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-stage-quality-input" {
        return memory_evidence::quality::stage(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-stage-qualification-traffic" {
        return memory_evidence::qualification_traffic::stage_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-traffic-source-pins" {
        return memory_evidence::qualification_traffic::source_pins_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-pilot-inputs" {
        return memory_evidence::pilot_inputs::cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-pilot-score" {
        return memory_evidence::pilot_inputs::score_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-stand-readiness" {
        return memory_evidence::stand_readiness_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-review-native-capture" {
        return memory_evidence::capture_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-replay-warm-evidence" {
        return memory_evidence::replay_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-review-preconnect-stop" {
        return memory_evidence::stop_probe::cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-review-stop-readmission" {
        return memory_evidence::readmission::cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-capture-compatibility-ancestry" {
        return memory_evidence::compatibility::capture_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-review-compatibility-ancestry" {
        return memory_evidence::compatibility::verify_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-stage-isolation-input" {
        return memory_evidence::stage_isolation_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-hosted-ci-roster" {
        return memory_evidence::hosted_ci::roster_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-collect-hosted-ci" {
        return memory_evidence::hosted_ci::collect_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if matches!(
        first.to_str(),
        Some("--memory-capture-hosted-workflows" | "--memory-review-hosted-workflows")
    ) {
        return memory_evidence::hosted_ci::workflow_sources_cli(
            first == "--memory-capture-hosted-workflows",
            args,
        );
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-stage-hosted-ci-input" {
        return memory_evidence::hosted_ci::stage_input(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-review-hosted-ci" {
        return memory_evidence::hosted_ci_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-local-mac-ci-plan" {
        return memory_evidence::local_mac::plan(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-local-mac-ci-review-format" {
        return memory_evidence::local_mac::review::format_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-local-mac-ci-review-topology" {
        return memory_evidence::local_mac::review::topology_cli(args);
    }

    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-local-mac-ci-review-native" {
        return memory_evidence::local_mac::review::native_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-local-mac-ci-review-package-stop" {
        return memory_evidence::local_mac::review::packaging::cli(args);
    }
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    if first == "--memory-local-mac-ci-inspect" {
        return memory_evidence::local_mac::inspect(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-verify-android-wire" || first == "--memory-verify-android-quota" {
        return memory_evidence::wire_cli(first == "--memory-verify-android-quota", args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-verify-cuda-denials" {
        return memory_evidence::cuda_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-check-ui-qualification" || first == "--memory-stage-ui-qualification" {
        return memory_evidence::ui_qualification_cli(
            first == "--memory-stage-ui-qualification",
            args,
        );
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-review-dioxus-calibration" {
        return memory_evidence::ui_calibration_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-ui-timing-bound" {
        return memory_evidence::ui_timing_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-verify-cuda-supervisor" {
        return memory_evidence::cuda_supervisor_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-verify-qualification-scores" {
        return memory_evidence::quality_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-verify-campaign-scores" {
        return memory_evidence::campaign_scores_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-quota-calibration" {
        return ownership::lab_traffic::calibration::calibration_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-review-quota-calibration" {
        return ownership::lab_traffic::calibration::review_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-review-provider-quota" {
        return ownership::lab_traffic::review::cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-collect-qualification-quota" {
        return memory_evidence::collect_quota_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-review-ui-presentation" {
        return memory_evidence::presentation_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-campaign-wire-plan" {
        return memory_evidence::wire_plan_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-campaign-pairs" {
        return memory_evidence::pairs_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-archive-verify" {
        return memory_archive::verify_cli(args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if first == "--memory-archive-create" {
        return memory_archive::create_cli(args);
    }
    if first == "profile-migration" {
        return profile_migration::cli(args);
    }
    if first == "--local-workspace" {
        let path = args
            .next()
            .ok_or_else(|| io::Error::other("missing workspace"))?;
        if args.next().is_some() {
            return Err(io::Error::other("unexpected local workspace argument"));
        }
        let data = local_workspace::open(Path::new(&path))?;
        return http::serve_local(&data).await;
    }
    if first == "--registered-workspace" {
        let path = args
            .next()
            .ok_or_else(|| io::Error::other("missing registered profile"))?;
        if args.next().is_some() {
            return Err(io::Error::other("unexpected registered workspace argument"));
        }
        return http::serve_registered(Path::new(&path)).await;
    }
    if first == "--node-compute-profile-plan"
        || first == "--import-node-compute-profile"
        || first == "--rollback-node-compute-profile"
    {
        let path = args
            .next()
            .ok_or_else(|| io::Error::other("missing Node Compute profile"))?;
        if first == "--node-compute-profile-plan" && args.next().is_none() {
            return http::plan_node_profile(Path::new(&path));
        }
        let plan = args
            .next()
            .and_then(|value| value.to_str()?.parse().ok())
            .ok_or_else(|| io::Error::other("missing approved Node profile plan"))?;
        if args.next().is_some() {
            return Err(io::Error::other("unexpected Node profile handoff argument"));
        }
        if first == "--rollback-node-compute-profile" {
            return http::rollback_node_profile(Path::new(&path), plan).await;
        }
        return http::import_node_profile(Path::new(&path), plan).await;
    }
    let discard_preparation = first == "--cancel-registered-preparation";
    if first == "--registered-profile-plan"
        || first == "--prepare-registered-workspace"
        || discard_preparation
    {
        let path = args
            .next()
            .ok_or_else(|| io::Error::other("missing registered profile"))?;
        let preview = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
            Some("storage") => false,
            Some("evaluation-preview") => true,
            _ => return Err(io::Error::other("select the existing Native shell mode")),
        };
        if first == "--registered-profile-plan" && args.next().is_none() {
            return http::plan_registered(Path::new(&path), preview);
        }
        if first == "--prepare-registered-workspace" || discard_preparation {
            let plan = args
                .next()
                .and_then(|value| value.to_str()?.parse().ok())
                .ok_or_else(|| io::Error::other("missing approved profile plan"))?;
            if args.next().is_none() {
                return http::prepare_registered(
                    Path::new(&path),
                    plan,
                    preview,
                    discard_preparation,
                );
            }
        }
        return Err(io::Error::other("unexpected profile handoff argument"));
    }
    #[cfg(unix)]
    if first == "guard-sidecar" {
        let program = args
            .next()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| io::Error::other("absolute Sidecar path required"))?;
        let owner = args
            .next()
            .and_then(|value| value.to_str()?.parse::<u32>().ok())
            .filter(|pid| *pid != 0)
            .ok_or_else(|| io::Error::other("missing Sidecar owner"))?;
        if args.next().is_some() {
            return Err(io::Error::other("unexpected Sidecar guard argument"));
        }
        return kvalah_platform::guard_sidecar(&program, owner);
    }
    let mode = args.next();
    if mode.as_deref().is_some_and(|value| {
        value == "--storage-http"
            || value == "--preview-http"
            || (cfg!(windows) && value == "--supervised-preview-http")
    }) {
        let path = PathBuf::from(first);
        if !path.is_absolute()
            || args.next().is_some()
            || path.file_name().is_none_or(|name| name != "rust-storage")
            || fs::symlink_metadata(&path)?.file_type().is_symlink()
        {
            return Err(io::Error::other("isolated Native Storage profile required"));
        }
        let path = path.canonicalize()?;
        #[cfg(windows)]
        if mode
            .as_deref()
            .is_some_and(|m| m == "--supervised-preview-http")
        {
            return ownership::recovery::windows::preview(&path);
        }
        let credentials = http::TransferIdentity::read_from_parent(
            mode.as_deref().is_some_and(|m| m == "--preview-http"),
        )?;
        return http::serve(&path, Some(credentials)).await;
    }
    let path = profile(Path::new(&first))?;
    #[cfg(all(windows, debug_assertions))]
    if let Some(flag) = mode.as_deref()
        && (flag == "--lab-verify-boot" || flag == "--lab-reconcile-boot")
    {
        if args.next().is_some() {
            return Err(io::Error::other("unexpected boot arguments"));
        }
        return ownership::recovery::boot::command(&path, flag == "--lab-reconcile-boot");
    }
    let mut inference_only = false;
    if let Some(mode) = mode {
        #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
        #[cfg(feature = "memory-transfer-lab")]
        if matches!(
            mode.to_str(),
            Some(
                "--cache-consent"
                    | "--cache-run"
                    | "--cache-stop"
                    | "--cache-reconcile"
                    | "--cache-fragment-check"
                    | "--cache-campaign-readiness"
                    | "--cache-ui-qualification-readiness"
            )
        ) {
            return http::pair::command(&path, &mode, args.collect());
        }
        #[cfg(all(windows, feature = "memory-transfer-lab"))]
        if matches!(
            mode.to_str(),
            Some(
                "--memory-consent"
                    | "--memory-owned"
                    | "--memory-run"
                    | "--memory-stop"
                    | "--memory-observe-duty"
                    | "--memory-grant-proof"
                    | "--memory-route-authority"
                    | "--memory-traffic-reserve"
                    | "--memory-traffic-finish"
                    | "--memory-short-consent"
                    | "--memory-short-run"
                    | "--memory-short-owned"
                    | "--memory-short-probe"
                    | "--memory-short-deliver"
                    | "--memory-short-preflight"
                    | "--memory-short-observe"
                    | "--memory-short-result"
                    | "--memory-short-phone-status"
                    | "--memory-short-phone-qualify"
                    | "--memory-short-ui-stop-observe"
                    | "--memory-ui-qualification-consent"
                    | "--memory-ui-qualification-run"
                    | "--memory-ui-qualification-owned"
                    | "--memory-ui-qualification-result"
                    | "--memory-ui-qualification-preflight"
                    | "--memory-ui-qualification-phone-status"
                    | "--memory-ui-qualification-phone-prepare"
                    | "--memory-ui-qualification-phone-refresh"
                    | "--memory-ui-qualification-observation-request"
                    | "--memory-ui-qualification-observe"
                    | "--memory-ui-qualification-observe-window"
                    | "--memory-ui-qualification-review-readiness"
                    | "--memory-campaign-consent"
                    | "--memory-campaign-run"
                    | "--memory-campaign-owned"
                    | "--memory-campaign-preflight"
                    | "--memory-campaign-observe"
                    | "--memory-campaign-result"
                    | "--memory-campaign-readiness"
                    | "--memory-campaign-observation-request"
                    | "--memory-campaign-assemble-readiness"
                    | "--memory-campaign-phone-prepare"
                    | "--memory-campaign-phone-status"
                    | "--memory-campaign-phone-start"
                    | "--memory-campaign-phone-refresh"
                    | "--fragment-consent"
                    | "--fragment-check"
                    | "--fragment-receive"
                    | "--fragment-stop"
            )
        ) {
            return http::pair::command(&path, &mode, args.collect());
        }
        #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
        if mode == "--lab-limits"
            || mode == "--pair-proof"
            || mode == "--cohort-eval"
            || mode == "--pair-revoke"
            || mode == "--pair-run"
            || mode == "--engine-worker"
            || mode == "--engine-stop"
            || mode == "--engine-boundary"
            || mode == "--engine-plan"
            || mode == "--engine-consent"
            || mode == "--engine-status"
            || mode == "--engine-prefix"
            || mode == "--engine-deliver"
            || mode == "--engine-transfer"
            || mode == "--engine-inspect"
            || mode == "--pair-chat"
            || mode == "--pair-guardian"
            || mode == "--pair-compute"
        {
            return http::pair::command(&path, &mode, args.collect());
        }
        #[cfg(all(windows, debug_assertions))]
        if mode == "--physical-stage" || mode == "--owned-physical-stage" {
            return http::physical_stage(&path, mode == "--physical-stage", args.collect());
        }
        if mode == "--http" {
            if args.next().is_some() {
                return Err(io::Error::other("unexpected HTTP argument"));
            }
            return http::serve(&path, None).await;
        }
        if mode == "--resource-owner" {
            let name = args
                .next()
                .and_then(|s| s.into_string().ok())
                .ok_or_else(|| io::Error::other("missing workload"))?;
            if args.next().is_some() {
                return Err(io::Error::other("unexpected ownership argument"));
            }
            let workload = serde_json::from_value(Value::String(name))?;
            return ownership::serve(&path, workload);
        }
        if mode != "--inference" || args.next().is_some() {
            return Err(io::Error::other("unexpected argument"));
        }
        inference_only = true;
    }
    let mut writer_lock = None;
    let store = if inference_only {
        None
    } else {
        let lock = kvalah_storage::Directory::open(&path)
            .and_then(|dir| dir.lock_file(".kvalah-desktop-writer"))
            .map_err(io::Error::other)?;
        lock.try_lock()
            .map_err(|_| io::Error::other("desktop profile has an active writer"))?;
        writer_lock = Some(lock);
        Some(ChatStore::open(&path)?)
    };
    let chat_store = || {
        store
            .as_ref()
            .ok_or_else(|| io::Error::other("chat writer required"))
    };
    let workspace_path = path
        .parent()
        .ok_or_else(|| io::Error::other("missing lab"))?
        .join("workspace");
    let (out, mut rx) = mpsc::channel::<Value>(16);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(frame) = rx.recv().await {
            let bytes = serde_json::to_vec(&frame)?;
            if bytes.len() > LIMIT {
                return Err(io::Error::other("response frame too large"));
            }
            stdout
                .write_all(&(bytes.len() as u32).to_be_bytes())
                .await?;
            stdout.write_all(&bytes).await?;
            stdout.flush().await?;
        }
        Ok::<_, io::Error>(())
    });
    let (finished, mut completed) = mpsc::unbounded_channel::<u64>();
    let mut active = HashMap::<u64, CancellationToken>::new();
    let mut input = BufReader::new(tokio::io::stdin());
    let mut last_id = 0;
    while let Some(bytes) = read_frame(&mut input).await? {
        while let Ok(id) = completed.try_recv() {
            active.remove(&id);
        }
        let req: Request = serde_json::from_slice(&bytes)?;
        let id = req.id;
        if id <= last_id || id > (1u64 << 53) - 1 {
            return Err(io::Error::other("request id order"));
        }
        last_id = id;
        if inference_only
            && !matches!(
                &req.command,
                Command::Hello
                    | Command::Usage
                    | Command::Hybrid { .. }
                    | Command::Route { .. }
                    | Command::Generate { .. }
                    | Command::Cancel { .. }
            )
        {
            out.send(json!({"id":id,"error":"DESKTOP_SCOPE_DENIED"}))
                .await
                .map_err(io::Error::other)?;
            continue;
        }
        let reply = match req.command {
            Command::ProjectDirectory { path } => result(
                id,
                kvalah_agent::workspace::Workspace::open(&workspace_path)
                    .and_then(|w| w.create_project(&path)),
            ),
            Command::Access {
                root,
                target,
                mode,
                grants,
            } => {
                json!({"id":id,"result":kvalah_agent::grants::allowed(&root,&target,mode,&grants)})
            }
            Command::Attachment {
                attachment_id,
                preview,
                contents,
            } => result(
                id,
                chat_store().and_then(|s| s.attachment(&attachment_id, preview, contents)),
            ),
            Command::Inventory {
                entries,
                complete,
                index_complete,
                used,
            } => result(
                id,
                kvalah_agent::inventory::summarize(entries, complete, index_complete, used),
            ),
            Command::Usage => result(
                id,
                kvalah_platform::process_usage()
                    .map(|u| json!({"cpu_us":u.cpu_us,"peak_rss_bytes":u.peak_rss_bytes})),
            ),
            Command::Hybrid { budget } => json!({"id":id,"result":budget.decision()}),
            Command::SubagentStep { input } => result(id, input.decide()),
            Command::RepeatBlocked { journal, key } => {
                json!({"id":id,"result":journal.blocked(&key)})
            }
            Command::RecordOutcome { journal, outcome } => {
                json!({"id":id,"result":journal.record(outcome)})
            }
            Command::Route { candidates, task } => {
                json!({"id":id,"result":kvalah_inference::routing::choose(candidates,task)})
            }
            Command::Git { path, operation } => {
                let dir = workspace_path.clone();
                let sender = out.clone();
                tokio::spawn(async move {
                    let reply =
                        result(id, kvalah_agent::git::execute(&dir, &path, operation).await);
                    let _ = sender.send(reply).await;
                });
                continue;
            }
            Command::FileRead { path } => result(
                id,
                kvalah_agent::workspace::Workspace::open(&workspace_path)
                    .and_then(|w| w.read(&path)),
            ),
            Command::DirectoryList { path } => result(
                id,
                kvalah_agent::workspace::Workspace::open(&workspace_path)
                    .and_then(|w| w.list(&path)),
            ),
            Command::FileChange {
                path,
                expected,
                contents,
            } => result(
                id,
                kvalah_agent::workspace::Workspace::open(&workspace_path)
                    .and_then(|w| w.change(&path, expected.as_deref(), contents.as_deref())),
            ),
            Command::DeviceObservation { observation } => match observation.checked() {
                Ok(value) => json!({"id":id,"result":value}),
                Err(error) => json!({"id":id,"error":error}),
            },
            Command::PoolPlan { plan } => match plan.args() {
                Ok(args) => json!({"id":id,"result":args}),
                Err(error) => json!({"id":id,"error":error}),
            },
            Command::Hello => json!({"id":id,"result":{"protocol":PROTOCOL,"backend":"rust"}}),
            Command::ListChats => result(id, chat_store().and_then(|s| s.list()).map(Value::Array)),
            Command::SaveChat { chat } => result(
                id,
                chat_store()
                    .and_then(|s| s.save(&chat))
                    .map(|()| Value::Null),
            ),
            Command::RemoveChat { chat_id } => result(
                id,
                chat_store()
                    .and_then(|s| s.remove(&chat_id))
                    .map(|()| Value::Null),
            ),
            Command::SaveSettings { settings } => {
                let valid = settings.is_object()
                    && settings["modelResponseTimeoutMinutes"]
                        .as_u64()
                        .is_some_and(|v| {
                            (1..=u64::from(kvalah_inference::MAX_RESPONSE_MINUTES)).contains(&v)
                        });
                if valid {
                    result(
                        id,
                        chat_store()
                            .and_then(|s| s.save_settings(&settings))
                            .map(|()| Value::Null),
                    )
                } else {
                    json!({"id":id,"error":"INVALID_SETTINGS"})
                }
            }
            Command::Cancel { target } => {
                if let Some(token) = active.get(&target) {
                    token.cancel();
                }
                json!({"id":id,"result":null})
            }
            Command::Generate { endpoint, input } => {
                if active.len() >= 8 {
                    json!({"id":id,"error":"BUSY"})
                } else {
                    let cancel = CancellationToken::new();
                    active.insert(id, cancel.clone());
                    let target = out.clone();
                    let finished = finished.clone();
                    tokio::spawn(async move {
                        let (tx, mut events) = mpsc::channel(8);
                        let relay = target.clone();
                        let pump = tokio::spawn(async move {
                            while let Some(event) = events.recv().await {
                                if relay.send(json!({"id":id,"event":event})).await.is_err() {
                                    break;
                                }
                            }
                        });
                        let r = match Provider::open(endpoint) {
                            Ok(p) => p.generate(&input, cancel, tx).await,
                            Err(e) => {
                                drop(tx);
                                Err(e)
                            }
                        };
                        let _ = pump.await;
                        let response = match r {
                            Ok(()) => json!({"id":id,"result":null}),
                            Err(e) => json!({"id":id,"error":e}),
                        };
                        let _ = target.send(response).await;
                        let _ = finished.send(id);
                    });
                    continue;
                }
            }
        };
        out.send(reply)
            .await
            .map_err(|_| io::Error::other("desktop pipe closed"))?;
    }
    for token in active.values() {
        token.cancel();
    }
    drop(out);
    writer.await??;
    drop(writer_lock);
    Ok(())
}
