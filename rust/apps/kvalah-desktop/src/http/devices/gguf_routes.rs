use super::{
    ApiError, ApiResult, App, Body, Incoming, Method, Request, Response, StatusCode, body,
    gguf_library::Library, ok,
};
use kvalah_core::Sha256Digest;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io, path::PathBuf, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    epoch: String,
    path: PathBuf,
    sha256: Option<Sha256Digest>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    epoch: String,
    id: Sha256Digest,
    context: Option<u32>,
}

fn problem(error: io::Error) -> ApiError {
    let message = error.to_string();
    if let Some(numbers) = message.strip_prefix("GGUF_MEMORY_LIMIT ") {
        let mut values = numbers
            .split_ascii_whitespace()
            .filter_map(|word| word.parse::<u64>().ok());
        return ApiError {
            diagnostics: Some(
                json!({"available_bytes":values.next(),"required_bytes":values.next()}),
            ),
            ..ApiError::blocked("GGUF_MEMORY_LIMIT")
        };
    }
    let code = match message.as_str() {
        "GGUF_MEMORY_UNAVAILABLE" => "GGUF_MEMORY_UNAVAILABLE",
        "GGUF_RUNTIME_MISSING" => "GGUF_RUNTIME_MISSING",
        "GGUF_MODEL_IN_USE" => "GGUF_MODEL_IN_USE",
        _ => "GGUF_OPERATION_FAILED",
    };
    ApiError {
        detail: Some(message),
        ..ApiError::blocked(code)
    }
}

fn check_epoch(app: &App, epoch: &str) -> ApiResult<()> {
    if epoch != app.epoch || app.shutdown.is_cancelled() {
        return Err(ApiError::blocked("WORKSPACE_COMMAND_SCOPE"));
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(|_| ApiError::internal())?
        .map_err(problem)
}

pub(in crate::http) async fn handle(
    app: Arc<App>,
    method: Method,
    route: &str,
    request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    if !app.local_workspace {
        return Err(ApiError::blocked("LOCAL_WORKSPACE_CAPABILITY"));
    }
    let input = match (&method, route) {
        (&Method::GET, "") => Value::Null,
        (&Method::POST, "import" | "install" | "load" | "unload" | "remove" | "verify") => {
            body(request).await?
        }
        _ => return Err(ApiError::new(StatusCode::NOT_FOUND, "srv.notFound")),
    };
    if method == Method::POST {
        check_epoch(&app, input["epoch"].as_str().unwrap_or_default())?;
    }
    let route = route.to_owned();
    // Ownership transitions must finish even when a WebView loses its reply.
    let value=tokio::spawn(async move {
        let dev=app.devices.get().ok_or_else(ApiError::internal)?;
        let _change=dev.model_changes.lock().await;
        let open=app.clone();
        let library=blocking(move||Library::open(&open.profile,&open.data)).await?;
        let mut runtime=json!({});
        dev.engine.snapshot(&app,&mut runtime).await.map_err(problem)?;
        let stop=app.shutdown.child_token();
        let result=match route.as_str() {
            "" => {
                let entries=blocking(move||library.entries()).await?;
                json!({"models":entries,"loaded":dev.engine.managed_model(),"runtime_ready":dev.engine.managed_ready(&app),
                    "install":runtime["llama"]["install"]})
            }
            "install" => {
                check_epoch(&app,input["epoch"].as_str().unwrap_or_default())?;
                dev.engine.install(app.clone(),"cpu").await.map_err(problem)?;
                json!({"started":true})
            }
            "import" => {
                let command:Import=serde_json::from_value(input).map_err(|_|ApiError::bad("srv.badJson"))?;
                check_epoch(&app,&command.epoch)?;
                let model=blocking(move||library.import(&command.path,command.sha256,stop)).await?;
                json!(model)
            }
            action => {
                let command:Selection=serde_json::from_value(input).map_err(|_|ApiError::bad("srv.badJson"))?;
                check_epoch(&app,&command.epoch)?;
                let id=command.id;
                match action {
                    "load" => {
                        let context=command.context.unwrap_or(1024);
                        if !(512..=8192).contains(&context) {return Err(ApiError::blocked("GGUF_CONTEXT_LIMIT"));}
                        if !dev.engine.managed_ready(&app) {return Err(ApiError::blocked("GGUF_RUNTIME_MISSING"));}
                        let (model,file)=blocking(move||Ok((library.verify(id,stop)?,library.path(id)?))).await?;
                        dev.engine.load_managed(&app,&model,file,context).await.map_err(problem)?;
                        json!({"loaded":id,"model":format!("gguf:{id}")})
                    }
                    "unload" => {
                        dev.engine.unload_managed(&app,id).await.map_err(problem)?;
                        json!({"unloaded":id})
                    }
                    "remove" => {
                        let owner=app.clone();
                        blocking(move||{
                            let _lease=crate::ownership::lock_quiescent(&owner.data)?;
                            library.remove(id)
                        }).await?;
                        json!({"removed":id})
                    }
                    "verify" => json!(blocking(move||library.verify(id,stop)).await?),
                    _ => return Err(ApiError::internal()),
                }
            }
        };
        Ok::<Value,ApiError>(result)
    }).await.map_err(|_|ApiError::internal())??;
    Ok(ok(value))
}
