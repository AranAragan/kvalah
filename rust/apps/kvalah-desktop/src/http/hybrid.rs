use super::{ApiError, ApiResult, App, Body, generation, hex, id, ok, settings};
use hyper::Response;
use kvalah_agent::workspace::Workspace;
use kvalah_inference::provider::{Endpoint, Kind, Provider};
use kvalah_scheduler::Workload;
use kvalah_storage::Directory;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const CHECKPOINT: &str = "hybrid-last-run.json";
const PARTIAL_LIMIT: usize = 1 << 20;

struct Capture {
    text: String,
    truncated: bool,
    stats: Value,
}

impl Capture {
    fn content(&mut self, event: &Value) {
        if self.truncated || event["type"] != "content" {
            return;
        }
        let text = event["text"].as_str().unwrap_or_default();
        let mut width = text.len().min(PARTIAL_LIMIT - self.text.len());
        while !text.is_char_boundary(width) {
            width -= 1;
        }
        self.text.push_str(&text[..width]);
        self.truncated = width < text.len();
    }
}

fn persist(directory: &Directory, record: &Value) -> ApiResult<()> {
    let bytes = serde_json::to_vec(record).map_err(|_| ApiError::store_failed())?;
    directory
        .replace(CHECKPOINT, &bytes)
        .map_err(|_| ApiError::store_failed())
}

#[derive(Deserialize)]
#[serde(tag = "route", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Deterministic {
        path: PathBuf,
    },
    Local {
        prompt: String,
        #[serde(default)]
        max_tokens: Option<u32>,
    },
    SimulatedCloud {
        prompt: String,
        cloud: Cloud,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Cloud {
    allow: bool,
    endpoint: String,
    model: String,
    max_tokens: u32,
    max_microusd: u64,
    input_per_million_microusd: u64,
    output_per_million_microusd: u64,
}

fn cost(in_tokens: u64, out_tokens: u64, input_price: u64, output_price: u64) -> Option<u64> {
    let inputs = in_tokens.checked_mul(input_price)?;
    let outputs = out_tokens.checked_mul(output_price)?;
    Some(inputs.checked_add(outputs)?.div_ceil(1_000_000))
}

pub fn start(app: Arc<App>, wire: Value) -> ApiResult<Response<Body>> {
    let request = serde_json::from_value(wire).map_err(|_| ApiError::bad("srv.badJson"))?;
    let config = app.runtime.lock().expect("Desktop state").settings.clone();
    let model = config["model"].as_str().unwrap_or_default().to_owned();
    let minutes = config["modelResponseTimeoutMinutes"].as_u64().unwrap_or(10);
    let context = config["context"].as_u64().unwrap_or(16384);
    let (prompt, endpoint, model, max_tokens, cloud) = match request {
        Request::Deterministic { path } => {
            let workspace = Workspace::open(&app.workspace).map_err(|_| ApiError::internal())?;
            let data = workspace
                .read(&path)
                .map_err(|_| ApiError::bad("srv.workspaceMissing"))?;
            let encoded = data["base64"].as_str().ok_or_else(ApiError::internal)?;
            use base64::Engine;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|_| ApiError::internal())?;
            return Ok(ok(
                json!({"route":"deterministic","sha256":hex(&Sha256::digest(&bytes)),
                "bytes":bytes.len(),"calls":0}),
            ));
        }
        Request::Local { prompt, max_tokens } => {
            let mut endpoint = settings::endpoint(&config);
            endpoint.local_only = true;
            endpoint.api_key.clear();
            (prompt, endpoint, model, max_tokens.unwrap_or(256), None)
        }
        Request::SimulatedCloud { prompt, cloud } => {
            if !cloud.allow {
                return Err(ApiError::blocked("HYBRID_CLOUD_NOT_ALLOWED"));
            }
            // The request budget reserves every byte as one input token plus framing, and
            // the explicit provider output cap. Currency values are integer microdollars.
            let reserve = (prompt.len() as u64).saturating_add(64);
            if cost(
                reserve,
                u64::from(cloud.max_tokens),
                cloud.input_per_million_microusd,
                cloud.output_per_million_microusd,
            )
            .is_none_or(|cost| cost > cloud.max_microusd)
            {
                return Err(ApiError::blocked("HYBRID_BUDGET_EXCEEDED"));
            }
            let endpoint = Endpoint {
                kind: Kind::Openai,
                base: cloud.endpoint.clone(),
                api_key: String::new(),
                peer_token: String::new(),
                local_only: true,
            };
            (
                prompt,
                endpoint,
                cloud.model.clone(),
                cloud.max_tokens,
                Some(cloud),
            )
        }
    };
    if prompt.trim().is_empty()
        || prompt.len() > 256 << 10
        || !(1..=4096).contains(&max_tokens)
        || model.is_empty()
    {
        return Err(ApiError::bad("srv.badJson"));
    }
    let base = endpoint.base.clone();
    let provider = Provider::open(endpoint).map_err(|e| ApiError::model(e, minutes as u32))?;
    let cancel = CancellationToken::new();
    let run = id()?;
    let checkpoint = Directory::open(&app.profile).map_err(|_| ApiError::store_failed())?;
    let route = if cloud.is_some() {
        "simulated_cloud"
    } else {
        "local"
    };
    {
        let mut runtime = app.runtime.lock().expect("Desktop state");
        if runtime.active.is_some() {
            return Err(ApiError::bad("busy.stopFirst"));
        }
        persist(
            &checkpoint,
            &json!({"state":"running","runId":run,"route":route}),
        )?;
        runtime.active = Some(generation::Run {
            id: run.clone(),
            chat: String::new(),
            cancel: cancel.clone(),
        });
    }
    let (send, recv) = mpsc::channel(16);
    let stop = cancel.clone();
    tokio::spawn(async move {
        let mut captured = Capture {
            text: String::new(),
            truncated: false,
            stats: Value::Null,
        };
        let result = async {
            let model_error = |error| ApiError::model(error, minutes as u32);
            generation::send_live(&send, &stop, json!({"type":"start","runId":run,"route":route}))
                .await.map_err(model_error)?;
            let mut lease = generation::provider_permit(&app, &base, &provider, &stop, Workload::Hybrid).await?;
            let input = json!({"model":model,"messages":[{"role":"user","content":prompt}],
                "options":{"context":context,"maxTokens":max_tokens,"temperature":0},"responseTimeoutMinutes":minutes});
            let (emitter, mut frames) = mpsc::channel::<Value>(8);
            let consume = async {
                while let Some(event) = frames.recv().await {
                    if event["type"] == "done" {
                        captured.stats = event["stats"].clone();
                    } else {
                        captured.content(&event);
                        if let Err(error) = generation::send_live(&send, &stop, event).await {
                            stop.cancel();
                            return Err(error);
                        }
                    }
                }
                Ok(())
            };
            let (result, delivered) = tokio::join!(
                generation::generate_owned(&provider, &input, &stop, emitter, lease.as_mut()), consume
            );
            let (result, dispatch) = result?;
            generation::release_provider(lease, &provider, dispatch).await?;
            delivered.map_err(model_error)?;
            result.map_err(model_error)?;
            let stats = &captured.stats;
            let charged = if let Some(cloud) = cloud {
                let input=stats["promptTokens"].as_u64().ok_or_else(||ApiError::blocked("HYBRID_USAGE_UNAVAILABLE"))?;
                let output=stats["tokens"].as_u64().ok_or_else(||ApiError::blocked("HYBRID_USAGE_UNAVAILABLE"))?;
                cost(input,output,cloud.input_per_million_microusd,cloud.output_per_million_microusd)
                    .filter(|cost|*cost<=cloud.max_microusd).ok_or_else(||ApiError::blocked("HYBRID_BUDGET_EXCEEDED"))?
            } else { 0 };
            Ok::<_,ApiError>(json!({"type":"done","route":route,"stats":stats,"chargedMicrousd":charged}))
        }.await;
        let terminal = result.unwrap_or_else(
            |error| json!({"type":"error","message":error.message(&app),"code":error.code}),
        );
        let record = json!({"state":if terminal["type"] == "done" {"completed"} else {"interrupted"},
            "runId":run,"route":route,"response":captured.text,
            "responseTruncated":captured.truncated,"terminal":terminal});
        let saved = tokio::task::spawn_blocking(move || persist(&checkpoint, &record)).await;
        app.runtime.lock().expect("Desktop state").active = None;
        let event = if matches!(saved, Ok(Ok(()))) {
            terminal
        } else {
            let error = ApiError::store_failed();
            json!({"type":"error","message":error.message(&app),"code":error.code})
        };
        generation::send_terminal(&send, event).await;
    });
    Ok(generation::stream_response(recv, cancel))
}
