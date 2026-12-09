use super::{
    ApiError, ApiResult, App, Body, Devices, Incoming, Method, PeerClient, RegisteredPeer, Request,
    Response, StatusCode, body, clock, json, lan, ok,
};
use serde::Deserialize;
use serde_json::Value;
use std::{io, sync::Arc, time::Duration};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestScope {
    epoch: String,
    command: Command,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Invite,
    Close,
    Pair { invitation: String },
    Check { id: String },
    Rebind { id: String, address: String },
    Remove { id: String },
    Revoke { id: String },
}

fn unavailable() -> io::Error {
    io::Error::other("PEER_REGISTRATION_NOT_FOUND")
}

fn node(dev: &Devices, id: &str) -> io::Result<Value> {
    dev.current_node(id)?
        .filter(|value| value["kind"] == "kvalah" && value["enabled"] != false)
        .ok_or_else(unavailable)
}

fn invitation(value: &str) -> io::Result<(&str, &str, &str)> {
    let bad = || io::Error::other("PEER_INVITATION_INVALID");
    if value.len() > 200 {
        return Err(bad());
    }
    let mut fields = value.split_ascii_whitespace();
    let (Some(address), Some(id), Some(code)) = (fields.next(), fields.next(), fields.next())
    else {
        return Err(bad());
    };
    if fields.next().is_some()
        || !lan::valid_id(id)
        || code.bytes().filter(u8::is_ascii_alphanumeric).count() != 12
        || !code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(bad());
    }
    Ok((address, id, code))
}

async fn signed_endpoint(
    dev: &Devices,
    node: &Value,
    address: &str,
) -> io::Result<(RegisteredPeer, Value)> {
    let id = node["id"].as_str().ok_or_else(unavailable)?;
    let token = node["token"].as_str().ok_or_else(unavailable)?;
    let key = node["endpointProofKey"]
        .as_str()
        .ok_or_else(|| io::Error::other("PEER_PROOF_REQUIRED"))?;
    let result = tokio::time::timeout(Duration::from_secs(8), async {
        let address = PeerClient::resolve(address).await?;
        let peer = RegisteredPeer {
            address,
            id: id.to_owned(),
            token: token.to_owned(),
        };
        let info = dev
            .client
            .confirm_endpoint(&peer, &dev.service.identity().id, key)
            .await?;
        Ok::<_, io::Error>((peer, info))
    })
    .await;
    result
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| io::Error::other("PEER_PROOF_REJECTED"))
}

async fn view(dev: &Devices, app: &App) -> io::Result<Value> {
    let status = dev.snapshot(app).await?;
    let listener = &status["share"];
    let listening = listener["listening"] == true;
    let id = status["self"]["id"].as_str().unwrap_or_default();
    let shares_work = listener["tasks"] == true || listener["rpc"] == true;
    let code = if listening && !shares_work {
        dev.service.pairing_code()?
    } else {
        String::new()
    };
    let invites = listener["addresses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let address = row["address"].as_str()?;
            let port = row["port"].as_u64()?;
            (!code.is_empty() && address != "127.0.0.1")
                .then(|| format!("{address}:{port} {id} {code}"))
        })
        .collect::<Vec<_>>();
    let nodes = status["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| node["kind"] == "kvalah")
        .map(|node| {
            json!({
                "id":node["id"], "name":node["name"], "address":node["url"],
                "connected":node["status"]["connected"],"stale":node["status"]["stale"],
                "checked_at":node["status"]["checkedAt"],
                "proof_pinned":PeerClient::endpoint_key(node).is_some(),
            })
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"listening":listening,"shares_work":shares_work,"invites":invites,"nodes":nodes,
        "hosts":listener["hosts"]}),
    )
}

async fn apply(dev: &Devices, app: &Arc<App>, command: Command) -> io::Result<&'static str> {
    match command {
        Command::Invite => {
            let current = dev.service.desktop_view()?;
            if dev.listener.lock().await.is_some()
                && (current["share"]["tasks"] == true || current["share"]["rpc"] == true)
            {
                return Err(io::Error::other("PEER_SHARED_RUNTIME_ACTIVE"));
            }
            if dev.listener.lock().await.is_none() {
                dev.share(
                    app,
                    &json!({"enabled":true,"tasks":false,"rpc":false}),
                    false,
                )
                .await?;
            }
            dev.service.rotate_pairing_code()?;
            Ok("INVITATION_CREATED")
        }
        Command::Close => {
            let current = dev.service.desktop_view()?;
            if current["share"]["tasks"] == true || current["share"]["rpc"] == true {
                return Err(io::Error::other("PEER_SHARED_RUNTIME_ACTIVE"));
            }
            dev.share(
                app,
                &json!({"enabled":false,"tasks":false,"rpc":false}),
                false,
            )
            .await?;
            dev.service.rotate_pairing_code()?;
            Ok("INVITATION_CLOSED")
        }
        Command::Pair { invitation: input } => {
            let (address, id, code) = invitation(&input)?;
            if dev.current_node(id)?.is_some() {
                return Err(io::Error::other("PEER_ALREADY_PAIRED"));
            }
            let paired = tokio::time::timeout(Duration::from_secs(12), async {
                let address = PeerClient::resolve(address).await?;
                dev.client
                    .pair(address, &dev.service.identity(), code, Some(id))
                    .await
            })
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| io::Error::other("PEER_PAIR_FAILED"))?;
            let key = PeerClient::endpoint_key(&paired.device)
                .ok_or_else(|| io::Error::other("PEER_PROOF_REQUIRED"))?;
            let peer = paired.peer;
            let info = dev
                .client
                .confirm_endpoint(&peer, &dev.service.identity().id, key)
                .await
                .map_err(|_| io::Error::other("PEER_PROOF_REJECTED"))?;
            let entry = json!({"id":peer.id,"name":info["name"],"kind":"kvalah",
                "url":format!("http://{}",peer.address),"backend":info["backend"],"enabled":true,
                "tasks":false,"memory":false,"maxParallel":1,"token":peer.token,"added":clock(),
                "endpointProofKey":key});
            dev.service.replace_node(id, Some(entry.clone()))?;
            dev.check(&entry).await?;
            Ok("PEER_PAIRED")
        }
        Command::Check { id } => {
            dev.check(&node(dev, &id)?).await?;
            Ok("PEER_CHECKED")
        }
        Command::Rebind { id, address } => {
            let entry = node(dev, &id)?;
            let (peer, info) = signed_endpoint(dev, &entry, &address).await?;
            let url = format!("http://{}", peer.address);
            let mut updated = entry.clone();
            updated["url"] = json!(url);
            updated["link"] = json!("other");
            updated["links"] = json!([{"url":url,"type":"other"}]);
            updated["backend"] = info["backend"].clone();
            if !dev.service.record_node_observation(&id, &entry, &updated)? {
                return Err(io::Error::other("PEER_REGISTRATION_CHANGED"));
            }
            dev.check(&updated).await?;
            Ok("PEER_REBOUND")
        }
        Command::Remove { id } => {
            let entry = node(dev, &id)?;
            dev.service.replace_node(&id, None)?;
            dev.statuses.lock().expect("peer status").remove(&id);
            if let Some(address) = entry["url"].as_str()
                && let Ok((peer, _)) = signed_endpoint(dev, &entry, address).await
                && dev.client.unpair(&peer).await.is_ok()
            {
                return Ok("PEER_REMOVED");
            }
            Ok("PEER_REMOVED_LOCALLY")
        }
        Command::Revoke { id } => {
            dev.service.revoke(&id)?;
            Ok("PEER_HOST_REVOKED")
        }
    }
}

fn problem(error: io::Error) -> ApiError {
    let code = match error.to_string().as_str() {
        "PEER_INVITATION_INVALID" => "PEER_INVITATION_INVALID",
        "PEER_ALREADY_PAIRED" => "PEER_ALREADY_PAIRED",
        "PEER_PAIR_FAILED" => "PEER_PAIR_FAILED",
        "PEER_PROOF_REQUIRED" => "PEER_PROOF_REQUIRED",
        "PEER_PROOF_REJECTED" => "PEER_PROOF_REJECTED",
        "PEER_REGISTRATION_CHANGED" => "PEER_REGISTRATION_CHANGED",
        "PEER_REGISTRATION_NOT_FOUND" => "PEER_REGISTRATION_NOT_FOUND",
        "PEER_SHARED_RUNTIME_ACTIVE" => "PEER_SHARED_RUNTIME_ACTIVE",
        _ => "WORKSPACE_PEER_UNAVAILABLE",
    };
    ApiError::blocked(code)
}

pub(in crate::http) async fn handle(
    app: Arc<App>,
    method: Method,
    request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    if !app.local_workspace {
        return Err(ApiError::blocked("LOCAL_WORKSPACE_CAPABILITY"));
    }
    match method {
        Method::GET => {
            let dev = app.devices.get().ok_or_else(ApiError::internal)?;
            Ok(ok(view(dev, &app).await.map_err(problem)?))
        }
        Method::POST => {
            let scope: RequestScope = serde_json::from_value(body(request).await?)
                .map_err(|_| ApiError::bad("srv.badJson"))?;
            if scope.epoch != app.epoch || app.shutdown.is_cancelled() {
                return Err(ApiError::blocked("WORKSPACE_COMMAND_SCOPE"));
            }
            let output = tokio::spawn(async move {
                let dev = app.devices.get().ok_or_else(ApiError::internal)?;
                let _guard = dev.peer_changes.lock().await;
                if app.shutdown.is_cancelled() {
                    return Err(ApiError::blocked("WORKSPACE_COMMAND_SCOPE"));
                }
                let code = apply(dev, &app, scope.command).await.map_err(problem)?;
                let mut status = view(dev, &app).await.map_err(problem)?;
                status["result"] = json!(code);
                Ok::<_, ApiError>(status)
            })
            .await
            .map_err(|_| ApiError::internal())??;
            Ok(ok(output))
        }
        _ => Err(ApiError::new(StatusCode::NOT_FOUND, "srv.notFound")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invitation_identifies_one_peer_and_requires_all_fields() {
        let peer = "deadbeef00112233445566778899aabb";
        let code = "ABCD-EFGH-2345";
        let text = format!("192.168.10.5:47317 {peer} {code}");
        assert_eq!(
            invitation(&text).unwrap(),
            ("192.168.10.5:47317", peer, code)
        );
        assert!(invitation(&format!("{text} second")).is_err());
        assert!(invitation(&format!("192.168.10.5:47317 {peer}")).is_err());
        assert!(invitation(&format!("192.168.10.5:47317 invalid {code}")).is_err());
    }
}
