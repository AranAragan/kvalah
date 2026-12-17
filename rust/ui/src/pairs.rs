//! Explicit, isolated native preview. Only operator-supplied profiles can be selected.
mod engine;
use crate::{api, options};
use dioxus::prelude::*;
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    path::Path,
    time::Duration,
};

fn read(root: &Path, file: &str) -> Value {
    let path = root.join(file);
    if !path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() < 1024 * 1024)
    {
        return Value::Null;
    }
    std::fs::File::open(path)
        .ok()
        .and_then(|f| serde_json::from_reader(f.take(1024 * 1024)).ok())
        .unwrap_or_default()
}
fn matches_evaluation(result: &Value, scores: &Value) -> bool {
    let (Some(expected), Some(runs)) = (
        result["result"]["runs"].as_array(),
        scores["runs"].as_array(),
    ) else {
        return false;
    };
    let complete = |rows: &Value| {
        rows.as_array().is_some_and(|v| {
            v.len() == 864
                && v.iter().all(|row| {
                    row.as_array().is_some_and(|ids| {
                        (1..=4).contains(&ids.len())
                            && ids.iter().all(|id| id.as_u64().is_some_and(|n| n < 151936))
                    })
                })
        })
    };
    result["state"] == "completed"
        && scores["evaluator"] == "equal-length-fp16-v1"
        && scores["contract"].is_string()
        && scores["contract"] == result["result"]["contract"]
        && complete(&scores["targets"])
        && complete(&scores["base"])
        && !runs.is_empty()
        && runs.len() == expected.len()
        && runs.iter().zip(expected).all(|(run, trained)| {
            run["seed"].is_u64()
                && run["seed"] == trained["seed"]
                && run["child"].is_string()
                && run["child"] == trained["child"]
                && complete(&run["generated"])
                && complete(&run["reloaded"])
                && run["exact_reload"] == (run["generated"] == run["reloaded"])
        })
}
// Do not coerce missing host samples to zero or count a skipped slot as
// completed training. Old receipts may have no CUDA event stream.
fn training_metrics(result: &Value) -> Option<Value> {
    if result["state"] != "completed" {
        return None;
    }
    let mut processed = 0_u64;
    let mut fits = 0_u64;
    let mut gpu_us = 0_u64;
    let mut sampled = 0_u64;
    let mut wait_us = 0_u64;
    let mut replayed = 0_u64;
    for run in result["result"]["runs"].as_array()? {
        for r in run["rounds"].as_array()? {
            if r["replay"].as_bool()? {
                replayed += 1;
                continue;
            }
            for part in r["shards"].as_array()? {
                if part["skipped"] == true {
                    continue;
                }
                let n = part["step"].as_u64()?;
                if !(1..=48).contains(&n) || part["tokens"] != n * 16 {
                    return None;
                }
                processed = processed.checked_add(n * 8)?;
                fits += 1;
                let stamps = &part["_sample"]["stage_us"];
                wait_us =
                    wait_us.checked_add(stamps[2].as_u64()?.checked_sub(stamps[1].as_u64()?)?)?;
                let spans = part["spans"].as_array()?;
                if spans.len() != n as usize {
                    return None;
                }
                for s in spans {
                    if s[5].is_null() && s[6].is_null() {
                        continue;
                    }
                    gpu_us = gpu_us.checked_add(s[5].as_u64()?.checked_add(s[6].as_u64()?)?)?;
                    sampled += 1;
                }
            }
        }
    }
    let bytes = result["result"]["tls_bytes"]
        .as_array()?
        .iter()
        .try_fold(0_u64, |sum, p| {
            sum.checked_add(p[0].as_u64()?)?.checked_add(p[1].as_u64()?)
        })?;
    let wall = result["wall_ms"].as_u64()?;
    if wall == 0 || fits == 0 {
        return None;
    }
    Some(
        json!({"processed":processed,"fits":fits,"gpu_us":(sampled>0).then_some(gpu_us),"cuda_steps":sampled,
        "wait_us":wait_us,"replayed":replayed,"steps":processed/8,"bytes":bytes,
        "rate":1000.*processed as f64/wall as f64}),
    )
}
// Read enrollment metadata first. Never use an earlier report, label or
// public-job file to decide whether an experimental session is authorized.
fn experimental(root: &Path) -> bool {
    if ["engine02.json", "engine-consent-v2.json"]
        .iter()
        .any(|f| root.join(f).try_exists().unwrap_or(true))
    {
        return true;
    }
    read(root, "pair.json")["job"]["task"]
        .as_str()
        .is_some_and(|task| task.starts_with("engine01-") || task.starts_with("queue01-"))
}

async fn checked_view(index: usize) -> Value {
    let root = &options().pairs[index];
    if experimental(root) {
        let locked = || json!({"engine":{"guarded":true},"report":{"state":"blocked"},"revoked":root.join("revoked").exists()});
        if !cfg!(feature = "lab-engine") {
            return locked();
        }
        let Ok(session) = proof(index, "--engine-status").await else {
            return locked();
        };
        if let Some(scope) = session["scope"].as_str() {
            // Only status markers are exposed. Never deserialize the signed
            // transfer grant, packet, or stage transcript in the webview.
            if !matches!(
                scope,
                "en-resume-serve/2"
                    | "en-serve/2"
                    | "en-prefix/2"
                    | "en-pull/2"
                    | "en-resume-pull/2"
            ) {
                return locked();
            }
            let recovery = scope.starts_with("en-resume-");
            let finished = if recovery {
                "delivery-complete.json"
            } else if scope == "en-prefix/2" {
                "prefix.json"
            } else {
                "finished.json"
            };
            let started = if recovery {
                "supervisor.json"
            } else if scope == "en-prefix/2" {
                "pair.lock"
            } else {
                "opening.json"
            };
            let state = if root.join(finished).exists() {
                "recorded"
            } else if root.join(started).exists() {
                "inspect"
            } else {
                "ready"
            };
            return json!({"engine":{"delivery":true,"scope":scope,"expires":session["expires"]},
                "report":{"state":state,"job":{"task":"engine02","experiment":scope}}});
        }
        if root.join("engine02.json").exists() {
            return locked();
        }
    }
    tokio::task::spawn_blocking(move || view(&options().pairs[index]))
        .await
        .unwrap_or_default()
}
fn view(root: &Path) -> Value {
    let mut result = read(root, "result.json");
    if result.is_null() {
        result = json!({"state":"ready"});
    }
    if result["job"].is_null() {
        result["job"] = read(root, "public-job.json");
    }
    let engine = engine::profile(root);
    if result["job"].is_null() {
        result["job"] = engine["job"].clone();
    }
    let admitted = result["attempt"].is_string()
        && read(root, "admitted.json")["attempt"] == result["attempt"];
    let plan = read(root, "placement.json");
    let live = read(root, "progress.json");
    let stream = read(root, "stream.json");
    let waiting = read(root, "admission.json");
    let cohort = read(root, "cohort.json");
    let scores = read(root, "evaluation.json");
    let mut grades = Vec::new();
    if matches_evaluation(&result, &scores) {
        for run in scores["runs"].as_array().into_iter().flatten() {
            let exact = |field: &Value| {
                (240usize..752)
                    .filter(|i| field[*i].is_array() && field[*i] == scores["targets"][*i])
                    .count()
            };
            grades.push(json!({"seed":run["seed"],"base":exact(&scores["base"]),"exact":exact(&run["generated"]),"reload":run["exact_reload"]}));
        }
    }
    let stages=["prefix.json","suffix.json","train-local.json","train-peer.json"].map(|name|{
  let item=read(root,name);
  json!({"backend":item["backend"],"device":item["device"],"weights":item["weights"],"first":item["first"],"last":item["last_exclusive"],"loaded":item["_sample"]["free_bytes"],"dataset":item["dataset"]})
 });
    let rounds = ["round-0.json", "round-1.json"].map(|name| {
        let r = read(root, name);
        let nll = if let Some(batches) = r["grades"].as_array() {
            let (sum, n) = batches
                .iter()
                .filter(|b| {
                    b["outputs"][0]["index"]
                        .as_u64()
                        .is_some_and(|i| (48..64).contains(&i))
                })
                .fold((0.0, 0.0), |(s, n), b| {
                    let count = b["forced"]["tokens"].as_f64().unwrap_or_default();
                    (
                        s + b["forced"]["nll"].as_f64().unwrap_or_default() * count,
                        n + count,
                    )
                });
            if n > 0.0 { json!(sum / n) } else { Value::Null }
        } else {
            r["grades"]["validation"]["nll"].clone()
        };
        json!({"child":r["child"],"total_ms":r["round_ms"],"tokens":r["tokens"],"nll":nll})
    });
    json!({"engine":engine,"admitted":admitted,"admission":waiting,"cohort":cohort,"measured":training_metrics(&result),"grades":grades,"report":result,"plan":plan,"live":live,"stream":stream,"stages":stages,"rounds":rounds,
  "revoked":root.join("revoked").exists(),"withdrawn":root.join("source-revoked").exists()})
}
fn text(v: &Value) -> String {
    match v {
        Value::Null => "—".into(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}
fn mib(v: &Value) -> String {
    v.as_u64()
        .map(|n| format!("{:.1} MiB", n as f64 / 1048576.))
        .unwrap_or_else(|| "—".into())
}
fn seconds(v: &Value) -> String {
    v.as_f64()
        .map(|n| format!("{:.3} s", n / 1e6))
        .unwrap_or_else(|| "—".into())
}
fn short(v: &Value) -> String {
    v.as_str()
        .map(|s| s.chars().take(16).collect())
        .unwrap_or_else(|| "—".into())
}
fn service(index: usize, mode: &str) -> io::Result<tokio::process::Command> {
    let exe = std::env::current_exe()?;
    let mut cmd = tokio::process::Command::new(exe.with_file_name(api::binary(&exe)));
    cmd.arg(&options().pairs[index]).arg(mode);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    Ok(cmd)
}
// Only the enrolled Desktop can record revocation. A failed reply may
// follow a durable write, so repeat the same idempotent request once.
async fn request_stop(index: usize) -> bool {
    for _ in 0..2 {
        let Ok(mut cmd) = service(index, "--engine-stop") else {
            return false;
        };
        cmd.kill_on_drop(true);
        if matches!(tokio::time::timeout(Duration::from_secs(4),cmd.status()).await,Ok(Ok(status)) if status.success())
        {
            return true;
        }
    }
    false
}
async fn proof(index: usize, mode: &str) -> io::Result<Value> {
    let response = service(index, mode)?.output().await?;
    if !response.status.success() || response.stdout.len() > 65536 {
        return Err(io::Error::other("proof unavailable"));
    }
    Ok(serde_json::from_slice(&response.stdout)?)
}
#[component]
pub fn Console() -> Element {
    let mut previous = use_signal(|| Value::Null);
    let mut draft = use_signal(String::new);
    let mut selected = use_signal(|| 0usize);
    let mut active = use_signal(|| false);
    let mut mode = use_signal(|| true);
    let mut note = use_signal(String::new);
    let mut report = use_signal(|| Value::Null);
    let mut facts = use_signal(|| Value::Null);
    let mut reveal = use_signal(|| false);
    let mut running = use_signal(|| false);
    use_future(move || async move {
        loop {
            let i = *selected.peek();
            let update = checked_view(i).await;
            if i == *selected.peek() && *report.peek() != update {
                report.set(update);
            }
            if !facts.peek().is_null() {
                let value = proof(i, "--pair-proof")
                    .await
                    .unwrap_or_else(|_| json!({"status":"UNKNOWN","reason":"Access expired"}));
                if i == *selected.peek() && *facts.peek() != value {
                    facts.set(value);
                }
            }
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }
    });
    let index = selected();
    let root = &options().pairs[index];
    let mut value = report();
    if running()
        && value["engine"]["delivery"] != true
        && value["engine"]["guarded"] != true
        && value["report"]["attempt"] == previous()
    {
        value = json!({"report":{"state":"connecting","job":value["report"]["job"]},"engine":value["engine"]});
    }
    let status = &value["report"];
    let job = &status["job"];
    let task = text(&job["task"]);
    let completed = status["state"] == "completed";
    let waiting = running() && value["admission"]["waiting"] == true;
    let app_state = use_context::<crate::state::State>();
    let ru = app_state.settings.read()["language"] == "ru";
    let native = value["engine"].is_object();
    let guarded = value["engine"]["guarded"] == true;
    let delivery = value["engine"]["delivery"] == true;
    let operation = match value["engine"]["scope"].as_str() {
        Some("en-serve/2" | "en-resume-serve/2") => "--engine-deliver",
        Some("en-prefix/2") => "--engine-prefix",
        Some("en-pull/2" | "en-resume-pull/2") => "--engine-worker",
        _ if value["engine"]["worker"] == true => "--engine-worker",
        _ => "--pair-run",
    };
    let state = if native {
        engine::status(&value, running(), ru).to_owned()
    } else if waiting {
        "Waiting for idle".to_owned()
    } else if running() {
        "Running".to_owned()
    } else if value["revoked"] == true {
        "Cancelled".to_owned()
    } else if completed {
        "Completed".to_owned()
    } else {
        text(&status["state"])
    };
    let cohort = task.starts_with("cohort-") || task.starts_with("engine01-");
    let training = cohort
        || matches!(
            task.as_str(),
            "train" | "parallel" | "single" | "quality" | "local-quality"
        );
    let title = match task.as_str() {
        "generate" | "sample-3b" | "isolate-3b" | "diagnostic-3b" => "Ministral 3B",
        "diagnostic" => "Qwen2.5 · 0.5B",
        "reason" => "Verified reasoning",
        "engine02" => "Engine 02 · Qwen2.5 0.5B",
        "bulk" => "Artifact transfer",
        _ if training => "Qwen2.5 · FFA-LoRA",
        _ => "Paired compute",
    };
    let plan = &value["plan"];
    let live = &value["live"];
    let proof_view = facts();
    let last = &status["result"]["runs"][1];
    let stream = &value["stream"];
    let output = if completed {
        text(&last["answer"])
    } else {
        text(&stream["answer"])
    };
    let pass = if completed || stream["index"] == 1 {
        "Second pass"
    } else {
        "First pass"
    };
    let stream_stats = if completed { last } else { stream };
    let first_token = if stream_stats["ttft_us"].is_number() {
        &stream_stats["ttft_us"]
    } else {
        &stream_stats["items"][0]["elapsed_us"]
    };
    let ttft = seconds(first_token);
    let elapsed = stream_stats["elapsed_us"].as_f64().unwrap_or_default()
        - first_token.as_f64().unwrap_or_default();
    let count = stream_stats["tokens"].as_array().map_or(0, Vec::len);
    let speed = if let Some(rate) = stream_stats["decode_tps"].as_f64() {
        format!("{rate:.2} tokens/s")
    } else if elapsed > 0. && count > 1 {
        format!("{:.2} tokens/s", (count - 1) as f64 * 1e6 / elapsed)
    } else {
        "—".into()
    };
    let icon = crate::view::uri("image/svg+xml", include_bytes!("../assets/app-icon.svg"));
    let theme = app_state.theme.read().clone();
    let labels = use_hook(|| {
        options()
            .pairs
            .iter()
            .map(|p| {
                if experimental(p) {
                    return "Engine · Lab";
                }
                let data = read(p, "result.json");
                let job = if data["job"].is_null() {
                    read(p, "public-job.json")
                } else {
                    data["job"].clone()
                };
                let job = if job.is_null() {
                    engine::profile(p)["job"].clone()
                } else {
                    job
                };
                match job["task"].as_str() {
                    Some(name) if name.starts_with("engine01-") => "Engine 01 · LoRA",
                    Some(name) if name.starts_with("queue01-") => "Engine 01 · Queue",
                    Some("cohort-1") => "One device",
                    Some("cohort-2") => "Two devices",
                    Some("cohort-3") => "Three devices",
                    Some("generate") => "Model placement",
                    Some("diagnostic-3b") => "Ministral · logit checks",
                    Some("sample-3b") => "Ministral · seeded sampling",
                    Some("isolate-3b") => "Ministral · two streams",
                    Some("diagnostic") => "Decode checks",
                    Some("train") => "Training",
                    Some("parallel") => "Parallel training",
                    Some("quality") => "Evaluation",
                    Some("reason") => "Proof explorer",
                    Some("bulk") => "Transfers",
                    Some("single") => "Local training",
                    Some("local-quality") => "Local evaluation",
                    _ => "Enrolled profile",
                }
            })
            .collect::<Vec<_>>()
    });
    let rule = &proof_view["rule"];
    let conclusion = &proof_view["conclusion"];
    let answer = if rule == "sum" {
        text(&conclusion["Sum"])
    } else if rule == "count" {
        text(&conclusion["Count"])
    } else {
        text(conclusion)
    };
    let derivation = if rule == "sum" {
        let totals = proof_view["derivation"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| text(&v["accumulated"]))
            .collect::<Vec<_>>();
        format!("Running total  {}", totals.join(" → "))
    } else {
        text(&proof_view["derivation"])
    };
    let label = if mode() {
        "Local workspace"
    } else {
        "Paired compute"
    };
    rsx! {
     style { {include_str!("pairs.css")} }
     if !mode(){crate::view::Workspace{}}
     if !mode(){button{class:"pair-back",onclick:move |_|mode.set(true),"{label}"}}
     if mode(){
      div{class:"app pair","data-theme":theme,
       aside{
        div{class:"pair-brand", img{src:icon,width:"34",height:"34"} "Kvalah"}
        div{class:"pair-over","NATIVE PREVIEW"}
        for (i,p) in labels.iter().enumerate(){
         button{class:if index==i{"selected"}else{""},disabled:running()||active(),
          onclick:move |_|{selected.set(i);draft.set(String::new());facts.set(Value::Null);report.set(Value::Null);note.set(String::new());reveal.set(false);},
          "{i+1:02}   {p}"
         }
        }
        div{class:"pair-bottom",crate::ustar::Mascot{}
         button{onclick:move |_|mode.set(false),"{label}"}
        }
       }
       main{
        header{
         div{div{class:"pair-over","KVALAH   /   COMPUTE"} h1{"{title}"}}
         span{class:"pair-state","{state}"}
        }
        if delivery{
         article{role:"status",
          h2{if operation=="--engine-prefix"{if ru{"Подготовка входов на MSI"}else{"Prepare inputs on MSI"}}else if operation=="--engine-deliver"{if ru{"Отправка с MSI"}else{"Send from MSI"}}else{if ru{"Получение на Worker"}else{"Worker download"}}}
          p{if ru{"Только подготовка или доставка. Обучение отключено."}else{"Preparation or delivery only. Training is disabled."}}
          if operation!="--engine-prefix"{p{if ru{"Слои 20–23, нормализация и общая таблица выхода."}else{"Layers 20–23, normalization and shared output table."}}}
         }
        }else if native && !guarded{engine::Panel{data:value.clone(),ru}}
        if task=="generate" && !running(){
           div{class:"pair-prompt",
            input{value:draft,placeholder:"Optional prompt for the enrolled GPU pair",maxlength:512,
              oninput:move |ev|draft.set(ev.value())}
            small{"Use non-sensitive text. Activations leave this device and the local profile records the conversation."}
           }
          }
          div{class:"pair-row",
         span{if running(){"Live session"}else if completed{"Recorded session"}else{"Isolated profile"}}
         code{{text(&job["experiment"])}}
         span{class:"grow"}
         button{class:"pair-submit",disabled:running()||guarded||value.is_null()||value["revoked"]==true || (native && status["state"]!="ready"),
          onclick:move |_|{previous.set(report.peek()["report"]["attempt"].clone());running.set(true);note.set(String::new());facts.set(Value::Null);
           spawn(async move{
            let ok=start(index,draft(),operation).await.unwrap_or(false);
            if !ok{note.set("Interrupted. Reconnect the enrolled worker or review resource admission.".into())}
            running.set(false);
           });},
          if native && ru{"Запустить"}else if training && completed{"Replay committed run"}else{"Start"}
         }
         if cohort && completed && !native{
          button{disabled:running()||value["revoked"]==true,onclick:move |_|{
           previous.set(Value::Null);running.set(true);note.set("Scoring free generation and checking the exported adapter.".into());
           spawn(async move{
             let result=async {service(index,"--cohort-eval")?.status().await}.await;
             note.set(if result.is_ok_and(|s|s.success()){"Evaluation completed".into()}else{"Evaluation interrupted".into()});
             running.set(false);
           });
          },"Evaluate"}
         }
         button{disabled:!(running() || native && (status["kv"]=="unconfirmed" || cfg!(feature="lab-engine") && (guarded || delivery && status["state"]=="inspect"))) || value["revoked"]==true,onclick:move |_|{
           if native{
              spawn(async move{
                let acknowledged=request_stop(index).await;
                note.set(match (acknowledged,ru){
                    (true,true)=>"Отзыв записан. Ожидается подтверждение завершения.",
                    (true,false)=>"Revocation recorded. Waiting for confirmed exit.",
                    (false,true)=>"Остановка не подтверждена. Перед повторным запуском требуется сверка.",
                    (false,false)=>"Stop unconfirmed. Reconcile before restarting.",
                }.into());
              });
           }else if std::fs::File::create_new(root.join("revoked")).is_ok(){note.set("Cancellation requested. Waiting for the guardian.".into());}
         },if native && ru{"Остановить"}else{"Cancel"}}
        }
        if waiting{
         article{role:"status", h2{"User activity detected"}
          p{"Waiting for the device to become idle. No GPU or connection is reserved. Time left " {text(&value["admission"]["remaining_s"])} " s."}
         }
        }
        if !note().is_empty(){p{role:"status","{note}"}}
        if task=="reason"{
         article{
          div{class:"pair-over","QUESTION"} h2{{text(&job["prompt"])}}
          p{"Model hypothesis"} code{{text(&status["result"]["hypothesis"])}}
          div{class:"pair-row",
           for (name,command) in [("Verify","--pair-proof"),("Open source","--pair-proof"),("Revoke source","--pair-revoke")]{
            button{disabled:!completed||active()||value["withdrawn"]==true,onclick:move |_|{
             active.set(true);facts.set(Value::Null);reveal.set(false);
             spawn(async move{
              let data=proof(index,command).await.unwrap_or_else(|_|json!({"status":"UNKNOWN","reason":"No source permission"}));
              reveal.set(name=="Open source");facts.set(data);active.set(false);
             });},"{name}"}
           }
          }
         }
         if value["withdrawn"]==true{article{h2{"UNKNOWN"} p{"Source permission revoked. The previous conclusion has been withdrawn."}}}
         else if !proof_view.is_null(){
          article{
           div{class:"pair-over","RULE CHECK"} h2{{text(&proof_view["status"])} "   " "{answer}"}
           if proof_view["status"]=="VERIFIED"{
            p{{text(&proof_view["source"])}" · revision "{text(&proof_view["revision"])}" · "{short(&proof_view["source_sha256"])}}
            for item in proof_view["observed"].as_array().into_iter().flatten(){
             div{class:"pair-row",code{{text(&item["entity"])}}span{{text(&item["field"])}}strong{{text(&item["value"])}}
              if reveal(){span{"line "{text(&item["line"])}" · quote "{short(&item["quote_digest"])}}}
             }
            }
            p{{text(rule)}" · {derivation}"}
            p{{text(&proof_view["verified_by"])}}
           }else{p{{text(&proof_view["reason"])}}}
          }
         }
        }else{
         if !training && task!="bulk"{
          article{div{class:"pair-over","DISTRIBUTED CHAT"}p{{text(&job["prompt"])}} h2{"{output}"}
           div{class:"pair-row",span{"{pass} TTFT  {ttft}"}span{"{speed}"}span{"{count} tokens"}}
           if completed && status["result"]["runs"][0]["cold_ttft_us"].is_number(){
             p{"Cold TTFT  "{seconds(&status["result"]["runs"][0]["cold_ttft_us"])}" · model load  "{text(&status["result"]["load_ms"])}" ms"}
           }
           if status["result"]["interleaved"]==true{
            for run in status["result"]["runs"].as_array().into_iter().flatten(){
             p{"Session "{short(&run["cache_id"])}" · "{text(&run["answer"])}" · "{text(&run["stopping"])}}
            }
           }
          }
         }
         if cohort {
          article{div{class:"pair-over","QWEN2.5  /  FFA-LORA  /  RANK 8"}
          h2{"Training · "{text(&value["cohort"]["devices"])}" devices"}
          p{"Seed "{text(&value["cohort"]["seed"])}" · committed rounds "{text(&value["cohort"]["round"])}" / "{text(&value["cohort"]["rounds"])}}
          code{"Adapter "{short(&value["cohort"]["child"])}}
          if let Some(counts) = value["cohort"]["allocation"]["steps"].as_array() {
           p{"Local batches · "{counts.iter().map(text).collect::<Vec<_>>().join(" / ")}}
          }
          if let Some(profiles)=value["cohort"]["allocation"]["profiles"].as_array(){
           for (slot,profile) in profiles.iter().enumerate(){
            if let Some(rate)=profile["rate"].as_f64(){
             p{"Slot {slot} · {rate:.1} examples/s · next admission estimate "{text(&profile["ready_in_ms"])}" ms"}
            }
           }
          }
          if let Some(rate)=value["measured"]["rate"].as_f64(){
            p{"Last session · "{text(&value["measured"]["steps"])}" steps · {rate:.2} examples/s · TLS "{mib(&value["measured"]["bytes"])}}
            p{"Local admission waits, summed  "{seconds(&value["measured"]["wait_us"])}" · replayed rounds "{text(&value["measured"]["replayed"])}}
            if value["measured"]["gpu_us"].is_number(){
             p{"CUDA event spans, summed  "{seconds(&value["measured"]["gpu_us"])}" · "{text(&value["measured"]["cuda_steps"])}" CUDA steps"}
            }
          }
          for item in status["result"]["devices"].as_array().into_iter().flatten(){
            div{class:"pair-row",strong{{text(&item["backend"])}} span{{text(&item["device"])}}}
          }
          if !running() {
          for item in value["grades"].as_array().into_iter().flatten(){
            div{class:"pair-row",span{"Seed "{text(&item["seed"])}}span{"Held out · base "{text(&item["base"])}" / 512 · trained "{text(&item["exact"])}" / 512"}span{"PEFT match "{text(&item["reload"])}}}
          }
          }
         }
         }
         if training && !cohort{
          article{div{class:"pair-over","TRAINING   /   {task}"}h2{"Seed "{text(&job["seed"])}" · 2 shards"}
           if running(){p{"Round index "{text(&live["round"])}" · step "{text(&live["step"])}" · loss "{text(&live["loss"])}}}
           for (i,r) in value["rounds"].as_array().into_iter().flatten().enumerate(){
            if !r["child"].is_null(){
             div{class:"pair-row",span{"Round {i+1}"} code{{short(&r["child"])}}span{{text(&r["tokens"])}" targets"}span{"Validation NLL "{text(&r["nll"])}}}
            }
           }
          }
         }
         if task=="bulk"{
          article{h2{"Verified transfers"}
           for t in status["result"]["transfers"].as_array().into_iter().flatten(){
            div{class:"pair-row",span{{text(&t["mib"])}" MiB"} if t["resume"].as_u64().unwrap_or_default()>0{span{"Previously verified  "{text(&t["resume"])}" MiB"}}code{{short(&t["sha256_base64"])}} span{{text(&t["elapsed_ms"])}" ms"}}
           }
          }
         }else{
          if !cohort{div{class:"pair-row",h2{if training{"Training devices"}else{"Model placement"}} span{class:"grow"}
           if !plan.is_null(){span{"FP16 · "{mib(&plan["full_bytes"])}}}
          }
          div{class:"pair-grid",
           for i in 0usize..2{
            {{
             let node=&value["stages"][if training{i+2}else{i}];
             let kind=if i==0{"Coordinator"}else{"Worker"};
             let layers=format!("{}–{}",text(&node["first"]),node["last"].as_u64().unwrap_or(1).saturating_sub(1));
             let kv=if stream_stats["kv_bytes"][i].is_number(){mib(&stream_stats["kv_bytes"][i])} else {last["items"].as_array().and_then(|xs|xs.last()).map(|v|if i==0{mib(&v["prefix_kv"])}else{mib(&v["suffix"]["kv_bytes"])}).unwrap_or_else(||"—".into())};
             rsx!{
              if !node["device"].is_null(){
               article{div{class:"pair-over","{kind}  /  "{text(&node["backend"])}} h3{{text(&node["device"])}}
                p{"Layers {layers} · KV {kv}"}
                p{"Resident weights  "{mib(&node["weights"])}}
                p{"Free after load  "{mib(&node["loaded"])}}
                if !plan.is_null(){p{"Stage budget  "{mib(&plan["single_budget"][i])}}}
                if training{code{"Dataset "{short(&node["dataset"])}}}
               }
              }
             }
            }}
           }
          }
          }
          if running() && !waiting && live["gpu"].is_number(){p{"Latest local sample  "{text(&live["gpu"])}"% GPU · free "{mib(&live["free"])}}}
          if !plan.is_null(){p{class:"pair-foot","Enrolled pair · mutual TLS · X25519MLKEM768 · device budgets after reserve"}}
         }
        }
       }
      }
     }
    }
}

async fn start(index: usize, prompt: String, operation: &'static str) -> io::Result<bool> {
    use tokio::io::AsyncWriteExt;
    if prompt.is_empty() {
        return Ok(service(index, operation)?.status().await?.success());
    }
    let mut child = service(index, "--pair-chat")?
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("no prompt channel"))?;
    input.write_all(prompt.as_bytes()).await?;
    drop(input);
    Ok(child.wait().await?.success())
}

#[cfg(test)]
mod cohort_tests {
    use super::*;

    #[test]
    fn experimental_status_does_not_promote_a_saved_file_to_acceptance() {
        let v = json!({"engine":{"delivery":true},"report":{"state":"recorded"}});
        assert_eq!(engine::status(&v, false, true), "Результат записан");
        let v = json!({"engine":{"guarded":true},"revoked":true,"report":{"state":"completed"}});
        assert_eq!(
            engine::status(&v, false, false),
            "Stop requested, verify release"
        );
        let v = json!({"engine":{"guarded":true},"report":{"state":"completed"}});
        assert_eq!(
            engine::status(&v, true, false),
            "Lab permission unavailable"
        );
    }

    #[test]
    fn measure_only_executed_steps_with_real_timings() {
        let mut v = json!({"state":"completed","wall_ms":2000,"result":{"tls_bytes":[[10,20]],"runs":[{"rounds":[
       {"replay":true},{"replay":false,"shards":[{"skipped":true},{"step":1,"tokens":16,
         "_sample":{"stage_us":[0,5,8,90]},"spans":[[0,1,2,3,4,50,12]]}]}]}]}});
        let m = training_metrics(&v).unwrap();
        assert_eq!(m["steps"], 1);
        assert_eq!(m["bytes"], 30);
        assert_eq!(m["wait_us"], 3);
        assert_eq!(m["gpu_us"], 62);
        assert_eq!(m["rate"], 4.0);
        assert_eq!(m["replayed"], 1);
        v["state"] = json!("interrupted");
        assert!(training_metrics(&v).is_none());
    }

    #[test]
    fn hide_old_protocol_or_stale_weights_and_incomplete_scores() {
        let rows = vec![vec![32, 151645]; 864];
        let training = json!({"state":"completed","result":{"contract":"test",
            "runs":[{"seed":7,"child":"adapter"}]}});
        let scored = json!({"contract":"test","evaluator":"equal-length-fp16-v1",
            "targets":rows, "base":rows, "runs":[{"seed":7,"child":"adapter",
            "generated":rows,"reloaded":rows,"exact_reload":true}]});
        assert!(matches_evaluation(&training, &scored));
        for (field, wrong) in [
            ("child", json!("other")),
            ("seed", json!(8)),
            ("generated", json!([])),
            ("exact_reload", json!(false)),
        ] {
            let mut bad = scored.clone();
            bad["runs"][0][field] = wrong;
            assert!(!matches_evaluation(&training, &bad));
        }
        let mut bad = scored.clone();
        bad["evaluator"] = Value::Null;
        assert!(!matches_evaluation(&training, &bad));
        let mut bad = scored;
        bad["contract"] = json!("previous");
        assert!(!matches_evaluation(&training, &bad));
    }
}
