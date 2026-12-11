use super::{App, chats, generation, settings};
use futures_util::{StreamExt, stream};
use kvalah_agent::{
    runtime::TurnError,
    search,
    subagent::{self, Options, Task},
    tools::BatchCompletion,
    workspace::Workspace,
};
use kvalah_inference::provider::Provider;
use kvalah_scheduler::Workload;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct Executor {
    config: Value,
    device: String,
    limit: usize,
}

pub async fn complete(
    app: &App,
    mut request: Value,
    config: &Value,
    cancel: &CancellationToken,
) -> Result<BatchCompletion, TurnError> {
    let (preference, nodes) = app
        .devices
        .get()
        .ok_or_else(|| TurnError::message("Device registry unavailable"))?
        .task_snapshot()?;
    if preference["enabled"] != true {
        return Err(TurnError::message("Task distribution is disabled."));
    }
    let mut config = config.clone();
    let mut label = "local".to_owned();
    let mut remote = false;
    if let Some(devices) = app.devices.get() {
        for node in nodes
            .iter()
            .filter(|v| v["enabled"] != false && v["tasks"] != false)
            .take(8)
        {
            if cancel.is_cancelled() {
                return Err(TurnError::model(
                    "MODEL_CANCELLED",
                    app.text("srv.replyStopped"),
                ));
            }
            let Some(id) = node["id"].as_str() else {
                continue;
            };
            if let Ok(peer) = devices
                .generation_target(id, config["model"].as_str().unwrap_or_default())
                .await
            {
                config["model"] = peer["model"].clone();
                config["_runtimePeer"] = peer;
                label = node["name"].as_str().unwrap_or(id).into();
                remote = !config["_runtimePeer"]["token"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty();
                break;
            }
        }
    }
    if config.get("_runtimePeer").is_none() && preference["localParallel"].as_u64() == Some(0) {
        return Err(TurnError::message(
            "No device is ready for batch completion.",
        ));
    }
    request["model"] = config["model"].clone();
    request["responseTimeoutMinutes"] = config["modelResponseTimeoutMinutes"].clone();
    let endpoint = settings::endpoint(&config);
    let base = endpoint.base.clone();
    let provider = Provider::open(endpoint).map_err(|_| TurnError::message("Invalid provider"))?;
    let mut permit = if remote {
        None
    } else {
        generation::provider_permit(app, &base, &provider, cancel, Workload::AgentTask)
            .await
            .map_err(|error| TurnError::message(error.message(app)))?
    };
    let (send, mut receive) = tokio::sync::mpsc::channel::<Value>(8);
    let output = async {
        let mut content = String::new();
        let mut reason = "stop".to_owned();
        while let Some(event) = receive.recv().await {
            if event["type"] == "content" {
                let text = event["text"].as_str().unwrap_or_default();
                if content.len().saturating_add(text.len()) > 1 << 20 {
                    return Err(TurnError::message("Batch reply exceeded the size limit."));
                }
                content.push_str(text);
            } else if event["type"] == "done" {
                reason = event["reason"].as_str().unwrap_or("stop").into();
            }
        }
        Ok(BatchCompletion {
            device: label,
            content,
            reason,
        })
    };
    let (result, output) = tokio::join!(
        generation::generate_owned(&provider, &request, cancel, send, permit.as_mut()),
        output
    );
    let (result, dispatch) = result.map_err(|error| TurnError::message(error.message(app)))?;
    generation::release_provider(permit, &provider, dispatch)
        .await
        .map_err(|error| TurnError::message(error.message(app)))?;
    let minutes = config["modelResponseTimeoutMinutes"].as_u64().unwrap_or(10) as u32;
    result
        .map_err(|error| TurnError::message(super::ApiError::model(error, minutes).message(app)))?;
    output
}

pub async fn run(
    app: &App,
    project: &Path,
    call: &Value,
    config: &Value,
    cancel: &CancellationToken,
) -> Result<Value, TurnError> {
    let name = call["function"]["name"].as_str().unwrap_or("");
    let args = &call["function"]["arguments"];
    let batch = name == "batch_files";
    let mut tasks = Vec::new();
    if batch {
        if args["mode"] == "edit" {
            return Err(TurnError::message(
                "Native batch edit is not available for this workspace.",
            ));
        }
        if let Some(files) = args["files"].as_array() {
            for name in files.iter().filter_map(Value::as_str).take(300) {
                if !tasks.iter().any(|task: &Value| task["title"] == name) {
                    tasks.push(
                        json!({"title":name,"instruction":args["instruction"],"files":[name]}),
                    );
                }
            }
        }
        if let Some(pattern) = args["pattern"].as_str().filter(|s| !s.trim().is_empty()) {
            let files = search::find(&Workspace::open(project)?, Path::new("."), pattern, 300)?;
            for file in files["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if tasks.len() >= 300 {
                    break;
                }
                if !tasks.iter().any(|task| task["title"] == file) {
                    tasks.push(
                        json!({"title":file,"instruction":args["instruction"],"files":[file]}),
                    );
                }
            }
        }
    } else {
        tasks.extend(
            args["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .take(8)
                .filter(|task| {
                    task["instruction"]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty())
                })
                .cloned(),
        );
    }
    if tasks.is_empty() {
        return Err(TurnError::message("No eligible subtasks."));
    }
    let devices = app
        .devices
        .get()
        .ok_or_else(|| TurnError::message("No device registry"))?;
    let (options, nodes) = devices.task_snapshot()?;
    if options["enabled"] != true {
        return Err(TurnError::message("Task distribution is disabled."));
    }
    let model = config["model"].as_str().unwrap_or_default();
    let mut executors = Vec::new();
    for node in nodes
        .iter()
        .filter(|n| n["enabled"] != false && n["tasks"] != false)
        .take(8)
    {
        let Some(id) = node["id"].as_str() else {
            continue;
        };
        let target = tokio::select! {
            ()=cancel.cancelled()=>return Err(TurnError::model("MODEL_CANCELLED",app.text("srv.replyStopped"))),
            target=devices.generation_target(id,model)=>target,
        };
        if let Ok(target) = target {
            let mut remote = config.clone();
            remote["model"] = target["model"].clone();
            remote["_runtimePeer"] = target;
            executors.push(Executor {
                config: remote,
                device: node["name"].as_str().unwrap_or(id).to_owned(),
                limit: node["maxParallel"].as_u64().unwrap_or(1).clamp(1, 8) as usize,
            });
        }
    }
    let local = options["localParallel"].as_u64().unwrap_or(1).min(4) as usize;
    if local > 0 {
        let mut config = config.clone();
        config
            .as_object_mut()
            .expect("configuration")
            .remove("_runtimePeer");
        executors.push(Executor {
            config,
            device: "local".into(),
            limit: local,
        })
    }
    if executors.is_empty() {
        return Err(TurnError::message(
            "No device has a verified model for these subtasks.",
        ));
    }
    // Each slot owns its own queue. Tasks are assigned in input order, and the
    // result order is reconstructed independently of the completion order.
    let slots: Vec<_> = executors
        .into_iter()
        .flat_map(|run| std::iter::repeat_n(run.clone(), run.limit))
        .take(16)
        .collect();
    let mut assignments = vec![Vec::new(); slots.len()];
    for (index, task) in tasks.into_iter().enumerate() {
        assignments[index % slots.len()].push((index, task));
    }
    let mut queued = stream::iter(slots.into_iter().zip(assignments).map(
        |(executor, tasks)| async move {
            let mut done = Vec::new();
            for (index, task) in tasks {
                if cancel.is_cancelled() {
                    break;
                }
                done.push((
                    index,
                    execute(app, project, &executor, task, batch, cancel).await,
                ));
            }
            done
        },
    ))
    .buffer_unordered(16);
    let mut results = Vec::new();
    while let Some(mut finished) = queued.next().await {
        results.append(&mut finished);
    }
    if cancel.is_cancelled() {
        return Err(TurnError::model(
            "MODEL_CANCELLED",
            app.text("srv.replyStopped"),
        ));
    }
    results.sort_by_key(|(index, _)| *index);
    let mut summary = BTreeMap::<String, usize>::new();
    let rows = results
        .into_iter()
        .map(|(_, result)| {
            if let Some(device) = result["device"].as_str() {
                *summary.entry(device.into()).or_default() += 1;
            }
            result
        })
        .collect::<Vec<_>>();
    Ok(if batch {
        json!({"mode":"report","devices":summary,"files":rows})
    } else {
        json!({"devices":summary,"tasks":rows})
    })
}

async fn execute(
    app: &App,
    project: &Path,
    slot: &Executor,
    task: Value,
    batch: bool,
    cancel: &CancellationToken,
) -> Value {
    let title = chats::limit(
        task["title"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("Task"),
        120,
    );
    let instruction = chats::limit(task["instruction"].as_str().unwrap_or_default(), 4000);
    let files = task["files"]
        .as_array()
        .map_or(&[][..], |files| &files[..files.len().min(6)]);
    let result = async {
        let endpoint = settings::endpoint(&slot.config);
        let base = endpoint.base.clone();
        let provider =
            Provider::open(endpoint).map_err(|_| TurnError::message("Invalid provider"))?;
        let model = slot.config["model"].as_str().unwrap_or_default();
        let minutes = slot.config["modelResponseTimeoutMinutes"]
            .as_u64()
            .unwrap_or(10);
        let caps = provider
            .capabilities(model)
            .await
            .map_err(|_| TurnError::message("Provider information unavailable"))?;
        let remote = !slot.config["_runtimePeer"]["token"]
            .as_str()
            .unwrap_or_default()
            .is_empty();
        subagent::run_task(
            project,
            Task {
                title,
                instruction,
                files,
            },
            Options {
                model,
                native: caps.iter().any(|cap| cap == "tools"),
                context: slot.config["context"].as_u64().unwrap_or(16384) as usize,
                response_minutes: minutes,
                max_steps: 6,
            },
            |input, output| {
                let provider = &provider;
                let base = &base;
                async move {
                    let mut permit = if remote {
                        None
                    } else {
                        generation::provider_permit(
                            app,
                            base,
                            provider,
                            cancel,
                            Workload::AgentTask,
                        )
                        .await
                        .map_err(|e| TurnError::message(e.message(app)))?
                    };
                    let (result, dispatch) = generation::generate_owned(
                        provider,
                        &input,
                        cancel,
                        output,
                        permit.as_mut(),
                    )
                    .await
                    .map_err(|e| TurnError::message(e.message(app)))?;
                    generation::release_provider(permit, provider, dispatch)
                        .await
                        .map_err(|e| TurnError::message(e.message(app)))?;
                    result.map_err(|e| {
                        TurnError::message(super::ApiError::model(e, minutes as u32).message(app))
                    })
                }
            },
            || cancel.is_cancelled(),
        )
        .await
    }
    .await;
    match (batch, result) {
        (true, Ok(report)) => {
            json!({"path":title,"device":slot.device,"answer":chats::limit(report.text.trim(),1500)})
        }
        (false, Ok(report)) => {
            json!({"title":title,"device":slot.device,"report":chats::limit(&report.text,4000),"toolCalls":report.tool_calls})
        }
        (true, Err(error)) => json!({"path":title,"status":"error","reason":error.message}),
        (false, Err(error)) => json!({"title":title,"error":error.message}),
    }
}
