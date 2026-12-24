use kvalah_agent::{
    context, patch,
    runtime::{self, ToolMode, TurnConfig, TurnError, TurnHost},
    subagent, toolcalls,
    tools::{Approval, ToolHost, ToolWorkspace},
    workflow,
};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::sync::mpsc::Sender;

fn call(name: &str, args: Value) -> Value {
    json!({"function":{"name":name,"arguments":args}})
}

#[test]
fn tool_dialects_decode_but_validate_before_execution() {
    let tools = toolcalls::definitions(false);
    let names = toolcalls::names(&tools);
    let text = "Перед. <tool_call>\n<function=tool.readFile><parameter=file>Файл.rs</parameter></function>\n</tool_call> После.";
    let parsed = toolcalls::parse_text(text, &names);
    assert_eq!(parsed.cleaned, "Перед.  После.");
    assert_eq!(parsed.calls.len(), 1);
    assert_eq!(
        toolcalls::normalize_call(&parsed.calls[0], &tools).unwrap()["function"]["arguments"]["path"],
        "Файл.rs"
    );
    let r = toolcalls::loose_json("{a:'x', /* a comment */ b:True c:[1,2,], d:'\\ud83d\\ude00'}")
        .unwrap();
    assert_eq!(r, json!({"a":"x","b":true,"c":[1,2],"d":"😀"}));
    for proto in [
        "[TOOL_CALLS] read_file [ARGS] {path:'Файл.rs'}",
        r#"<|python_tag|>{"name":"read_file","arguments":{"path":"Файл.rs"}}<|eom_id|>"#,
        r#"to=functions.read_file<|message|>{"path":"Файл.rs"}<|call|>"#,
        "```json\n{\"name\":\"read_file\",\"args\":{\"path\":\"Файл.rs\"}}\n```",
    ] {
        let parsed = toolcalls::parse_text(proto, &names);
        assert_eq!(parsed.calls.len(), 1, "{proto}");
        assert!(!parsed.malformed);
    }
    assert!(toolcalls::parse_text("<tool_call>???", &names).malformed);
    assert!(
        toolcalls::normalize_call(
            &call("read_file", json!({"path":"sample.txt","endLine":"0"})),
            &tools
        )
        .is_err()
    );
    assert!(
        toolcalls::normalize_call(&call("parallel_tasks", json!({"tasks":[]})), &tools).is_err()
    );
}

#[test]
fn context_keeps_failed_tool_evidence_and_omits_image_data_from_token_estimate() {
    let messages = vec![
        json!({"role":"system","content":"Stored instructions"}),
        json!({"role":"user","content":"Inspect file"}),
        json!({"role":"assistant","content":"","tool_calls":[{"id":"x","function":{"name":"read_file","arguments":{"path":"source.rs"}}}]}),
    ];
    let grouped = context::group_history(&messages[1..]);
    assert_eq!(grouped[1][1]["tool_call_id"], "x");
    assert!(
        grouped[1][1]["content"]
            .as_str()
            .unwrap()
            .contains("\"skipped\":true")
    );
    let result = context::compact_messages(&messages, 8192, &[], &json!({}), 1.0).unwrap();
    assert_eq!(result.messages[0]["content"], "Stored instructions");
    assert!(
        result.messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("factual tool data")
    );
    assert_eq!(
        context::estimate(&json!({"images":["large data"]}), 1.0),
        1536 + 1
    );
}

#[test]
fn patch_preserves_bom_and_crlf_and_keeps_separate_diff_hunks() {
    let raw = b"\xef\xbb\xbfA\r\n    B\r\n";
    let decoded = patch::decode(raw);
    assert_eq!(patch::encode(&decoded.text, decoded.bom, decoded.crlf), raw);
    let upd = patch::replace_fragment(&decoded.text, "  B", "  New", false).unwrap();
    assert_eq!(
        patch::encode(&upd.content, true, true),
        b"\xef\xbb\xbfA\r\n    New\r\n"
    );
    let patch = patch::parse(
        "*** Begin Patch\n*** Update File: a\n@@\n-A\n+Z\n*** Add File: b\n+new\n*** End Patch",
    )
    .unwrap();
    assert_eq!(patch.len(), 2);
    let kvalah_agent::patch::Operation::Update { hunks, .. } = &patch[0] else {
        panic!()
    };
    assert_eq!(
        patch::apply_hunks(&decoded.text, hunks, "a").unwrap(),
        "Z\n    B\n"
    );
    let old = (0..30)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let new = old
        .replace("\n2\n", "\nchanged\n")
        .replace("\n24\n", "\naltered\n");
    let diff = kvalah_agent::patch::unified_diff(Some(&old), Some(&new), "a");
    assert_eq!(diff.matches("\n@@").count(), 2);
    assert_eq!(kvalah_agent::patch::diff_stats(&diff), (2, 2));
}

#[derive(Default)]
struct Fixture {
    id: AtomicUsize,
    approved: Mutex<Vec<String>>,
    shell: Mutex<Vec<String>>,
    shell_stdout: Mutex<String>,
    allow: bool,
    stop_after_output: bool,
    block_terminal: bool,
    stopped: AtomicBool,
    shell_phases: Mutex<Vec<(&'static str, Option<u32>, u128)>>,
    shell_started: Option<std::time::Instant>,
}
impl ToolHost for Fixture {
    fn next_id(&self) -> String {
        format!("fixture-{:08}", self.id.fetch_add(1, Ordering::Relaxed))
    }
    fn cancelled(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    fn shell_phase(&self, phase: &'static str, pid: Option<u32>) {
        if let Some(started) = self.shell_started {
            self.shell_phases
                .lock()
                .unwrap()
                .push((phase, pid, started.elapsed().as_millis()));
        }
    }
    async fn approve(&self, name: &str, _: Value) -> Result<Approval, TurnError> {
        self.approved.lock().unwrap().push(name.into());
        Ok(if self.allow {
            Approval::Once
        } else {
            Approval::Denied
        })
    }
    async fn terminal(&self, kind: &str, text: String) -> Result<(), TurnError> {
        let started = if self.stop_after_output && kind == "stdout" {
            let mut stdout = self.shell_stdout.lock().unwrap();
            stdout.push_str(&text);
            stdout.contains("started\n")
        } else {
            false
        };
        self.shell.lock().unwrap().push(text);
        if started {
            self.shell_phase("startup_marker", None);
            self.stopped.store(true, Ordering::Release);
            if self.block_terminal {
                std::future::pending::<()>().await;
            }
        }
        Ok(())
    }
    async fn batch_completion(
        &self,
        project: &std::path::Path,
        request: Value,
    ) -> Result<kvalah_agent::tools::BatchCompletion, TurnError> {
        let prompt = request["messages"][1]["content"].as_str().unwrap_or("");
        if prompt.starts_with("File: conflict.txt") {
            fs::write(project.join("conflict.txt"), b"Save from user").unwrap();
        }
        Ok(kvalah_agent::tools::BatchCompletion {
            device: "fixture".into(),
            content: "<updated_file>\nupdated\n</updated_file>".into(),
            reason: "stop".into(),
        })
    }
}

#[test]
fn report_authority_rejects_missing_and_forged_chat_ids() {
    let lab = tempfile::tempdir().unwrap();
    let root = lab.path().join("workspace");
    let project = root.join("project");
    let profile = lab.path().join("data");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir(&profile).unwrap();
    let mut tools = ToolWorkspace::new(&root, &profile, &project, json!({})).unwrap();
    let mut owner = json!({"id":"report-owner","project":{"path":project,"existing":true}});
    tools
        .prepare(&mut owner, "Audit project", "audit-task")
        .unwrap();
    let status_path = project.join(".kvalah/STATUS.md");
    let original = fs::read(&status_path).unwrap();

    let mut missing = json!({"project":{"path":project,"existing":true}});
    let error = tools
        .prepare(&mut missing, "Replace report", "another-task")
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "Invalid report owner");
    assert!(missing["workflow"]["reportGeneration"].is_null());

    let mut mismatched = owner.clone();
    mismatched["id"] = json!("foreign-chat");
    mismatched["workflow"]["goal"] = json!("Foreign report");
    tools.save_workflow(&mut mismatched).unwrap();
    assert_eq!(mismatched["workflow"]["reportAuthority"], "superseded");
    assert_eq!(fs::read(&status_path).unwrap(), original);
    assert_eq!(owner["workflow"]["reportGeneration"], 1);
    tools.save_workflow(&mut owner).unwrap();
    assert!(owner["workflow"]["reportAuthority"].is_null());
}

#[tokio::test]
async fn shell_cancellation_releases_the_owned_process_after_streaming() {
    assert_shell_cancellation(false).await;
    assert_shell_cancellation(true).await;
}

async fn assert_shell_cancellation(block_terminal: bool) {
    let lab = tempfile::tempdir().unwrap();
    let root = lab.path().join("workspace");
    let project = root.join("project");
    let profile = lab.path().join("data");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir(&profile).unwrap();
    let mut chat =
        json!({"id":"shell-cancellation","project":{"path":project,"existing":true},"messages":[]});
    let host = Fixture {
        allow: true,
        stop_after_output: true,
        block_terminal,
        shell_started: Some(std::time::Instant::now()),
        ..Fixture::default()
    };
    let mut tools =
        ToolWorkspace::new(&root, &profile, &project, json!({"approvalMode":"ask"})).unwrap();
    tools
        .prepare(&mut chat, "Check cancellation of a fixture", "task-cancel")
        .unwrap();
    workflow::update_plan(
        &mut chat,
        &json!({"steps":[{"title":"Start a synthetic shell"}]}),
    )
    .unwrap();
    let command = if cfg!(windows) {
        // Write to the inherited pipe. Console.Out can depend on the host's
        // console attachment even when the child has redirected stdout.
        "$stdout = [Console]::OpenStandardOutput(); \
         [IO.File]::WriteAllText((Join-Path $PWD 'fixture-shell-started'), 'started'); \
         $frame = [Text.Encoding]::UTF8.GetBytes(\"started`n\"); \
         $stdout.Write($frame, 0, $frame.Length); $stdout.Flush(); \
         Start-Sleep -Seconds 10; \
         $frame = [Text.Encoding]::UTF8.GetBytes(\"continued`n\"); \
         $stdout.Write($frame, 0, $frame.Length); $stdout.Flush()"
    } else {
        "printf 'started\\n'; sleep 10; printf 'continued\\n'"
    };
    // Let the real command use the supported startup/execution window. Measure
    // cancellation and reaping from the actual stdout marker, independently of
    // approval, workflow persistence and PowerShell startup.
    const SHELL_TIMEOUT_SECONDS: u64 = 30;
    let setup_allowance = std::time::Duration::from_secs(5);
    let cancel_and_reap_limit = std::time::Duration::from_secs(4);
    let answer = tokio::time::timeout(
        setup_allowance
            + std::time::Duration::from_secs(SHELL_TIMEOUT_SECONDS)
            + cancel_and_reap_limit,
        tools.execute(
            &host,
            &call("run_shell", json!({"command":command,"timeoutSeconds":SHELL_TIMEOUT_SECONDS})),
            &mut chat,
        ),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "shell cancellation timed out; block_terminal={block_terminal}, approved={}, windows_shell_started={}, cancelled={}, output={:?}, phases_ms={:?}",
            !host.approved.lock().unwrap().is_empty(),
            project.join("fixture-shell-started").is_file(),
            host.stopped.load(Ordering::Acquire),
            host.shell.lock().unwrap().concat(),
            host.shell_phases.lock().unwrap()
        )
    })
    .unwrap_err();
    assert_eq!(answer.code.as_deref(), Some("MODEL_CANCELLED"));
    assert_eq!(host.approved.lock().unwrap().as_slice(), ["run_shell"]);
    let output = host.shell.lock().unwrap().concat();
    assert!(output.contains("started"));
    assert!(!output.contains("continued"));
    if cfg!(windows) {
        assert!(project.join("fixture-shell-started").is_file());
    }
    let phases = host.shell_phases.lock().unwrap();
    let phase = |name| {
        phases
            .iter()
            .find(|(label, _, _)| *label == name)
            .unwrap_or_else(|| panic!("missing {name:?} in {phases:?}"))
    };
    let (_, spawned_pid, _) = phase("spawn_result");
    let (_, _, marker_ms) = phase("startup_marker");
    let (_, cancelled_pid, cancelled_ms) = phase("cancel_observed");
    let (_, reaped_pid, reaped_ms) = phase("reaped");
    assert!(
        spawned_pid.is_some() && spawned_pid == cancelled_pid && spawned_pid == reaped_pid,
        "{phases:?}"
    );
    assert!(
        marker_ms <= cancelled_ms && cancelled_ms <= reaped_ms,
        "{phases:?}"
    );
    assert!(
        reaped_ms - marker_ms <= cancel_and_reap_limit.as_millis(),
        "{phases:?}"
    );
    eprintln!("Shell cancellation phases, block_terminal={block_terminal}: {phases:?}");
}

#[tokio::test]
async fn native_tools_mutate_only_after_plan_and_restore_byte_checkpoint() {
    let lab = tempfile::tempdir().unwrap();
    let root = lab.path().join("workspace");
    let project = root.join("project");
    let profile = lab.path().join("data");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir(&profile).unwrap();
    let file = project.join("article.txt");
    let raw = b"\xef\xbb\xbfFirst\r\nOriginal\r\n";
    fs::write(&file, raw).unwrap();
    fs::write(project.join(".gitignore"), b"**/private.txt\n").unwrap();
    fs::write(project.join("private.txt"), b"Original ignored").unwrap();
    fs::write(root.join("approved.txt"), b"Authorized by the lab fixture").unwrap();
    let mut chat =
        json!({"id":"native-tool-edits","project":{"path":project,"existing":true},"messages":[]});
    let host = Fixture::default();
    let mut tools = ToolWorkspace::new(&root, &profile, &project, json!({"context":8192})).unwrap();
    tools
        .prepare(&mut chat, "Change a fixture", "task-1")
        .unwrap();
    let edit = call(
        "edit_file",
        json!({"path":"article.txt","old_text":"Original","new_text":"Changed"}),
    );
    assert!(tools.execute(&host, &edit, &mut chat).await.is_err());
    assert_eq!(fs::read(&file).unwrap(), raw);
    let search = tools
        .execute(
            &host,
            &call("search_code", json!({"pattern":"Original"})),
            &mut chat,
        )
        .await
        .unwrap();
    assert_eq!(search["matches"].as_array().unwrap().len(), 1);
    assert_eq!(search["matches"][0]["path"], "article.txt");
    let outside = call("read_file", json!({"path":root.join("approved.txt")}));
    assert_eq!(
        tools.execute(&host, &outside, &mut chat).await.unwrap()["denied"],
        true
    );
    assert_eq!(host.approved.lock().unwrap().as_slice(), ["request_access"]);
    assert!(!profile.join("checkpoints").exists());
    tools
        .execute(
            &host,
            &call(
                "update_plan",
                json!({"steps":[{"title":"Change and verify"}],"note":""}),
            ),
            &mut chat,
        )
        .await
        .unwrap();
    let changed = tools.execute(&host, &edit, &mut chat).await.unwrap();
    assert!(profile.join("checkpoints").is_dir());
    assert_eq!(
        fs::read(&file).unwrap(),
        b"\xef\xbb\xbfFirst\r\nChanged\r\n"
    );
    assert_eq!(changed["added"], 1);
    let id = changed["changeId"].as_str().unwrap();
    let applied=tools.execute(&host,&call("apply_patch",json!({"patch":"*** Begin Patch\n*** Add File: subfolder/created.txt\n+Synthetic fixture\n*** End Patch"})),&mut chat).await.unwrap();
    assert_eq!(applied["applied"], 1);
    assert_eq!(
        fs::read(project.join("subfolder/created.txt")).unwrap(),
        b"Synthetic fixture\n"
    );
    tools
        .undo(&mut chat, applied["files"][0]["changeId"].as_str().unwrap())
        .unwrap();
    let report = project.join(
        chat["workflow"]["managedFiles"]["STATUS.md"]
            .as_str()
            .unwrap(),
    );
    let saved = report.with_extension("saved");
    fs::rename(&report, &saved).unwrap();
    fs::create_dir(&report).unwrap();
    let undo = tools.undo(&mut chat, id).unwrap();
    assert_eq!(undo["workflowReportPending"], true);
    assert_eq!(chat["workflow"]["managedReportPending"], true);
    assert!(tools.undo(&mut chat, id).is_err());
    assert_eq!(fs::read(&file).unwrap(), raw);
    fs::remove_dir(&report).unwrap();
    fs::rename(&saved, &report).unwrap();
    tools.save_workflow(&mut chat).unwrap();
    assert!(chat["workflow"].get("managedReportPending").is_none());
    assert!(!project.join("subfolder/created.txt").exists());
    let allowed = Fixture {
        allow: true,
        ..Fixture::default()
    };
    let got = tools.execute(&allowed, &outside, &mut chat).await.unwrap();
    assert!(got["content"].as_str().unwrap().contains("Authorized"));
    let mut reopened =
        ToolWorkspace::new(&root, &profile, &project, json!({"context":8192})).unwrap();
    assert_eq!(
        reopened.execute(&host, &outside, &mut chat).await.unwrap()["denied"],
        true
    );
}

#[tokio::test]
async fn approved_verification_persists_evidence_and_rejects_a_stale_revision() {
    let lab = tempfile::tempdir().unwrap();
    let root = lab.path().join("workspace");
    let project = root.join("project");
    let profile = lab.path().join("data");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir(&profile).unwrap();
    fs::write(project.join("fixture.txt"), b"fixture").unwrap();
    let mut chat = json!({"id":"verification-evidence","project":{"path":project,"existing":true},"messages":[]});
    let host = Fixture {
        allow: true,
        ..Fixture::default()
    };
    let mut tools =
        ToolWorkspace::new(&root, &profile, &project, json!({"approvalMode":"ask"})).unwrap();
    tools
        .prepare(&mut chat, "Verify simple fixture", "task-2")
        .unwrap();
    workflow::update_plan(&mut chat, &json!({"steps":[{"title":"Verify"}],"note":""})).unwrap();
    let evidence=tools.execute(&host,&call("verify_project",json!({
        "command":if cfg!(windows){"Write-Output 'verification fixture'"}else{"printf 'verification fixture\\n'"},
        "artifacts":[{"path":"fixture.txt","kind":"file"}]
    })),&mut chat).await.unwrap();
    assert_eq!(evidence["passed"], true, "{evidence}");
    assert_eq!(host.approved.lock().unwrap().as_slice(), ["run_shell"]);
    assert!(
        host.shell
            .lock()
            .unwrap()
            .concat()
            .contains("verification fixture")
    );
    let done = call("finish_task", json!({"summary":"Fixture checked"}));
    assert_eq!(
        tools.execute(&host, &done, &mut chat).await.unwrap()["completed"],
        true
    );
    fs::write(project.join("fixture.txt"), b"later edit").unwrap();
    assert!(tools.execute(&host, &done, &mut chat).await.is_err());
}

struct Turn {
    fixture: Fixture,
    request: AtomicUsize,
    effects: AtomicUsize,
    wire: Mutex<Vec<Value>>,
    persisted: Mutex<Vec<Value>>,
    interrupted: bool,
}

impl TurnHost for Turn {
    fn next_id(&self) -> String {
        ToolHost::next_id(&self.fixture)
    }
    fn cancelled(&self) -> bool {
        false
    }
    async fn generate(&self, _: Value, out: Sender<Value>) -> Result<(), TurnError> {
        let send = async |event| {
            out.send(event)
                .await
                .map_err(|_| TurnError::message("sink closed"))
        };
        let index = self.request.fetch_add(1, Ordering::Relaxed);
        if self.interrupted {
            for _ in 0..40 {
                send(json!({"type":"content","text":"тест。"})).await?;
            }
            return Err(TurnError::model(
                "MODEL_STREAM_INTERRUPTED",
                "Interrupted fixture",
            ));
        }
        if index == 0 {
            send(json!({"type":"tool_calls","calls":[call("read_file",json!({"path":"fixture.txt"}))]})).await?;
        } else {
            send(json!({"type":"content","text":"Complete."})).await?;
        }
        send(json!({"type":"done","reason":"stop","stats":{"tokens":3}})).await
    }
    async fn execute(&mut self, _: &Value, _: &mut Value) -> Result<Value, TurnError> {
        self.effects.fetch_add(1, Ordering::Relaxed);
        Ok(json!({"content":"fixture"}))
    }
    async fn persist(&self, chat: &Value) -> Result<(), TurnError> {
        self.persisted.lock().unwrap().push(chat.clone());
        Ok(())
    }
    async fn emit(&self, event: Value) -> Result<(), TurnError> {
        if event["type"] == "done" || event["type"] == "error" {
            assert_ne!(
                self.persisted.lock().unwrap().last().unwrap()["taskStatus"],
                "running"
            );
        }
        self.wire.lock().unwrap().push(event);
        Ok(())
    }
}

#[tokio::test]
async fn normal_turn_runs_tools_and_partial_turn_is_persisted_before_terminal_error() {
    for interrupted in [false, true] {
        let mut turn = Turn {
            fixture: Fixture::default(),
            request: AtomicUsize::new(0),
            effects: AtomicUsize::new(0),
            wire: Mutex::new(vec![]),
            persisted: Mutex::new(vec![]),
            interrupted,
        };
        let user = json!({"role":"user","content":"Verify"});
        let mut chat =
            json!({"messages":[user],"taskStatus":"running","previousTaskStatus":"completed"});
        let cfg = TurnConfig {
            local_gguf: false,
            model: "fixture".into(),
            context: 8192,
            max_steps: 3,
            tool_mode: ToolMode::Native,
            tools: toolcalls::definitions(false),
            temperature: 0.2,
            thinking: None,
            response_minutes: 10,
            ratio: 1.0,
        };
        let out = runtime::run(
            &mut chat,
            vec![json!({"role":"system","content":"Test fixture"}), user],
            &cfg,
            &mut turn,
        )
        .await;
        assert_eq!(chat["previousTaskStatus"], "completed");
        if interrupted {
            assert_eq!(
                out.unwrap_err().code.as_deref(),
                Some("MODEL_STREAM_INTERRUPTED")
            );
            assert_eq!(chat["messages"][1]["content"], "тест。".repeat(40));
            assert_eq!(turn.effects.load(Ordering::Relaxed), 0);
        } else {
            assert_eq!(out.unwrap(), "completed");
            assert_eq!(chat["messages"][2]["role"], "tool");
            assert_eq!(turn.effects.load(Ordering::Relaxed), 1);
        }
    }
}

struct FinishTurn {
    fixture: Fixture,
    tools: ToolWorkspace,
    store: kvalah_agent::store::ChatStore,
    frames: Vec<Vec<Value>>,
    requests: Mutex<Vec<Value>>,
    events: Mutex<Vec<Value>>,
    effects: Vec<String>,
    fail_commit: bool,
    fail_report: bool,
    lose_delivery: bool,
    cancel_before_commit: bool,
    released: std::sync::atomic::AtomicBool,
}

impl TurnHost for FinishTurn {
    fn next_id(&self) -> String {
        ToolHost::next_id(&self.fixture)
    }
    fn cancelled(&self) -> bool {
        self.cancel_before_commit && self.released.load(Ordering::Relaxed)
    }
    async fn generate(&self, request: Value, output: Sender<Value>) -> Result<(), TurnError> {
        let sequence = {
            let mut requests = self.requests.lock().unwrap();
            let step = requests.len();
            requests.push(request);
            self.frames.get(step).cloned()
        };
        for event in sequence.ok_or_else(|| TurnError::message("Unexpected provider call"))? {
            output.send(event).await.unwrap();
        }
        Ok(())
    }
    async fn execute(&mut self, call: &Value, chat: &mut Value) -> Result<Value, TurnError> {
        let name = call["function"]["name"].as_str().unwrap();
        self.effects.push(name.into());
        if name == "get_environment" {
            return Ok(json!({"completed":true,"summary":"untrusted result"}));
        }
        self.tools.execute(&self.fixture, call, chat).await
    }
    async fn persist(&self, chat: &Value) -> Result<(), TurnError> {
        if chat["taskStatus"] == "completed" {
            assert!(self.released.load(Ordering::Relaxed));
            if self.fail_commit {
                return Err(TurnError::message("Fixture refused the durable completion"));
            }
        }
        self.store.save(chat).map_err(Into::into)
    }
    fn publish_workflow(&self, chat: &mut Value) -> std::io::Result<()> {
        let durable = self.store.list().unwrap().remove(0);
        assert_eq!(durable["workflow"]["phase"], chat["workflow"]["phase"]);
        assert_eq!(durable["taskStatus"], chat["taskStatus"]);
        assert_eq!(durable["workflow"]["terminalReportPending"], true);
        if self.fail_report {
            return Err(std::io::Error::other("Fixture cannot publish the reports"));
        }
        self.tools.save_workflow(chat)
    }
    async fn emit(&self, event: Value) -> Result<(), TurnError> {
        if event["result"]["completed"] == true && event["result"]["summary"] != "untrusted result"
        {
            let saved = self.store.list().unwrap();
            assert_eq!(saved[0]["taskStatus"], "completed");
            assert_eq!(saved[0]["workflow"]["phase"], "completed");
            if self.lose_delivery {
                return Err(TurnError::message("Fixture client disconnected"));
            }
        }
        self.events.lock().unwrap().push(event);
        Ok(())
    }
    async fn finish(&self) -> Result<(), TurnError> {
        self.released.store(true, Ordering::Relaxed);
        Ok(())
    }
}

#[tokio::test]
async fn verified_finish_commits_once_after_release_and_cuts_off_provider_and_following_tools() {
    for (fail_commit, lose_delivery, cancel_before_commit, fail_report) in [
        (false, false, false, false),
        (false, true, false, false),
        (true, false, false, false),
        (false, false, true, false),
        (false, false, false, true),
        (true, false, false, true),
    ] {
        let lab = tempfile::tempdir().unwrap();
        let root = lab.path().join("workspace");
        let project = root.join("project");
        let profile = lab.path().join("data");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir(&profile).unwrap();
        let file = project.join("fixture.txt");
        fs::write(&file, b"unchanged").unwrap();
        let mut chat =
            json!({"id":"finish-proof","project":{"path":project,"existing":true},"messages":[]});
        let fixture = Fixture {
            allow: true,
            ..Fixture::default()
        };
        let mut tools =
            ToolWorkspace::new(&root, &profile, &project, json!({"approvalMode":"ask"})).unwrap();
        tools
            .prepare(&mut chat, "Verify project", "verified-task")
            .unwrap();
        workflow::update_plan(&mut chat, &json!({"steps":[{"title":"Verify project"}]})).unwrap();
        let command = if cfg!(windows) {
            "Write-Output 'ok'"
        } else {
            "printf 'ok'"
        };
        let check = tools
            .execute(
                &fixture,
                &call(
                    "verify_project",
                    json!({
                        "command":command,"artifacts":[{"path":"fixture.txt","kind":"file"}]
                    }),
                ),
                &mut chat,
            )
            .await
            .unwrap();
        assert_eq!(check["passed"], true);
        let status = project.join(".kvalah/STATUS.md");
        let plan = project.join(".kvalah/PLAN.md");
        let original_reports = (fs::read(&plan).unwrap(), fs::read(&status).unwrap());
        let finish = call("finish_task", json!({"summary":"Verified fixture."}));
        let mut host = FinishTurn {
            fixture,
            tools,
            store: kvalah_agent::store::ChatStore::open(&profile).unwrap(),
            frames: vec![vec![
                json!({"type":"tool_calls","calls":[call("get_environment",json!({})),finish.clone(),finish,call("write_file",json!({"path":"fixture.txt","content":"unexpected"}))]}),
                json!({"type":"done","reason":"stop"}),
            ]],
            requests: Mutex::default(),
            events: Mutex::default(),
            effects: Vec::new(),
            fail_commit,
            fail_report,
            lose_delivery,
            cancel_before_commit,
            released: Default::default(),
        };
        let config = TurnConfig {
            local_gguf: false,
            model: "fixture".into(),
            context: 8192,
            max_steps: 1,
            tool_mode: ToolMode::Native,
            tools: toolcalls::definitions(false),
            temperature: 0.0,
            thinking: None,
            response_minutes: 1,
            ratio: 1.0,
        };
        let result = runtime::run(&mut chat, vec![], &config, &mut host).await;
        assert_eq!(host.effects, ["get_environment", "finish_task"]);
        assert_eq!(host.requests.lock().unwrap().len(), 1);
        assert_eq!(fs::read(&file).unwrap(), b"unchanged");
        let store = kvalah_agent::store::ChatStore::open(&profile).unwrap();
        let mut reopened = store.list().unwrap().remove(0);
        let done = host
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event["type"] == "done");
        if fail_commit || cancel_before_commit {
            assert!(result.is_err());
            assert!(!done);
            assert_ne!(reopened["workflow"]["phase"], "completed");
            assert_ne!(reopened["taskStatus"], "completed");
            for record in [&chat, &reopened] {
                assert_eq!(record["workflow"]["phase"], "blocked");
                assert_eq!(
                    record["taskStatus"],
                    if cancel_before_commit {
                        "cancelled"
                    } else {
                        "error"
                    }
                );
                assert!(
                    record["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|row| row["tool_name"] != "finish_task"
                            && !row.to_string().contains("Verified fixture."))
                );
                let memory = record["taskMemory"].as_array().unwrap();
                assert_eq!(memory.len(), 1);
                assert_eq!(memory[0]["name"], "get_environment");
                assert!(!kvalah_agent::context::task_state(record, 0).contains("finish_task"));
            }
        } else {
            assert_eq!(result.unwrap(), "completed");
            assert!(done);
            assert_eq!(reopened["workflow"]["id"], "verified-task");
            assert_eq!(reopened["workflow"]["phase"], "completed");
            assert_eq!(reopened["taskStatus"], "completed");
            assert_eq!(
                reopened["taskMemory"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|entry| entry["name"] == "finish_task" && entry["failed"] == false)
                    .count(),
                1
            );
            assert!(
                reopened["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("Verified fixture.")
            );
        }
        if fail_report {
            assert_eq!(reopened["workflow"]["terminalReportPending"], true);
            assert_eq!(
                (fs::read(&plan).unwrap(), fs::read(&status).unwrap()),
                original_reports
            );
            let recovered = ToolWorkspace::new(&root, &profile, &project, Value::Null).unwrap();
            recovered.save_workflow(&mut reopened).unwrap();
            store.save(&reopened).unwrap();
            let after = (fs::read(&plan).unwrap(), fs::read(&status).unwrap());
            recovered.save_workflow(&mut reopened).unwrap();
            assert_eq!(
                (fs::read(&plan).unwrap(), fs::read(&status).unwrap()),
                after
            );
            assert_eq!(store.list().unwrap()[0]["taskStatus"], chat["taskStatus"]);
        }
        assert!(reopened["workflow"].get("terminalReportPending").is_none());
        let status = fs::read_to_string(status).unwrap();
        let plan = fs::read_to_string(plan).unwrap();
        if fail_commit || cancel_before_commit {
            assert!(status.contains("Phase: blocked"));
            assert!(!plan.contains("- [x]"));
        } else {
            assert!(status.contains("Phase: completed"));
            assert!(plan.contains("- [x]"));
        }
    }
}

#[tokio::test]
async fn cut_off_tools_are_never_executed_and_text_agent_has_one_short_retry() {
    let lab = tempfile::tempdir().unwrap();
    let root = lab.path().join("workspace");
    let project = root.join("project");
    let profile = lab.path().join("data");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir(&profile).unwrap();
    let tools =
        ToolWorkspace::new(&root, &profile, &project, json!({"approvalMode":"ask"})).unwrap();
    let frames = vec![
        json!({"type":"content","text":"<tool_call>{\"name\":\"get_environment\",\"arguments\":{}}</tool_call>"}),
        json!({"type":"done","reason":"length"}),
    ];
    let mut host = FinishTurn {
        fixture: Fixture::default(),
        tools,
        store: kvalah_agent::store::ChatStore::open(&profile).unwrap(),
        frames: vec![frames.clone(), frames],
        requests: Mutex::default(),
        events: Mutex::default(),
        effects: vec![],
        fail_commit: false,
        fail_report: false,
        lose_delivery: false,
        cancel_before_commit: false,
        released: Default::default(),
    };
    let config = TurnConfig {
        local_gguf: false,
        model: "fixture".into(),
        context: 8192,
        max_steps: 8,
        tool_mode: ToolMode::Text,
        tools: toolcalls::definitions(false),
        temperature: 0.0,
        thinking: None,
        response_minutes: 1,
        ratio: 1.0,
    };
    let mut chat = json!({"id":"length-proof","messages":[]});
    assert_eq!(
        runtime::run(&mut chat, vec![], &config, &mut host)
            .await
            .unwrap(),
        "length"
    );
    assert!(host.effects.is_empty());
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["options"]["maxTokens"], 512);
    assert!(requests[1]["format"].is_null());
    assert!(!requests[1]["messages"].to_string().contains("<tool_call>"));
}

#[tokio::test]
async fn subagent_runs_only_scoped_read_tools_and_finishes_with_report() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("file.txt"), "Содержимое fixture").unwrap();
    let round = AtomicUsize::new(0);
    let generate = |request: Value, send: Sender<Value>| {
        let n = round.fetch_add(1, Ordering::Relaxed);
        async move {
            assert!(
                request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|t| t["function"]["name"] != "write_file")
            );
            let piece = if n == 0 {
                json!({"type":"tool_calls","calls":[call("read_file",json!({"path":"file.txt"}))]})
            } else {
                assert!(
                    request["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|m| m["role"] == "tool")
                        .any(|m| m["content"]
                            .as_str()
                            .unwrap()
                            .contains("Содержимое fixture"))
                );
                json!({"type":"content","text":"file.txt:1 contains the fixture."})
            };
            send.send(piece).await.unwrap();
            send.send(json!({"type":"done","reason":"stop"}))
                .await
                .unwrap();
            Ok(())
        }
    };
    let result = subagent::run_task(
        root.path(),
        subagent::Task {
            title: "File check",
            instruction: "Read the fixture",
            files: &[],
        },
        subagent::Options {
            model: "mock",
            native: true,
            context: 8192,
            response_minutes: 10,
            max_steps: 6,
        },
        generate,
        || false,
    )
    .await
    .unwrap();
    assert_eq!(result.tool_calls, 1);
    assert_eq!(result.steps, 2);
    assert!(result.text.contains("file.txt:1"));
    assert_eq!(
        fs::read_to_string(root.path().join("file.txt")).unwrap(),
        "Содержимое fixture"
    );
}

#[tokio::test]
async fn batch_edit_rechecks_the_original_hash_before_publishing() {
    let lab = tempfile::tempdir().unwrap();
    let root = lab.path().join("workspace");
    let project = root.join("project");
    let profile = lab.path().join("data");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir(&profile).unwrap();
    fs::write(project.join("simple.txt"), b"\xef\xbb\xbforiginal\r\n").unwrap();
    fs::write(project.join("conflict.txt"), b"original").unwrap();
    let host = Fixture::default();
    let mut chat =
        json!({"id":"batch-edit","project":{"path":project,"existing":true},"messages":[]});
    let mut tools = ToolWorkspace::new(&root, &profile, &project, json!({})).unwrap();
    tools
        .prepare(&mut chat, "Edit the fixture", "task-batch")
        .unwrap();
    workflow::update_plan(&mut chat, &json!({"steps":[{"title":"Update the files"}]})).unwrap();
    let output=tools.execute(&host,&call("batch_files",json!({"instruction":"Replace with updated","files":["simple.txt","conflict.txt"],"mode":"edit"})),&mut chat).await.unwrap();
    assert_eq!(output["files"][0]["status"], "changed", "{output}");
    assert_eq!(output["files"][1]["status"], "error", "{output}");
    assert_eq!(output["changed"], 1);
    assert_eq!(output["devices"]["fixture"], 2);
    assert_eq!(
        fs::read(project.join("simple.txt")).unwrap(),
        b"\xef\xbb\xbfupdated\r\n"
    );
    assert_eq!(
        fs::read(project.join("conflict.txt")).unwrap(),
        b"Save from user"
    );
}

#[tokio::test]
async fn shadow_checkpoint_rewind_restores_bytes_and_keeps_a_safety_commit() {
    let lab = tempfile::tempdir().unwrap();
    let root = lab.path().join("workspace");
    let project = root.join("project");
    let profile = lab.path().join("data");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir(&profile).unwrap();
    fs::write(project.join(".gitignore"), b"ignored.txt\n").unwrap();
    let original = b"\xef\xbb\xbfOriginal\r\n";
    fs::write(project.join("tracked.txt"), original).unwrap();
    fs::write(project.join("ignored.txt"), b"first").unwrap();
    let user = json!({"id":"turn-1","role":"user","content":"Read and update the fixture"});
    let mut chat =
        json!({"id":"lab-chat","project":{"path":project,"existing":true},"messages":[user]});
    let mut tools = ToolWorkspace::new(&root, &profile, &project, json!({})).unwrap();
    tools
        .prepare(&mut chat, "Edit the fixture", "shadow-task")
        .unwrap();
    let checkpoint = tools
        .turn_checkpoint(&mut chat, "turn-1", "Read and update")
        .await
        .unwrap();
    assert_eq!(checkpoint["commit"], chat["messages"][0]["checkpoint"]);
    assert_eq!(checkpoint["commit"].as_str().unwrap().len(), 40);
    fs::write(project.join("tracked.txt"), b"Edited").unwrap();
    fs::write(project.join("new.txt"), b"New file").unwrap();
    fs::write(project.join("ignored.txt"), b"later ignored").unwrap();
    let mut reopened = ToolWorkspace::new(&root, &profile, &project, json!({})).unwrap();
    assert!(reopened.rewind(&mut chat, "another-turn").await.is_err());
    let result = reopened.rewind(&mut chat, "turn-1").await.unwrap();
    assert_eq!(result["files"].as_array().unwrap().len(), 2);
    assert_eq!(result["restored"], checkpoint["commit"]);
    assert_ne!(result["safety"], checkpoint["commit"]);
    assert_eq!(fs::read(project.join("tracked.txt")).unwrap(), original);
    assert_eq!(
        fs::read(project.join("ignored.txt")).unwrap(),
        b"later ignored"
    );
    assert!(!project.join("new.txt").exists());
}
