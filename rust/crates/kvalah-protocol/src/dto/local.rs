use super::{Field, Fields, required_nullable};
use kvalah_core::{ErrorCode, KvalahError, Result, SafeIndex};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum DesktopRpc {
    Ready,
    Request {
        id: SafeIndex,
        method: HttpMethod,
        route: String,
        body: Fields,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancellable: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream: Option<bool>,
    },
    Response {
        id: SafeIndex,
        ok: bool,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        data: Field<Value>,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        error: Field<DesktopRpcError>,
    },
    CancelRequest {
        id: SafeIndex,
    },
    RequestEvent {
        id: SafeIndex,
        event: Fields,
    },
    Event {
        event: Fields,
    },
    Sensors {
        sensors: Fields,
    },
    Broker {
        id: String,
        busy: bool,
    },
    Shutdown,
    Secret {
        id: String,
        op: SecretOperation,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        data: Field<String>,
    },
    SecretReply {
        id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        data: Field<Value>,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        error: Field<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopRpcError {
    pub code: String,
    pub message: String,
    pub status: u16,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub details: Field<Fields>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretOperation {
    Available,
    Seal,
    Open,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OffloadId {
    Number(SafeIndex),
    Text(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OffloadScope {
    Workspace,
    Device,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Interactive,
    Background,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OffloadMethod {
    Compute,
    Status,
    Metrics,
    State,
    Delegate,
    Batch,
    Auto,
    Lease,
    Release,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OffloadError {
    pub name: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum OffloadMessage {
    Hello {
        protocol: SafeIndex,
        token: String,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        client: Field<String>,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        priority: Field<Priority>,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        workspace: Field<String>,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        scope: Field<OffloadScope>,
    },
    Welcome {
        protocol: SafeIndex,
        pid: SafeIndex,
        #[serde(deserialize_with = "required_nullable")]
        model: Option<String>,
        workspace: bool,
        limits: Fields,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        fingerprint: Field<String>,
    },
    Call {
        id: OffloadId,
        method: OffloadMethod,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        args: Field<Fields>,
    },
    Cancel {
        id: OffloadId,
    },
    Result {
        id: OffloadId,
        ok: bool,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        result: Field<Value>,
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        error: Field<OffloadError>,
    },
    Error {
        error: OffloadError,
    },
}

impl OffloadMessage {
    pub fn validate(&self) -> Result<()> {
        fn short(value: &str, maximum: usize) -> bool {
            value.encode_utf16().count() <= maximum
        }
        fn id_ok(id: &OffloadId) -> bool {
            match id {
                OffloadId::Number(_) => true,
                OffloadId::Text(text) => !text.is_empty() && short(text, 64),
            }
        }
        fn err_ok(error: &OffloadError) -> bool {
            short(&error.name, 60) && short(&error.message, 4000)
        }
        let valid = match self {
            Self::Hello {
                token,
                client,
                priority,
                workspace,
                scope,
                ..
            } => {
                !token.is_empty()
                    && short(token, 256)
                    && !matches!(client, Field::Null)
                    && !matches!(priority, Field::Null)
                    && !matches!(scope, Field::Null)
                    && !matches!(client, Field::Value(text) if !short(text, 64))
                    && !matches!(workspace, Field::Value(path) if !short(path, 4096))
            }
            Self::Welcome {
                model, fingerprint, ..
            } => {
                !model.as_ref().is_some_and(|s| !short(s, 400))
                    && !matches!(fingerprint, Field::Value(text) if !short(text, 128))
            }
            Self::Call { id, args, .. } => id_ok(id) && !matches!(args, Field::Null),
            Self::Cancel { id } => id_ok(id),
            Self::Result { id, ok, error, .. } => {
                id_ok(id)
                    && if *ok {
                        error.is_absent()
                    } else {
                        matches!(error, Field::Value(error) if err_ok(error))
                    }
            }
            Self::Error { error } => err_ok(error),
        };
        if valid {
            Ok(())
        } else {
            Err(KvalahError::new(
                ErrorCode::InvalidSchema,
                "invalid Offload wire message",
            ))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidecarCommandKind {
    Probe,
    VerifyModel,
    Preflight,
    Tokenize,
    Train,
    Evaluate,
    ExportPeft,
    ReleaseModel,
    FusionTrain,
    FusionEvaluate,
    FusionCompare,
    FusionGenerate,
    FusionFit,
    FusionMemoryPreflight,
    Permit,
    Stop,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidecarCommand {
    pub cmd: SidecarCommandKind,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub id: Field<String>,
    #[serde(flatten)]
    pub arguments: Fields,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SidecarMessage {
    Result {
        id: String,
        data: Value,
    },
    Error {
        #[serde(default, skip_serializing_if = "Field::is_absent")]
        id: Field<String>,
        code: String,
        message: String,
    },
    PermitRequest {
        id: String,
        step: SafeIndex,
    },
    Step {
        id: String,
        step: SafeIndex,
        loss: f64,
        supervised_tokens: SafeIndex,
        #[serde(flatten)]
        metrics: Fields,
    },
    Loaded {
        id: String,
        #[serde(flatten)]
        metrics: Fields,
    },
    Progress {
        id: String,
        #[serde(flatten)]
        progress: Fields,
    },
    CheckpointRejected {
        id: String,
        reason: String,
    },
    Resumed {
        id: String,
        step: SafeIndex,
    },
    MemoryPhase {
        id: String,
        residency: String,
    },
    FusionText {
        id: String,
        text: String,
        generated_tokens: SafeIndex,
    },
    EvaluationProgress {
        id: String,
        #[serde(flatten)]
        progress: Fields,
    },
    EvaluationSample {
        id: String,
        residency: String,
    },
}
