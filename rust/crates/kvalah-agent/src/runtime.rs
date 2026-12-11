//! The Rust turn state machine. Hosts provide authorized tools, transport and storage.
use crate::{
    context,
    journal::{Journal, Outcome},
    toolcalls,
};
use kvalah_core::Sha256Digest;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    io,
    sync::LazyLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc::{self, Sender};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToolMode {
    Chat,
    Native,
    Text,
}

pub struct TurnConfig {
    pub model: String,
    pub local_gguf: bool,
    pub context: usize,
    pub max_steps: usize,
    pub tool_mode: ToolMode,
    pub tools: Vec<Value>,
    pub temperature: f64,
    pub thinking: Option<bool>,
    pub response_minutes: u64,
    pub ratio: f64,
}

#[derive(Debug)]
pub struct TurnError {
    pub code: Option<String>,
    pub message: String,
}

impl TurnError {
    pub fn model(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: Some(code.into()),
            message: message.into(),
        }
    }
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }
    fn cancelled(host: &impl TurnHost) -> Self {
        Self::model("MODEL_CANCELLED", host.text("srv.replyStopped"))
    }
}
impl std::fmt::Display for TurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for TurnError {}
impl From<io::Error> for TurnError {
    fn from(error: io::Error) -> Self {
        Self::message(error.to_string())
    }
}

pub trait TurnHost {
    fn next_id(&self) -> String;
    fn cancelled(&self) -> bool;
    fn generate(
        &self,
        request: Value,
        output: Sender<Value>,
    ) -> impl Future<Output = Result<(), TurnError>> + Send;
    fn execute(
        &mut self,
        call: &Value,
        chat: &mut Value,
    ) -> impl Future<Output = Result<Value, TurnError>> + Send;
    fn persist(&self, chat: &Value) -> impl Future<Output = Result<(), TurnError>> + Send;
    fn emit(&self, event: Value) -> impl Future<Output = Result<(), TurnError>> + Send;
    fn publish_workflow(&self, _chat: &mut Value) -> io::Result<()> {
        Ok(())
    }
    fn finish(&self) -> impl Future<Output = Result<(), TurnError>> + Send {
        std::future::ready(Ok(()))
    }
    fn forget_read(&mut self, _path: Option<&str>) {}
    fn timing(&self, _phase: &str, _elapsed: Duration) {}
    fn text(&self, key: &str) -> String {
        match key {
            "status.preparing" => "Готовлю запрос…",
            "status.analyzing" => "Анализирую результат…",
            "srv.toolsDisabled" => "В режиме чата инструменты недоступны.",
            "srv.streamBroken" => "Поток ответа прерван.",
            "srv.replyStopped" => "Генерация остановлена.",
            "srv.lengthRetry" => "Ответ достиг ограничения длины. Продолжаю меньшими шагами.",
            "srv.lengthPaused" => "Достигнуто ограничение длины ответа.",
            "srv.toolCallMalformed" => "Исправляю формат вызова инструмента.",
            "srv.toolCallMissing" => "Модель пропустила вызов инструмента.",
            "srv.deniedStop" => "Задача остановлена после отказа в доступе.",
            "srv.repeatedStop" => "Задача остановлена после повторяющейся ошибки.",
            "srv.stepLimit" => "Агент достиг предела в {n} шагов.",
            "done.completed" => "Задача завершена.",
            "srv.notVerified" => "Для завершения задачи нужна успешная проверка текущей ревизии.",
            _ => key,
        }
        .into()
    }
    fn text_count(&self, key: &str, n: usize) -> String {
        self.text(key).replace("{n}", &n.to_string())
    }
    fn supports_tool_schema(&self) -> bool {
        false
    }
    fn stop_provider_output(&self) {}
}

const OUTPUT_RECORD_LIMIT: usize = 12 << 20;
const OUTPUT_METADATA_RESERVE: usize = 512 << 10;
const TOOL_RECORD_RESERVE: usize = 1 << 20;
const ABANDONED_OUTPUT_BYTES: usize = 2 << 20;
const ABANDONED_OUTPUT_TIME: Duration = Duration::from_secs(3);

struct Bytes(usize);
impl io::Write for Bytes {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(data.len());
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encoded_bytes(value: &impl serde::Serialize) -> usize {
    let mut counter = Bytes(0);
    serde_json::to_writer(&mut counter, value).expect("a JSON value is serializable");
    counter.0
}

fn output_limit() -> TurnError {
    TurnError::model(
        "HISTORY_OUTPUT_LIMIT",
        "The model reached the readable history limit.",
    )
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn messages(chat: &mut Value) -> &mut Vec<Value> {
    if !chat["messages"].is_array() {
        chat["messages"] = json!([]);
    }
    chat["messages"].as_array_mut().expect("array set")
}

fn key(call: &Value, cwd: &str) -> String {
    Sha256Digest::from_bytes(
        Sha256::digest(
            json!({"cwd":cwd,"name":call["function"]["name"],"args":call["function"]["arguments"]})
                .to_string(),
        )
        .into(),
    )
    .to_string()
}

fn journal(chat: &Value) -> Journal {
    Journal {
        memory: chat["taskMemory"].as_array().cloned().unwrap_or_default(),
        epoch: chat["taskEpoch"].as_u64().unwrap_or(0),
    }
}

fn present(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        _ => true,
    }
}

fn record(chat: &mut Value, call: &Value, cwd: &str, key: &str, result: &Value) -> io::Result<()> {
    let f = &call["function"];
    let name = f["name"].as_str().unwrap_or("unknown");
    let failed = ["error", "denied", "blocked"]
        .iter()
        .any(|key| present(&result[key]))
        || result["passed"] == false
        || result["exitCode"].as_i64().is_some_and(|c| c != 0);
    let changed = match name {
        "create_project" => true,
        "write_file" | "edit_file" | "append_file" | "apply_patch" => {
            !present(&result["unchanged"])
        }
        "run_shell" => !present(&result["autoApproved"]),
        _ => false,
    };
    let text = result.to_string();
    let outcome: Outcome = serde_json::from_value(json!({
        "key":key,"name":name,"args":context::prefix(&f["arguments"].to_string(),1000),"cwd":cwd,
        "failed":failed,"changed":changed,"time":now(),"result":context::prefix(&text,1800)
    }))?;
    let updated = journal(chat).record(outcome);
    for (name, value) in updated.as_object().expect("journal update is object") {
        chat[name] = value.clone();
    }
    if name == "run_shell" {
        let command = f["arguments"]["command"].as_str().unwrap_or("").trim();
        if command.ends_with("--version") {
            if !chat["environmentFacts"].is_object() {
                chat["environmentFacts"] = json!({});
            }
            chat["environmentFacts"][command] =
                json!({"available":!failed,"result":context::prefix(&text,700)});
        }
    }
    Ok(())
}

fn check_cancel(host: &impl TurnHost) -> Result<(), TurnError> {
    if host.cancelled() {
        Err(TurnError::cancelled(host))
    } else {
        Ok(())
    }
}

async fn persist(host: &impl TurnHost, chat: &Value) -> Result<(), TurnError> {
    if encoded_bytes(chat) > crate::store::READ_LIMIT as usize {
        return Err(output_limit());
    }
    let begin = Instant::now();
    let result = host.persist(chat).await;
    host.timing("persistence", begin.elapsed());
    result
}

fn append_text(target: &mut Value, part: &str) -> io::Result<()> {
    if !target.is_string() {
        *target = Value::String(String::new());
    }
    let Value::String(full) = target else {
        unreachable!("string assigned");
    };
    full.push_str(part);
    Ok(())
}

async fn receive_reply(
    chat: &mut Value,
    assistant: usize,
    request: Value,
    host: &impl TurnHost,
) -> Result<(Value, Vec<Value>), TurnError> {
    let (sender, mut events) = mpsc::channel::<Value>(8);
    let mut available =
        (OUTPUT_RECORD_LIMIT - OUTPUT_METADATA_RESERVE).saturating_sub(encoded_bytes(chat));
    let pump = async move {
        let mut calls = vec![];
        let mut stop = None;
        let mut drain = None;
        let mut discarded = 0usize;
        loop {
            let event = if let Some(deadline) = drain {
                match tokio::time::timeout_at(deadline, events.recv()).await {
                    Ok(event) => event,
                    Err(_) => {
                        host.stop_provider_output();
                        return Err(output_limit());
                    }
                }
            } else {
                events.recv().await
            };
            let Some(event) = event else {
                break;
            };
            if drain.is_some() {
                if event["type"] == "done" {
                    break;
                }
                discarded = discarded.saturating_add(encoded_bytes(&event));
                if discarded > ABANDONED_OUTPUT_BYTES {
                    host.stop_provider_output();
                    return Err(output_limit());
                }
                continue;
            }
            let current = &mut messages(chat)[assistant];
            match event["type"].as_str() {
                Some("output_limit") => {
                    current["partial"] = json!(true);
                    drain = Some(tokio::time::Instant::now() + ABANDONED_OUTPUT_TIME);
                }
                Some(kind @ ("content" | "thinking")) => {
                    let Some(text) = event["text"].as_str() else {
                        continue;
                    };
                    let cost = encoded_bytes(&text).saturating_sub(2);
                    if cost > available {
                        current["partial"] = json!(true);
                        // The reply has stopped growing. A nearby upstream
                        // terminal frame can still prove execution quiescence.
                        drain = Some(tokio::time::Instant::now() + ABANDONED_OUTPUT_TIME);
                        continue;
                    }
                    available -= cost;
                    append_text(&mut current[kind], text)?;
                    let event_type = if kind == "content" {
                        "delta"
                    } else {
                        "thinking"
                    };
                    host.emit(json!({"type":event_type,"id":current["id"],"text":text}))
                        .await?;
                }
                Some("tool_calls") => {
                    if let Some(rows) = event["calls"].as_array() {
                        let cost = encoded_bytes(rows).saturating_add(8192);
                        if cost > available {
                            current["partial"] = json!(true);
                            drain = Some(tokio::time::Instant::now() + ABANDONED_OUTPUT_TIME);
                            continue;
                        }
                        available -= cost;
                        calls.extend(
                            rows.iter()
                                .take(256usize.saturating_sub(calls.len()))
                                .cloned(),
                        );
                    }
                }
                Some("done") => stop = Some(event),
                _ => {}
            }
        }
        if drain.is_some() {
            return Err(output_limit());
        }
        Ok::<_, TurnError>(stop.map(|e| (e, calls)))
    };
    let generation = async {
        let begin = Instant::now();
        let result = host.generate(request, sender).await;
        host.timing("provider_calls", begin.elapsed());
        result
    };
    let (generation, output) = tokio::join!(generation, pump);
    let output = output?;
    generation?;
    output
        .ok_or_else(|| TurnError::model("MODEL_STREAM_INTERRUPTED", host.text("srv.streamBroken")))
}

fn provider_message(assistant: &Value) -> Value {
    let mut value = json!({"id":assistant["id"],"role":"assistant","content":assistant["content"]});
    if let Some(calls) = assistant.get("tool_calls") {
        value["tool_calls"] = calls.clone();
    }
    value
}

async fn notice(host: &impl TurnHost, key: &str) -> Result<(), TurnError> {
    host.emit(json!({"type":"warning","text":host.text(key)}))
        .await
}

fn canonical_calls(calls: Vec<Value>, tools: &[Value], host: &impl TurnHost) -> Vec<Value> {
    calls
        .into_iter()
        .take(256)
        .map(|raw| {
            let mut call = match toolcalls::normalize_call(&raw, tools) {
                Ok(value) => value,
                Err(error) => {
                    let mut rejected = raw.as_object().map(|_| raw.clone()).unwrap_or(json!({}));
                    if !rejected["function"].is_object() {
                        rejected["function"] = json!({});
                    }
                    if !rejected["function"]["name"].is_string() {
                        rejected["function"]["name"] = json!("unknown");
                    }
                    rejected["validationError"] = json!(error.to_string());
                    rejected
                }
            };
            if call["id"].as_str().is_none_or(str::is_empty) {
                call["id"] = json!(host.next_id());
            }
            call
        })
        .collect()
}

enum TurnEnd {
    Ordinary(&'static str),
    Verified {
        result_event: Value,
        prior_workflow: Value,
        prior_memory: Option<Value>,
        assistant: usize,
    },
}

fn verified_finish(previous: &Value, current: &Value, result: &Value) -> bool {
    previous["id"].as_str().is_some_and(|id| !id.is_empty())
        && previous["revision"].is_u64()
        && previous["phase"] != "completed"
        && current["id"] == previous["id"]
        && current["revision"] == previous["revision"]
        && current["phase"] == "completed"
        && result["completed"] == true
        && !["error", "denied", "blocked"]
            .iter()
            .any(|k| present(&result[k]))
}

async fn call_tools(
    chat: &mut Value,
    history: &mut Vec<Value>,
    calls: Vec<Value>,
    assistant: usize,
    host: &mut impl TurnHost,
) -> Result<Option<TurnEnd>, TurnError> {
    let mut stop = None;
    for (index, call) in calls.into_iter().enumerate() {
        check_cancel(host)?;
        let id = host.next_id();
        let f = &call["function"];
        let name = f["name"].as_str().unwrap_or("unknown");
        if encoded_bytes(chat)
            .saturating_add(encoded_bytes(&call).saturating_mul(2))
            .saturating_add(TOOL_RECORD_RESERVE)
            > OUTPUT_RECORD_LIMIT - OUTPUT_METADATA_RESERVE
        {
            messages(chat)[assistant]["partial"] = json!(true);
            if let Some(offered) = messages(chat)[assistant]["tool_calls"].as_array_mut() {
                offered.truncate(index);
            }
            return Err(output_limit());
        }
        let mut skipped = false;
        let mut verified = None;
        let mut prior_memory = None;
        let result = if stop.is_some() || index >= 6 {
            skipped = true;
            let reason = match stop {
                Some("denied") => "Не выполнено: предыдущее действие было отклонено.",
                Some(_) => "Не выполнено: предыдущее действие было заблокировано.",
                None => {
                    "Не выполнено: не более 6 действий за шаг. Повтори оставшиеся вызовы следующим шагом."
                }
            };
            json!({"skipped":true,"reason":reason})
        } else {
            host.emit(
                json!({"type":"tool","id":id,"name":name,"args":f["arguments"],"status":"running"}),
            )
            .await?;
            let cwd = chat["project"]["path"].as_str().unwrap_or("").to_owned();
            let identity = key(&call, &cwd);
            let result = if journal(chat).blocked(&identity) {
                stop = Some("repeated_error");
                json!({"blocked":true,"error":"Две одинаковые попытки уже завершились ошибкой без изменения проекта. Повтор остановлен. Изучите предыдущую ошибку и измените подход."})
            } else if let Some(e) = call["validationError"].as_str() {
                json!({"error":e})
            } else {
                let begin = Instant::now();
                let previous = (name == "finish_task").then(|| chat["workflow"].clone());
                let execution = host.execute(&call, chat).await;
                host.timing("tool_execution", begin.elapsed());
                if let Some(previous) = previous {
                    if execution
                        .as_ref()
                        .is_ok_and(|result| verified_finish(&previous, &chat["workflow"], result))
                    {
                        verified = Some(previous);
                    } else {
                        chat["workflow"] = previous;
                    }
                }
                match execution {
                    Ok(result) => result,
                    Err(error) if host.cancelled() => return Err(error),
                    Err(error) => json!({"error":error.message}),
                }
            };
            if verified.is_some() {
                prior_memory = chat.get("taskMemory").cloned();
            }
            record(chat, &call, &cwd, &identity, &result)?;
            if present(&result["denied"]) {
                stop = Some("denied");
            }
            result
        };
        let mut row = json!({"id":id,"role":"tool","tool_name":name,"tool_call_id":call["id"],"content":result.to_string(),"time":now()});
        if skipped {
            row["skipped"] = json!(true);
        }
        history.push(json!({"role":"tool","tool_name":name,"tool_call_id":call["id"],"content":row["content"]}));
        messages(chat).push(row);
        let result_event = json!({"type":"tool_result","id":id,"result":result});
        if let Some(prior_workflow) = verified {
            if let Some(offered) = messages(chat)[assistant]["tool_calls"].as_array_mut() {
                offered.truncate(index + 1);
            }
            // The receipt, workflow, assistant summary and terminal status
            // are published together after the model lease has been released.
            return Ok(Some(TurnEnd::Verified {
                result_event,
                prior_workflow,
                prior_memory,
                assistant,
            }));
        }
        persist(host, chat).await?;
        if !skipped {
            host.emit(result_event).await?;
        }
    }
    Ok(stop.map(TurnEnd::Ordinary))
}

async fn steps(
    chat: &mut Value,
    mut history: Vec<Value>,
    config: &TurnConfig,
    host: &mut impl TurnHost,
) -> Result<TurnEnd, TurnError> {
    static FALSE_DENIAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)нет доступа к файловой|не могу (?:напрямую )?(?:создавать|создать|выполнять команды)|cannot (?:create files|execute commands)").unwrap()
    });
    let tool_mode = config.tool_mode;
    let budget = if config.local_gguf && tool_mode == ToolMode::Chat {
        context::TokenBudget::managed_chat(config.context)
    } else {
        context::TokenBudget::standard(config.context)
    };
    let offered = if tool_mode == ToolMode::Native {
        config.tools.as_slice()
    } else {
        &[]
    };
    let names = toolcalls::names(&config.tools);
    let mut repairs = 0;
    let mut length_retries = 0;
    let mut force_format = false;
    let mut short_reply = false;
    let mut previous_text_action = None;
    let max_steps = config.max_steps.clamp(1, 60);
    for step in 0..max_steps {
        check_cancel(host)?;
        if encoded_bytes(chat) >= OUTPUT_RECORD_LIMIT - OUTPUT_METADATA_RESERVE {
            return Err(output_limit());
        }
        host.emit(json!({"type":"status","step":step+1,"text":host.text(if step==0{"status.preparing"}else{"status.analyzing"})})).await?;
        let context_begin = Instant::now();
        let compact = context::compact_with_budget(
            &history,
            config.context,
            offered,
            chat,
            config.ratio,
            budget,
        )?;
        for path in compact.truncated_reads {
            host.forget_read(path.as_deref());
        }
        let messages_for_model = if tool_mode == ToolMode::Text {
            toolcalls::to_text(&compact.messages)
        } else {
            compact.messages
        };
        host.timing("context_preparation", context_begin.elapsed());
        let max_tokens = budget.predicted;
        let mut request = json!({"model":config.model,"messages":messages_for_model,"tools":offered,
            "responseTimeoutMinutes":config.response_minutes,
            "options":{"context":config.context,"maxTokens":if short_reply {max_tokens.min(512)} else {max_tokens},"temperature":config.temperature}});
        short_reply = false;
        if let Some(think) = config.thinking {
            request["think"] = json!(think);
        }
        if force_format && host.supports_tool_schema() {
            request["format"] = json!({"type":"object","properties":{"name":{"type":"string","enum":names},"arguments":{"type":"object"}},"required":["name","arguments"]});
        }
        force_format = false;
        let assistant = json!({"id":host.next_id(),"role":"assistant","content":"","thinking":"","time":now(),"model":config.model});
        let i = messages(chat).len();
        messages(chat).push(assistant.clone());
        host.emit(json!({"type":"assistant","message":assistant}))
            .await?;
        let (done, mut calls) = receive_reply(chat, i, request, host).await?;
        check_cancel(host)?;
        let row = &mut messages(chat)[i];
        let stats = &done["stats"];
        let rate = stats["tokens"]
            .as_f64()
            .zip(stats["evalSeconds"].as_f64())
            .and_then(|(n, s)| (n > 0.0 && s > 0.0).then_some((n / s * 10.0).round() / 10.0));
        row["stats"] = json!({"tokens":stats["tokens"],"tps":rate,"promptTokens":stats["promptTokens"],"seconds":(stats["seconds"].as_f64().unwrap_or(0.0)*10.0).round()/10.0,"context":config.context});
        host.emit(json!({"type":"stats","id":row["id"],"stats":row["stats"]}))
            .await?;
        if done["reason"] == "length" {
            row["truncated"] = json!(true);
            if tool_mode == ToolMode::Chat {
                history.push(provider_message(row));
            }
            let retries = if tool_mode == ToolMode::Text { 1 } else { 2 };
            let retry = !config.local_gguf || config.context >= 2048;
            if retry && length_retries < retries && step + 1 < max_steps {
                length_retries += 1;
                short_reply = tool_mode == ToolMode::Text;
                notice(host, "srv.lengthRetry").await?;
                let continuation = if tool_mode == ToolMode::Chat {
                    "Continue the previous answer from where it ended. Keep the same language and format."
                } else {
                    "No action from that response was executed. Choose the next single action, returning only its tool call. If no action is needed, give a short answer. Use focused edits or smaller writes."
                };
                history.push(json!({"role":"user","synthetic":true,
                    "content":format!("Your previous answer reached the generation limit. {continuation}")}));
                continue;
            }
            notice(host, "srv.lengthPaused").await?;
            return Ok(TurnEnd::Ordinary("length"));
        }
        let mut malformed = false;
        if tool_mode != ToolMode::Chat && calls.is_empty() {
            let parsed = toolcalls::parse_text(row["content"].as_str().unwrap_or(""), &names);
            malformed = parsed.malformed;
            if !(parsed.calls.is_empty() || tool_mode == ToolMode::Text && malformed) {
                calls = parsed.calls;
                row["content"] = json!(parsed.cleaned);
                host.emit(json!({"type":"content","id":row["id"],"text":row["content"]}))
                    .await?;
            }
        }
        if calls.is_empty() {
            let content = row["content"].as_str().unwrap_or("");
            history.push(provider_message(row));
            if tool_mode != ToolMode::Chat
                && repairs < 2
                && (malformed || FALSE_DENIAL.is_match(content))
            {
                repairs += 1;
                force_format = malformed && tool_mode == ToolMode::Text;
                notice(
                    host,
                    if malformed {
                        "srv.toolCallMalformed"
                    } else {
                        "srv.toolCallMissing"
                    },
                )
                .await?;
                let repair = if malformed {
                    "Your tool call could not be parsed. Reply with one tool call containing name and arguments."
                } else {
                    "You have real tools in this request. Call get_environment and respect any denial."
                };
                history.push(json!({"role":"user","synthetic":true,"content":repair}));
                continue;
            }
            return Ok(TurnEnd::Ordinary("completed"));
        }
        if tool_mode == ToolMode::Chat {
            return Err(TurnError::message(host.text("srv.toolsDisabled")));
        }
        let calls = canonical_calls(calls, &config.tools, host);
        if tool_mode == ToolMode::Text {
            let signature: Vec<_> = calls
                .iter()
                .map(|call| &call["function"])
                .cloned()
                .collect();
            let current = (
                journal(chat).epoch,
                chat["workflow"]["revision"].clone(),
                signature,
            );
            if previous_text_action.as_ref() == Some(&current) {
                notice(host, "srv.repeatedStop").await?;
                return Ok(TurnEnd::Ordinary("repeated_error"));
            }
            previous_text_action = Some(current);
        }
        let offered_calls = json!(
            calls
                .iter()
                .map(|call| {
                    let mut clean = call.clone();
                    clean
                        .as_object_mut()
                        .expect("object")
                        .remove("validationError");
                    clean
                })
                .collect::<Vec<_>>()
        );
        if encoded_bytes(chat)
            .saturating_add(encoded_bytes(&offered_calls))
            .saturating_add(TOOL_RECORD_RESERVE + 128)
            > OUTPUT_RECORD_LIMIT - OUTPUT_METADATA_RESERVE
        {
            messages(chat)[i]["partial"] = json!(true);
            return Err(output_limit());
        }
        let row = &mut messages(chat)[i];
        row["tool_calls"] = offered_calls;
        history.push(provider_message(row));
        if let Some(end) = call_tools(chat, &mut history, calls, i, host).await? {
            if let TurnEnd::Ordinary(reason) = end {
                let label = if reason == "denied" {
                    "srv.deniedStop"
                } else {
                    "srv.repeatedStop"
                };
                messages(chat).push(json!({"id":host.next_id(),"role":"activity","content":host.text(label),"time":now(),"error":true}));
                notice(host, label).await?;
            }
            return Ok(end);
        }
    }
    host.emit(json!({"type":"warning","text":host.text_count("srv.stepLimit",max_steps)}))
        .await?;
    Ok(TurnEnd::Ordinary("step_limit"))
}

fn completion_summary(result: &Value, host: &impl TurnHost) -> String {
    let mut text = result["summary"].as_str().unwrap_or_default().to_owned();
    if text.trim().is_empty() {
        text = host.text("done.completed");
    }
    for item in result["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(
            result["artifacts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|artifact| artifact["exists"] == true)
                .filter_map(|artifact| artifact["path"].as_str()),
        )
    {
        text.push_str("\n\n- ");
        text.push_str(item);
    }
    text
}

fn discard_finish(
    chat: &mut Value,
    assistant: usize,
    prior_workflow: Value,
    prior_memory: Option<Value>,
) {
    messages(chat).pop();
    if let Some(calls) = messages(chat)[assistant]["tool_calls"].as_array_mut() {
        calls.pop();
        if calls.is_empty() {
            messages(chat)[assistant]
                .as_object_mut()
                .expect("assistant row")
                .remove("tool_calls");
        }
    }
    chat["workflow"] = prior_workflow;
    if let Some(memory) = prior_memory {
        chat["taskMemory"] = memory;
    } else if let Some(record) = chat.as_object_mut() {
        record.remove("taskMemory");
    }
    chat["taskStatus"] = json!("running");
}

async fn publish_workflow(host: &impl TurnHost, chat: &mut Value) {
    if chat["workflow"]["terminalReportPending"] == true
        && host.publish_workflow(chat).is_ok()
        && chat["workflow"]["terminalReportPending"] != true
        && persist(host, chat).await.is_err()
    {
        // The terminal record is durable. Retry this idempotent projection
        // when the profile is reopened if the acknowledgement was not saved.
        chat["workflow"]["terminalReportPending"] = json!(true);
    }
}

/// Run from an already-validated user message. Backend ownership includes persistence
/// and event ordering; renderer receives a terminal event after the record is saved.
pub async fn run(
    chat: &mut Value,
    history: Vec<Value>,
    config: &TurnConfig,
    host: &mut impl TurnHost,
) -> Result<String, TurnError> {
    if let Some(status) = chat.get("taskStatus").filter(|s| *s != "running") {
        chat["previousTaskStatus"] = status.clone();
    }
    chat["taskStatus"] = json!("running");
    persist(host, chat).await?;
    run_persisted(chat, history, config, host).await
}

/// Continue a turn whose running state and current workspace checkpoint have
/// already been published by the host.
pub async fn run_persisted(
    chat: &mut Value,
    history: Vec<Value>,
    config: &TurnConfig,
    host: &mut impl TurnHost,
) -> Result<String, TurnError> {
    if chat["taskStatus"] != "running" {
        return Err(io::Error::other("Agent turn was not prepared").into());
    }
    let begin = Instant::now();
    let end = steps(chat, history, config, host).await;
    let released = host.finish().await;
    host.timing("agent_loop_inclusive", begin.elapsed());
    chat["updated"] = json!(now());
    let final_state = match end {
        Ok(TurnEnd::Verified {
            result_event,
            prior_workflow,
            prior_memory,
            assistant,
        }) => {
            if let Err(error) = released.and_then(|()| check_cancel(host)) {
                discard_finish(chat, assistant, prior_workflow, prior_memory);
                Err(error)
            } else {
                let message = json!({"id":host.next_id(),"role":"assistant",
                    "content":completion_summary(&result_event["result"],host),"model":config.model,"time":now()});
                messages(chat).push(message.clone());
                chat["taskStatus"] = json!("completed");
                crate::workflow::mark_reports_pending(chat);
                if let Err(error) = persist(host, chat).await {
                    messages(chat).pop();
                    discard_finish(chat, assistant, prior_workflow, prior_memory);
                    Err(error)
                } else {
                    publish_workflow(host, chat).await;
                    // Delivery is best-effort once the durable receipt exists.
                    // The same completed record is available after reconnect.
                    let _ = host.emit(result_event).await;
                    let _ = host
                        .emit(json!({"type":"assistant","message":message}))
                        .await;
                    let _ = host.emit(json!({"type":"done","reason":"completed"})).await;
                    return Ok("completed".into());
                }
            }
        }
        Ok(TurnEnd::Ordinary(reason)) => released.map(|()| reason),
        Err(error) => Err(error),
    };
    match final_state {
        Ok(mut reason) => {
            if reason == "completed"
                && (chat["workflow"]["revision"].as_u64().unwrap_or(0) > 0
                    || chat["workflow"]["steps"]
                        .as_array()
                        .is_some_and(|steps| !steps.is_empty()))
                && chat["workflow"]["phase"] != "completed"
            {
                reason = "awaiting_verification";
                notice(host, "srv.notVerified").await?;
            }
            chat["taskStatus"] = json!(reason);
            persist(host, chat).await?;
            host.emit(json!({"type":"done","reason":reason})).await?;
            Ok(reason.into())
        }
        Err(error) => {
            let error = if host.cancelled() {
                TurnError::cancelled(host)
            } else {
                error
            };
            chat["taskStatus"] = json!(if error.code.as_deref() == Some("MODEL_CANCELLED") {
                "cancelled"
            } else {
                "error"
            });
            if chat["workflow"].is_object() {
                chat["workflow"]["phase"] = json!("blocked");
                chat["workflow"]["note"] = json!(error.message);
                crate::workflow::mark_reports_pending(chat);
            }
            if let Some(row) = messages(chat)
                .iter_mut()
                .rfind(|r| r["role"] == "assistant")
                && row["content"] == ""
                && row["tool_calls"].is_null()
            {
                row["error"] = json!(true);
            }
            let mut activity = json!({"id":host.next_id(),"role":"activity","content":error.message,"time":now(),"error":true});
            if let Some(code) = &error.code {
                activity["code"] = json!(code);
            }
            messages(chat).push(activity);
            persist(host, chat).await?;
            publish_workflow(host, chat).await;
            let _ = host
                .emit(json!({"type":"error","message":error.message,"code":error.code}))
                .await;
            Err(error)
        }
    }
}
