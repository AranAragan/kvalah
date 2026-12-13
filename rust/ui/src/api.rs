use futures_util::StreamExt;
use reqwest::{Client, Method, RequestBuilder, Response, Url};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use crate::wire::{Attachment, Envelope, Record};

pub const RECORD_BYTES: usize = (16 << 20) + (4 << 10);
pub const ATTACHMENT_BYTES: usize = 20 << 20;
const ORDINARY_BYTES: usize = 2 << 20;
const EVENT_BYTES: usize = 512 << 10;

#[derive(Debug)]
pub struct Error {
    pub code: Option<String>,
    pub detail: String,
    pub diagnostics: serde_json::Value,
}

impl Error {
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            code: None,
            detail: detail.into(),
            diagnostics: serde_json::Value::Null,
        }
    }

    pub fn is(&self, code: &str) -> bool {
        self.code.as_deref() == Some(code)
    }
}

#[derive(Clone)]
pub struct Api(Arc<Inner>);

struct Inner {
    client: Client,
    origin: Url,
    child: Mutex<Child>,
    bulk: Arc<tokio::sync::Semaphore>,
    reserved: AtomicUsize,
    peak_reserved: AtomicUsize,
}

pub struct BulkReservation {
    inner: Arc<Inner>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for BulkReservation {
    fn drop(&mut self) {
        self.inner.reserved.store(0, Ordering::Relaxed);
    }
}
#[derive(serde::Deserialize)]
struct Ready {
    origin: String,
    token: String,
    backend: String,
}

pub(crate) fn binary(ui: &Path) -> &'static str {
    if ui.extension().is_some_and(|extension| extension == "exe") {
        "kvalah-desktop.exe"
    } else {
        "kvalah-desktop"
    }
}

pub fn start(profile: &Path, registered: bool) -> Result<Api, Error> {
    let exe = std::env::current_exe().map_err(|error| Error::new(error.to_string()))?;
    let package = exe
        .parent()
        .ok_or_else(|| Error::new("Program directory unavailable"))?;
    let public = if cfg!(target_os = "macos") {
        package.join("../Resources/public")
    } else {
        package.join("resources/public")
    };
    let service = package.join(binary(&exe));
    let (public, service) = if !registered || cfg!(debug_assertions) {
        (
            std::env::var_os("KVALAH_WORKSPACE_PUBLIC").map_or(public, PathBuf::from),
            std::env::var_os("KVALAH_WORKSPACE_BACKEND").map_or(service, PathBuf::from),
        )
    } else {
        (public, service)
    };
    let mut command = Command::new(service);
    command
        .arg(if registered {
            "--registered-workspace"
        } else {
            "--local-workspace"
        })
        .arg(profile)
        .env("KVALAH_DESKTOP_PUBLIC", public)
        .env_remove("KVALAH_NATIVE_COMPUTE_FIXTURE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    let mut child = command
        .spawn()
        .map_err(|error| Error::new(error.to_string()))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        let mut line = Vec::new();
        let result = reader
            .take(4096)
            .read_until(b'\n', &mut line)
            .map_err(|_| Error::new("Native service startup output unavailable"))
            .and_then(|_| {
                serde_json::from_slice::<Ready>(&line)
                    .map_err(|_| Error::new(if registered {
                        "Профиль Native Storage не открыт. Закройте прежнюю оболочку и проверьте разрешение на перенос и доступ к системному ключу."
                    } else {
                        "Не удалось открыть локальный профиль Rust Workspace."
                    }))
            });
        let _ = send.send(result);
    });
    let connect = || {
        let ready = receive
            .recv_timeout(Duration::from_secs(20))
            .map_err(|_| Error::new("Native service startup timed out"))??;
        let origin =
            Url::parse(&ready.origin).map_err(|_| Error::new("Invalid native service origin"))?;
        if ready.backend != "rust"
            || origin.scheme() != "http"
            || origin.host_str() != Some("127.0.0.1")
            || origin.port().is_none()
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
            || !origin.username().is_empty()
            || origin.password().is_some()
            || ready.token.len() != 48
            || !ready.token.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(Error::new("Unrecognized native service"));
        }
        let mut headers = reqwest::header::HeaderMap::new();
        let mut token = reqwest::header::HeaderValue::try_from(ready.token)
            .map_err(|_| Error::new("Invalid native service token"))?;
        token.set_sensitive(true);
        headers.insert("X-Local-Token", token);
        headers.insert(
            reqwest::header::ORIGIN,
            reqwest::header::HeaderValue::try_from(ready.origin)
                .map_err(|_| Error::new("Invalid native service origin"))?,
        );
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(4))
            .build()
            .map_err(|_| Error::new("Local HTTP client unavailable"))?;
        Ok((client, origin))
    };
    match connect() {
        Ok((client, origin)) => Ok(Api(Arc::new(Inner {
            client,
            origin,
            child: Mutex::new(child),
            bulk: Arc::new(tokio::sync::Semaphore::new(1)),
            reserved: AtomicUsize::new(0),
            peak_reserved: AtomicUsize::new(0),
        }))),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

impl Api {
    pub fn reserve_bulk(&self, bytes: usize) -> Result<BulkReservation, Error> {
        let permit = self.0.bulk.clone().try_acquire_owned().map_err(|_| {
            Error::new("Дождитесь окончания чтения, экспорта или прикрепления файла.")
        })?;
        self.0.reserved.store(bytes, Ordering::Relaxed);
        self.0.peak_reserved.fetch_max(bytes, Ordering::Relaxed);
        Ok(BulkReservation {
            inner: self.0.clone(),
            _permit: permit,
        })
    }

    pub fn bulk_metrics(&self) -> (usize, usize) {
        (
            self.0.reserved.load(Ordering::Relaxed),
            self.0.peak_reserved.load(Ordering::Relaxed),
        )
    }

    fn request(&self, verb: Method, route: &str) -> RequestBuilder {
        // Routes are application literals. User IDs and search terms enter
        // through URL query serialization and never choose the origin.
        self.0
            .client
            .request(verb, self.0.origin.join(route).expect("fixed local route"))
    }

    pub async fn get<T: DeserializeOwned>(
        &self,
        route: &str,
        query: &[(&str, &str)],
    ) -> Result<T, Error> {
        let response = send(
            self.request(Method::GET, route)
                .query(query)
                .timeout(Duration::from_secs(12)),
        )
        .await?;
        decode(response, ORDINARY_BYTES)
            .await
            .map(|(value, _)| value)
    }

    pub async fn record(&self, id: &str) -> Result<(Record, usize), Error> {
        let _reservation = self.reserve_bulk(2 * RECORD_BYTES)?;
        let response = send(
            self.request(Method::GET, "/api/chats/get")
                .query(&[("id", id)])
                .timeout(Duration::from_secs(12)),
        )
        .await?;
        decode(response, RECORD_BYTES).await
    }

    pub async fn export(&self, id: &str) -> Result<Vec<u8>, Error> {
        let response = send(
            self.request(Method::GET, "/api/export")
                .query(&[("id", id)])
                .timeout(Duration::from_secs(12)),
        )
        .await?;
        let status = response.status();
        let body = bytes(response, RECORD_BYTES).await?;
        if status.is_success() {
            Ok(body)
        } else {
            Err(problem(&body))
        }
    }

    pub async fn upload(
        &self,
        chat: &str,
        name: &str,
        mime: &str,
        bytes: Vec<u8>,
    ) -> Result<Attachment, Error> {
        let response = send(
            self.request(Method::POST, "/api/workspace/upload")
                .query(&[("chatId", chat), ("name", name), ("mime", mime)])
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(bytes)
                .timeout(Duration::from_secs(30)),
        )
        .await?;
        decode(response, ORDINARY_BYTES)
            .await
            .map(|(value, _)| value)
    }

    pub async fn post<T: DeserializeOwned>(
        &self,
        route: &str,
        data: &impl Serialize,
    ) -> Result<T, Error> {
        self.post_with_timeout(route, data, Duration::from_secs(35))
            .await
    }

    pub async fn post_with_timeout<T: DeserializeOwned>(
        &self,
        route: &str,
        data: &impl Serialize,
        timeout: Duration,
    ) -> Result<T, Error> {
        let response = send(
            self.request(Method::POST, route)
                .json(data)
                .timeout(timeout),
        )
        .await?;
        decode(response, ORDINARY_BYTES)
            .await
            .map(|(value, _)| value)
    }

    pub async fn stream(
        &self,
        data: &impl Serialize,
        mut apply: impl FnMut(Envelope) -> bool,
    ) -> Result<(), Error> {
        let response = send(self.request(Method::POST, "/api/chat").json(data)).await?;
        if !response.status().is_success() {
            return Err(problem(&bytes(response, ORDINARY_BYTES).await?));
        }
        let mut source = response.bytes_stream();
        let mut line = Vec::new();
        while let Some(chunk) = source.next().await {
            let chunk = chunk.map_err(|_| Error::new("The stream connection was interrupted."))?;
            for frame in chunk.split_inclusive(|byte| *byte == b'\n') {
                if line.len() + frame.len() > EVENT_BYTES {
                    return Err(Error::new("Stream frame exceeds its limit."));
                }
                line.extend_from_slice(frame);
                if frame.last() == Some(&b'\n') {
                    let event = serde_json::from_slice(&line)
                        .map_err(|_| Error::new("Unrecognized stream event"))?;
                    line.clear();
                    if !apply(event) {
                        return Ok(());
                    }
                }
            }
        }
        Err(Error::new(
            "The stream closed before completion. Checking the saved conversation.",
        ))
    }

    pub fn stop(&self) -> Result<(), Error> {
        let mut child = self
            .0
            .child
            .lock()
            .map_err(|_| Error::new("Native service unavailable"))?;
        child.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(16);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(_)) | Err(_) => {
                    return Err(Error::new("Native service did not acknowledge shutdown"));
                }
                Ok(None) if Instant::now() >= deadline => {
                    return Err(Error::new("Native service is saving the workspace."));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            }
        }
    }
}

async fn send(request: RequestBuilder) -> Result<Response, Error> {
    request
        .send()
        .await
        .map_err(|_| Error::new("The local Rust service is unavailable."))
}

async fn bytes(response: Response, limit: usize) -> Result<Vec<u8>, Error> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(Error::new(
            "This response exceeds the history memory limit.",
        ));
    }
    let initial = response.content_length().unwrap_or(0) as usize;
    let mut body = Vec::with_capacity(initial);
    let mut stream = response.bytes_stream();
    while let Some(part) = stream.next().await {
        let part = part.map_err(|_| Error::new("Incomplete response from the local service."))?;
        if body.len() + part.len() > limit {
            return Err(Error::new(
                "This response exceeds the history memory limit.",
            ));
        }
        body.extend_from_slice(&part);
    }
    Ok(body)
}

fn problem(input: &[u8]) -> Error {
    let response: serde_json::Value = serde_json::from_slice(input).unwrap_or_default();
    Error {
        code: response["code"].as_str().map(str::to_owned),
        diagnostics: response["diagnostics"].clone(),
        detail: response["error"]
            .as_str()
            .unwrap_or("The local service rejected the request.")
            .chars()
            .take(2400)
            .collect(),
    }
}

async fn decode<T: DeserializeOwned>(
    response: Response,
    limit: usize,
) -> Result<(T, usize), Error> {
    let status = response.status();
    let body = bytes(response, limit).await?;
    if !status.is_success() {
        return Err(problem(&body));
    }
    let value = serde_json::from_slice(&body)
        .map_err(|_| Error::new("Incompatible local service response."))?;
    Ok((value, body.len()))
}
