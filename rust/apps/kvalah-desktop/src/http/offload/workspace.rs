//! Authenticated Desktop-only view. No delegated credential or user-supplied
//! workspace is accepted. The same executor serves IPC and the local UI.
use super::super::ok;
use super::*;

fn intelligence_enabled() -> bool {
    std::env::var_os("KVALAH_NATIVE_INTELLIGENCE").is_some_and(|v| v == "1")
}

pub(in crate::http) async fn status(app: &App) -> ApiResult<Response<Body>> {
    let (Some(service), Some(executor)) = (&app.offload, &app.offload_executor) else {
        return Ok(ok(
            json!({"enabled":false,"reason":if app.offload.is_some(){"IPC_DISABLED"}else{"OFFLOAD_DISABLED"},"remote":false}),
        ));
    };
    let metrics = executor
        .metrics()
        .map_err(|e| ApiError::blocked(e.code()))?;
    let active = service
        .panel
        .lock()
        .map_err(|_| ApiError::internal())?
        .map(|s| s.request);
    let configured = settings_snapshot(app).is_ok_and(|v| {
        v["model"]
            .as_str()
            .is_some_and(|name| !name.trim().is_empty())
            && matches!(v["provider"].as_str(), Some("ollama" | "openai"))
    });
    let retained = crate::ownership::retained_execution(&app.profile)
        .map(|x| x.is_some())
        .ok();
    let worker = app.compute.research_view(app).await;
    Ok(ok(json!({
        "enabled":true,"remote":false,"workspace":service.binding,"epoch":app.epoch,
        "operations":kvalah_offload::OPERATIONS,"queue":metrics,"lanes":["cpu","model"],
        "analysisCache":service.workspace.analysis_cache_stats(),"panelTask":active,
        "retainedOwner":retained,"providerConfigured":configured,"modelVerified":false,
        "governor":"per_request","workerActive":worker["tasks"].as_array().is_some_and(|v|!v.is_empty()),"workerConnected":worker["connected"],
        "intelligence":if intelligence_enabled(){json!(kvalah_offload::panel::OPERATIONS)}else{json!([])}
    })))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Compute {
    workspace: String,
    epoch: Value,
    arguments: Value,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    workspace: String,
    epoch: Value,
    id: u64,
}

fn bound(app: &App, ws: &str, epoch: &Value) -> ApiResult<Arc<Offload>> {
    let off = app
        .offload
        .clone()
        .ok_or_else(|| ApiError::blocked("OFFLOAD_DISABLED"))?;
    if off.binding != ws || &json!(app.epoch) != epoch {
        return Err(ApiError::blocked("OFFLOAD_WORKSPACE_MISMATCH"));
    }
    Ok(off)
}

async fn input<T: serde::de::DeserializeOwned>(req: Request<Incoming>) -> ApiResult<T> {
    let b = tokio::time::timeout(
        Duration::from_secs(3),
        Limited::new(req.into_body(), 16384).collect(),
    )
    .await
    .map_err(|_| ApiError::bad("srv.badJson"))?
    .map_err(|_| ApiError::bad("srv.fileTooBig"))?
    .to_bytes();
    serde_json::from_slice(&b).map_err(|_| ApiError::bad("srv.badJson"))
}
pub(in crate::http) async fn cancel(
    app: Arc<App>,
    req: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    let req: Cancel = input(req).await?;
    let service = bound(&app, &req.workspace, &req.epoch)?;
    let sub = service
        .panel
        .lock()
        .map_err(|_| ApiError::internal())?
        .filter(|s| s.request == req.id)
        .ok_or_else(|| ApiError::blocked("OFFLOAD_TASK_CHANGED"))?;
    app.offload_executor
        .as_ref()
        .ok_or_else(|| ApiError::blocked("IPC_DISABLED"))?
        .cancel(sub);
    Ok(ok(json!({"id":req.id,"cancellationRequested":true})))
}
struct Active(Arc<Offload>, Subscriber);
impl Drop for Active {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.0.panel.lock()
            && *guard == Some(self.1)
        {
            *guard = None;
        }
    }
}
pub(in crate::http) async fn run(
    app: Arc<App>,
    req: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    let req: Compute = input(req).await?;
    let service = bound(&app, &req.workspace, &req.epoch)?;
    let executor = app
        .offload_executor
        .as_ref()
        .ok_or_else(|| ApiError::blocked("IPC_DISABLED"))?;
    let operation = req
        .arguments
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad("srv.badJson"))?
        .to_string();
    let symbolic = kvalah_offload::panel::OPERATIONS.contains(&operation.as_str());
    let task = if symbolic {
        Work::Intelligence(
            kvalah_offload::panel::Query::parse(req.arguments, intelligence_enabled())
                .map_err(|e| ApiError::blocked(e.code()))?,
        )
    } else {
        Work::Compute(
            service
                .workspace
                .panel_request(req.arguments)
                .map_err(|e| ApiError::blocked(e.code()))?,
        )
    };
    let sub = Subscriber {
        client: 0,
        request: HTTP_REQUEST.fetch_add(1, Ordering::Relaxed),
    };
    let ticket = {
        let mut guard = service.panel.lock().map_err(|_| ApiError::internal())?;
        if guard.is_some() {
            return Err(ApiError::blocked("OFFLOAD_PANEL_BUSY"));
        }
        let ticket = executor
            .submit(
                sub,
                task,
                None,
                Duration::from_millis(kvalah_offload::DEFAULT_TIMEOUT_MS),
                false,
            )
            .map_err(|e| ApiError::blocked(e.code()))?;
        *guard = Some(sub);
        ticket
    };
    let _active = Active(service, sub);
    let value = tokio::select! {
        ()=app.shutdown.cancelled()=>return Err(ApiError::blocked("CANCELLED")),
        result=ticket.result()=>result.map_err(|e|ApiError::blocked(e.code()))?,
    };
    if serde_json::to_vec(&value)
        .map_err(|_| ApiError::internal())?
        .len()
        > 131072
    {
        return Err(ApiError::blocked("OFFLOAD_OUTPUT_LIMIT"));
    }
    Ok(ok(
        json!({"id":sub.request,"executor":"native-cpu","operation":operation,"llm":false,
        "kind":if symbolic{value["kind"].clone()}else{json!("deterministic")},"verifiedClaim":symbolic && value["verified"]==true,"result":value}),
    ))
}
