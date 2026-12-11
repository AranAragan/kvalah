use super::{ApiError, ApiResult, i18n::LANGUAGES};
use kvalah_inference::{
    DEFAULT_RESPONSE_MINUTES, MAX_RESPONSE_MINUTES,
    provider::{Endpoint, Kind},
};
use serde_json::{Value, json};
use std::{fs, path::Path};
use url::Url;

const CONTEXTS: [u32; 6] = [4096, 8192, 16384, 32768, 65536, 131072];

pub fn defaults(workspace: &Path) -> Value {
    let language = std::env::var("KVALAH_LANG").unwrap_or_else(|_| "ru".into());
    json!({
        "model":"qwen3.5:4b", "context":16384, "thinking":false, "agent":true,
        "workspace":display_path(workspace), "maxSteps":24, "provider":"ollama",
        "ollamaUrl":std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://127.0.0.1:11434".into()),
        "baseUrl":"http://127.0.0.1:8080/v1", "apiKey":"", "toolMode":"auto",
        "approvalMode":"ask", "temperature":0.25, "allowRules":{}, "tokenRatios":{},
        "modelResponseTimeoutMinutes":DEFAULT_RESPONSE_MINUTES,
        "language":if LANGUAGES.contains(&language.as_str()) {language.as_str()} else {"ru"},
    })
}

pub fn public(settings: &Value) -> Value {
    let mut response = settings.clone();
    if let Some(fields) = response.as_object_mut() {
        let api_key = fields.remove("apiKey");
        fields.remove("allowRules");
        fields.remove("tokenRatios");
        let previous_pool = fields.remove("poolPrevious");
        fields.insert(
            "apiKeySet".into(),
            json!(
                api_key
                    .as_ref()
                    .and_then(Value::as_str)
                    .is_some_and(|key| !key.is_empty())
            ),
        );
        fields.insert(
            "poolInUse".into(),
            json!(previous_pool.is_some_and(|pool| !pool.is_null())),
        );
    }
    response
}

pub(super) fn compatible_workspace(root: &Path, requested: &str) -> ApiResult<std::path::PathBuf> {
    let requested = Path::new(requested);
    if !requested.is_absolute() {
        return Err(ApiError::bad("srv.absWorkspace"));
    }
    let actual = fs::canonicalize(requested).map_err(|_| ApiError::bad("srv.workspaceMissing"))?;
    if !actual.starts_with(root) || !actual.is_dir() {
        return Err(ApiError::bad("srv.workspaceMissing"));
    }
    Ok(actual)
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite())
}

fn url(value: Option<&Value>, fallback: &Value) -> ApiResult<String> {
    let selected = match value {
        None | Some(Value::Null) => fallback,
        Some(value) if value == "" => fallback,
        Some(value) => value,
    };
    let u = Url::parse(
        selected
            .as_str()
            .ok_or_else(|| ApiError::bad("srv.badUrl"))?,
    )
    .map_err(|_| ApiError::bad("srv.badUrl"))?;
    if !matches!(u.scheme(), "http" | "https")
        || !u.username().is_empty()
        || u.password().is_some()
        || u.fragment().is_some()
        || !u.has_host()
    {
        return Err(ApiError::bad("srv.badUrl"));
    }
    Ok(u.as_str().trim_end_matches('/').to_owned())
}

pub(super) fn update(previous: &Value, request: &Value, workspace: &Path) -> ApiResult<Value> {
    let timeout = request
        .get("modelResponseTimeoutMinutes")
        .unwrap_or(&previous["modelResponseTimeoutMinutes"]);
    let timeout = timeout
        .as_f64()
        .filter(|m| m.fract() == 0.0 && (1.0..=f64::from(MAX_RESPONSE_MINUTES)).contains(m))
        .ok_or_else(|| {
            ApiError::bad("srv.badResponseTimeout").parameter("max", MAX_RESPONSE_MINUTES)
        })? as u32;
    let context = number(&request["context"])
        .filter(|n| CONTEXTS.iter().any(|v| f64::from(*v) == *n))
        .ok_or_else(|| ApiError::bad("srv.badContext"))? as u32;
    let workspace = compatible_workspace(workspace, request["workspace"].as_str().unwrap_or(""))?;
    let pick = |key: &str| {
        request
            .get(key)
            .filter(|value| !value.is_null())
            .unwrap_or(&previous[key])
            .as_str()
            .unwrap_or("")
    };
    let provider = pick("provider");
    let approval = pick("approvalMode");
    let tool_mode = pick("toolMode");
    let reply = match pick("replyLanguage") {
        "" => "ui",
        lang => lang,
    };
    if !matches!(provider, "openai" | "ollama") {
        return Err(ApiError::bad("srv.badProvider"));
    }
    if !matches!(approval, "ask" | "auto" | "full") {
        return Err(ApiError::bad("srv.badApprovalMode"));
    }
    if !matches!(tool_mode, "auto" | "native" | "text") {
        return Err(ApiError::bad("srv.badToolMode"));
    }
    if !matches!(reply, "ui" | "auto") {
        return Err(ApiError::bad("srv.badLanguage"));
    }
    let temperature = number(
        request
            .get("temperature")
            .unwrap_or(&previous["temperature"]),
    )
    .filter(|n| (0.0..=2.0).contains(n))
    .ok_or_else(|| ApiError::bad("srv.badTemperature"))?;
    let model = request["model"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| previous["model"].as_str().unwrap_or_default());
    let api_key = if request["clearApiKey"] == true {
        ""
    } else {
        request["apiKey"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| previous["apiKey"].as_str().unwrap_or_default())
    };
    let mut next = previous.clone();
    let changed = json!({
        "provider":provider,"approvalMode":approval,"toolMode":tool_mode,"replyLanguage":reply,
        "model":model,"apiKey":api_key,"temperature":temperature,
        "modelResponseTimeoutMinutes":timeout,"context":context,"workspace":display_path(&workspace),
        "thinking":request["thinking"] == true,
        "maxSteps":number(&request["maxSteps"]).filter(|n|*n!=0.0).unwrap_or(24.0).clamp(1.0,60.0),
        "ollamaUrl":url(request.get("ollamaUrl"),&previous["ollamaUrl"])?,
        "baseUrl":url(request.get("baseUrl"),&previous["baseUrl"])?,
    });
    next.as_object_mut()
        .expect("settings object")
        .extend(changed.as_object().expect("changes object").clone());
    Ok(next)
}

pub fn display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}");
        }
        if let Some(local) = raw.strip_prefix(r"\\?\") {
            return local.to_owned();
        }
    }
    raw.into_owned()
}

pub fn endpoint(settings: &Value) -> Endpoint {
    if let Some(peer) = settings.get("_runtimePeer") {
        let openai = peer["backend"] == "openai";
        return Endpoint {
            kind: if openai { Kind::Openai } else { Kind::Ollama },
            base: peer["base"].as_str().unwrap_or_default().to_owned(),
            api_key: peer["apiKey"].as_str().unwrap_or_default().to_owned(),
            peer_token: peer["token"].as_str().unwrap_or_default().to_owned(),
            local_only: false,
        };
    }
    let openai = settings["provider"] == "openai";
    Endpoint {
        kind: if openai { Kind::Openai } else { Kind::Ollama },
        base: settings[if openai { "baseUrl" } else { "ollamaUrl" }]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        api_key: if openai {
            settings["apiKey"].as_str().unwrap_or_default().to_owned()
        } else {
            String::new()
        },
        peer_token: String::new(),
        local_only: false,
    }
}
