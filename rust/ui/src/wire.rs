use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Session {
    pub protocol: u16,
    pub epoch: String,
    pub mode: String,
    pub capabilities: Capabilities,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Capabilities {
    pub agent: bool,
    pub remote_execution: bool,
    pub enrollment: bool,
    pub delivery: bool,
    pub storage_transfer: bool,
    pub evaluation: bool,
    pub training: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Summary {
    pub id: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub project: Option<Project>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Project {
    pub name: Option<String>,
    pub path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Catalogue {
    pub epoch: String,
    pub chats: Vec<Summary>,
    pub history: Progress,
    pub next: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Progress {
    pub state: String,
    pub revision: u64,
    pub processed: usize,
    pub total: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Record {
    pub id: String,
    pub title: Option<String>,
    pub project: Option<Project>,
    pub messages: Vec<Message>,
    #[serde(rename = "_history")]
    pub persistence: Option<Persistence>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Message {
    pub id: Option<String>,
    pub role: String,
    #[serde(default)]
    pub content: Option<String>,
    pub thinking: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Attachment {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Persistence {
    pub revision: String,
    pub persisted_revision: Option<String>,
    pub pending: bool,
    #[serde(default)]
    pub durability: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingSnapshot {
    pub epoch: String,
    pub pending: Option<PendingRevision>,
    pub journal_blocked: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRevision {
    pub chat_id: String,
    pub persistence: Persistence,
}

#[derive(Debug, Deserialize)]
pub struct SaveReceipt {
    pub epoch: String,
    #[serde(rename = "chatId")]
    pub chat_id: String,
    pub persisted_revision: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ApprovalPage {
    pub text: String,
    pub next: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    pub epoch: String,
    pub run_id: String,
    pub chat_id: String,
    pub sequence: u64,
    #[serde(rename = "type")]
    pub kind: String,
    pub user: Option<Message>,
    pub message: Option<Value>,
    pub text: Option<String>,
    pub id: Option<String>,
    pub code: Option<String>,
    pub name: Option<String>,
    pub args: Option<Value>,
    #[serde(default)]
    pub details_available: bool,
    pub persistence: Option<Persistence>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Command<'a> {
    pub epoch: &'a str,
    pub request_id: &'a str,
    pub chat_id: &'a str,
    pub expected_revision: Option<&'a str>,
    pub text: &'a str,
    pub model: &'a str,
    pub agent: bool,
    pub attachments: &'a [String],
}

#[derive(Debug, Deserialize)]
pub struct TurnLookup {
    pub epoch: String,
    pub turn: Option<Turn>,
}

#[derive(Debug, Deserialize)]
pub struct Turn {
    pub chat: String,
    pub run: String,
    pub terminal: Option<String>,
    pub revision: Option<String>,
    pub persisted_revision: Option<String>,
}
