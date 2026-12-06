//! Shell authorization classification and owned subprocess execution.
use crate::{context, runtime::TurnError};
use process_wrap::tokio::{CommandWrap, KillOnDrop};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use std::{future::Future, path::Path, process::Stdio, sync::LazyLock, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

static VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:node|npm(?:\.cmd)?|npx(?:\.cmd)?|python|python3|py|dotnet|git)\s+--version|Get-Location|pwd)$").unwrap()
});
static META: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[;&|<>`\r\n]|\$\(|\$\{|@\(|\$[\w:]|%[\w]+%").unwrap());
static DANGEROUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^--(?:output|pre|ext-diff|textconv|exec|upload-pack|config)\b").unwrap()
});
static PATH_FLAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-{1,2}[\w-]+[=:]").unwrap());
static READ_ONLY: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
    r"^(?:node|npm(?:\.cmd)?|npx(?:\.cmd)?|python3?|py|dotnet|git|cargo|rustc|go|java|javac|pip3?|pnpm(?:\.cmd)?|yarn(?:\.cmd)?|deno|bun|tsc(?:\.cmd)?|cmake|gcc|g\+\+|clang|rg)\s+(?:--version|-v|version)$",
    r"^(?:Get-ChildItem|gci|ls|dir)(?:\s+.*)?$",
    r"^(?:Get-Content|gc|cat|type|Select-String|sls|Test-Path|Get-Item|Resolve-Path|Get-FileHash)\s+\S.*$",
    r"^(?:Get-Command|gcm|where(?:\.exe)?|which)\s+[\w.+-]+$",
    r"^git\s+(?:status|diff|log|show|rev-parse|ls-files|blame|describe|shortlog)(?:\s+.*)?$",
    r"^git\s+branch(?:\s+(?:-a|-r|-v|-vv|--all|--remotes|--list|--show-current))*$",
    r"^git\s+(?:tag\s+(?:-l|--list)|remote\s+-v|stash\s+list)$",
    r"^rg(?:\.exe)?\s+\S.*$",
    r"^npm(?:\.cmd)?\s+(?:ls|list)(?:\s+.*)?$",
    r"^dotnet\s+--(?:info|list-sdks|list-runtimes)$",
    r"^(?:pip3?|python3?\s+-m\s+pip|py\s+-m\s+pip)\s+(?:list|show|freeze)(?:\s+.*)?$"
].into_iter().map(|s|Regex::new(&format!("(?i){s}")).unwrap()).collect()
});

pub fn prepare(s: &str) -> String {
    if !cfg!(windows) {
        return s.into();
    }
    let t = s.trim_start();
    let command = t.split_whitespace().next().unwrap_or("");
    if ["npm", "npx", "pnpm", "yarn"]
        .iter()
        .any(|x| x.eq_ignore_ascii_case(command))
    {
        let end = s.len() - t.len() + command.len();
        format!("{}.cmd{}", &s[..end], &s[end..])
    } else {
        s.into()
    }
}
fn dangerous_flags(command: &str) -> bool {
    command
        .split_whitespace()
        .skip(1)
        .any(|v| v == "-c" || DANGEROUS.is_match(v))
}
pub fn read_only(command: &str) -> bool {
    let text = command.trim();
    if VERSION.is_match(text) {
        return true;
    }
    if text.is_empty() || META.is_match(text) || dangerous_flags(text) {
        return false;
    }
    let unsafe_operand = text.split_whitespace().skip(1).any(|token| {
        let token = PATH_FLAG.replace(token.trim_matches(['\'', '"']), "");
        let b = token.as_bytes();
        (b.len() > 1 && b[0].is_ascii_alphabetic() && b[1] == b':')
            || token.starts_with(['/', '\\', '~'])
            || token.split(['/', '\\']).any(|part| part == "..")
    });
    !unsafe_operand && READ_ONLY.iter().any(|re| re.is_match(text))
}

fn matches_rule(command: &str, rule: &str) -> bool {
    if rule.trim().is_empty() || META.is_match(command) || dangerous_flags(command) {
        return false;
    }
    let mut actual = command.split_whitespace();
    rule.split_whitespace().enumerate().all(|(i, expected)| {
        actual.next().is_some_and(|v| {
            if i == 0 {
                v.eq_ignore_ascii_case(expected)
            } else {
                v == expected
            }
        })
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    pub automatic: bool,
    pub read_only: bool,
    pub reason: String,
    pub suggested_rule: Option<String>,
}
pub fn policy(command: &str, mode: &str, rules: &[Value]) -> Policy {
    let text = command.trim();
    let read_only = read_only(text);
    let automatic = |reason: String| Policy {
        automatic: true,
        read_only,
        reason,
        suggested_rule: None,
    };
    if VERSION.is_match(text) {
        return automatic(
            if text.to_ascii_lowercase().contains("version") {
                "Проверка версии установленного инструмента"
            } else {
                "Текущая рабочая папка"
            }
            .into(),
        );
    }
    if mode == "full" {
        return automatic(
            "Полный автоматический режим: команды выполняются без подтверждения".into(),
        );
    }
    if mode == "auto" && read_only {
        return automatic("Команда только читает данные проекта".into());
    }
    if let Some(rule) = rules
        .iter()
        .filter_map(Value::as_str)
        .find(|rule| matches_rule(&prepare(text), rule))
    {
        return automatic(format!("Разрешено правилом проекта: {rule}"));
    }
    let suggested_rule = (!META.is_match(text))
        .then(|| {
            prepare(text)
                .split_whitespace()
                .take(3)
                .enumerate()
                .take_while(|(i, t)| *i == 0 || !t.contains(['"', '\'', '`', '$']))
                .map(|(_, s)| s)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty());
    Policy {
        automatic: false,
        read_only,
        reason: if read_only {
            "Команда только читает данные, но режим «Спрашивать» требует подтверждения"
        } else {
            "Команда может запускать код или изменять систему, требуется подтверждение"
        }
        .into(),
        suggested_rule,
    }
}

fn make(command: &str, cwd: &Path) -> CommandWrap {
    #[cfg(windows)]
    let mut child = {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let expression = format!(
            "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8\n$ErrorActionPreference=\"Stop\"\n$global:LASTEXITCODE=0\n{command}\nif($LASTEXITCODE -ne 0){{exit $LASTEXITCODE}}"
        );
        let encoded = STANDARD.encode(
            expression
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let mut c = Command::new("powershell.exe");
        c.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-OutputFormat",
            "Text",
            "-EncodedCommand",
            &encoded,
        ]);
        c
    };
    #[cfg(not(windows))]
    let mut child = {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", command]);
        c
    };
    child
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    owned(child)
}

fn owned(child: Command) -> CommandWrap {
    let mut process = CommandWrap::from(child);
    process.wrap(KillOnDrop);
    #[cfg(windows)]
    process
        .wrap(process_wrap::tokio::CreationFlags(
            windows::Win32::System::Threading::CREATE_NO_WINDOW,
        ))
        .wrap(process_wrap::tokio::JobObject);
    #[cfg(unix)]
    process.wrap(process_wrap::tokio::ProcessGroup::leader());
    process
}

pub(crate) async fn launch(
    executable: &Path,
    cancelled: impl Fn() -> bool,
) -> Result<bool, TurnError> {
    if !cfg!(windows) {
        return Err(TurnError::message(
            "Windows executable launch check requires Windows.",
        ));
    }
    let cwd = executable
        .parent()
        .ok_or_else(|| TurnError::message("Launch directory unavailable"))?;
    let mut command = Command::new(executable);
    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = owned(command).spawn()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    loop {
        tokio::select! {
            status=child.wait()=>return Ok(status?.success()),
            _=tick.tick()=>{
                if cancelled()||tokio::time::Instant::now()>=deadline {
                    // Includes descendants of the disposable startup check.
                    let _=child.start_kill();
                    tokio::time::timeout(Duration::from_secs(3),child.wait()).await.map_err(|_|TurnError::message("Startup check did not release its process"))??;
                    if cancelled(){return Err(TurnError::model("MODEL_CANCELLED","Команда остановлена пользователем"));}
                    return Ok(true);
                }
            }
        }
    }
}

fn decode_pending(pending: &mut Vec<u8>, bytes: &[u8], done: bool) -> String {
    pending.extend_from_slice(bytes);
    let mut text = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(s) => {
                text.push_str(s);
                pending.clear();
                break;
            }
            Err(error) => {
                let count = error.valid_up_to();
                text.push_str(std::str::from_utf8(&pending[..count]).expect("checked bytes"));
                let skip = error
                    .error_len()
                    .or_else(|| done.then_some(pending.len() - count));
                let Some(skip) = skip else {
                    pending.drain(..count);
                    break;
                };
                text.push('\u{fffd}');
                pending.drain(..count + skip);
            }
        }
    }
    text
}

pub(crate) async fn run<Fut>(
    command: &str,
    cwd: &Path,
    timeout: u64,
    cancelled: impl Fn() -> bool,
    mut emit: impl FnMut(&'static str, String) -> Fut,
    trace: impl Fn(&'static str, Option<u32>),
) -> Result<Value, TurnError>
where
    Fut: Future<Output = Result<(), TurnError>> + Send,
{
    if cancelled() {
        return Err(TurnError::model(
            "MODEL_CANCELLED",
            "Команда остановлена пользователем",
        ));
    }
    trace("spawn_attempt", None);
    let mut child = make(command, cwd)
        .spawn()
        .inspect_err(|_| trace("spawn_failed", None))?;
    let pid = child.id();
    trace("spawn_result", pid);
    let mut out = child
        .stdout()
        .take()
        .ok_or_else(|| TurnError::message("child stdout unavailable"))?;
    let mut err = child
        .stderr()
        .take()
        .ok_or_else(|| TurnError::message("child stderr unavailable"))?;
    let (mut output, mut stdout_pending, mut stderr_pending) = (String::new(), vec![], vec![]);
    let (mut ob, mut eb) = ([0u8; 8192], [0u8; 8192]);
    let (mut out_open, mut err_open) = (true, true);
    let mut bytes = 0;
    let mut failure = None;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let timeout = timeout.clamp(30, 900);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
    while out_open || err_open {
        let (kind, piece) = tokio::select! {
            read=out.read(&mut ob),if out_open=>{
                let n=match read{Ok(n)=>n,Err(e)=>{failure=Some(e.to_string());break;}};
                out_open=n>0;bytes+=n;("stdout",decode_pending(&mut stdout_pending,&ob[..n],!out_open))
            }
            read=err.read(&mut eb),if err_open=>{
                let n=match read{Ok(n)=>n,Err(e)=>{failure=Some(e.to_string());break;}};
                err_open=n>0;bytes+=n;("stderr",decode_pending(&mut stderr_pending,&eb[..n],!err_open))
            }
            _=tick.tick()=>{
                if cancelled(){failure=Some("Команда остановлена пользователем".into());break;}
                if tokio::time::Instant::now()>=deadline{failure=Some(format!("Превышено время команды: {timeout} секунд. Сборка не считается завершённой."));break;}
                continue;
            }
        };
        if output.is_empty() && !piece.is_empty() {
            trace(
                if kind == "stdout" {
                    "first_stdout"
                } else {
                    "first_stderr"
                },
                pid,
            );
        }
        if bytes >= 200_000 {
            failure = Some("Вывод превысил 200 КБ".into());
            break;
        }
        if !piece.is_empty() {
            output.push_str(&piece);
            // A disconnected or backpressured terminal must not keep the
            // owned process alive after the deadline or cancellation.
            let stopped = async {
                loop {
                    tick.tick().await;
                    if cancelled() {
                        return "Команда остановлена пользователем".into();
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return format!(
                            "Превышено время команды: {timeout} секунд. Сборка не считается завершённой."
                        );
                    }
                }
            };
            failure = tokio::select! {
                event=emit(kind,piece)=>event.err().map(|error| error.message),
                reason=stopped=>Some(reason),
            };
            if failure.is_some() {
                break;
            }
        }
    }
    let mut exit = None;
    while failure.is_none() && exit.is_none() {
        tokio::select! {
            status=child.wait()=>match status{Ok(s)=>exit=s.code(),Err(e)=>failure=Some(e.to_string())},
            _=tick.tick()=>{
                if cancelled(){failure=Some("Команда остановлена пользователем".into());}
                else if tokio::time::Instant::now()>=deadline{failure=Some(format!("Превышено время команды: {timeout} секунд. Сборка не считается завершённой."));}
                continue;
            }
        }
        break;
    }
    if failure.is_some() {
        if cancelled() {
            trace("cancel_observed", pid);
        }
        trace("terminate_attempt", pid);
        let _ = child.start_kill();
        match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
            Ok(Ok(_)) => trace("reaped", pid),
            _ => {
                trace("reap_failed", pid);
                return Err(TurnError::message(
                    "Shell process did not confirm termination",
                ));
            }
        }
    }
    if cancelled() {
        return Err(TurnError::model(
            "MODEL_CANCELLED",
            "Команда остановлена пользователем",
        ));
    }
    let tail = if output.chars().count() > 40_000 {
        let suffix = output
            .char_indices()
            .rev()
            .nth(39_999)
            .map(|(i, _)| i)
            .unwrap_or(0);
        &output[suffix..]
    } else {
        &output
    };
    Ok(json!({"exitCode":exit,"output":context::prefix(tail,40_000),"error":failure}))
}
