//! Read-only local-model delegation. Source access is always mediated by Workspace.

mod bundle;
mod context;
#[cfg(test)]
mod engine_tests;
mod verification;

pub use context::{Budget, Call, CallReply, Model, Strategy};

use crate::{Control, Error, Workspace, scope};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashSet, fmt, time::Duration};

const MAX_INPUT_BYTES: usize = 512 * 1024;
const MAX_PATHS: usize = 32;
const MAX_INSTRUCTION: usize = 4_000;
const MAX_INLINE: usize = 24_000;
const MAX_QUERY: usize = 500;
const MAX_DELEGATION_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Workspace(Error),
    InvalidTask,
    ContextOverflow,
    Tokenizer,
    ModelUnavailable,
    ModelResponse,
    ModelOutputLimit,
    ModelTimeout,
    ModelInterrupted,
    ResourceBusy,
    ResourceDenied,
    QuiescenceUnconfirmed,
}

impl Failure {
    pub fn code(self) -> &'static str {
        match self {
            Self::Workspace(e) => e.code(),
            Self::InvalidTask => "INVALID_DELEGATION_TASK",
            Self::ContextOverflow => "CONTEXT_OVERFLOW",
            Self::Tokenizer => "TOKENIZER_ERROR",
            Self::ModelUnavailable => "LOCAL_MODEL_UNAVAILABLE",
            Self::ModelResponse => "INVALID_MODEL_RESPONSE",
            Self::ModelOutputLimit => "MODEL_OUTPUT_LIMIT",
            Self::ModelTimeout => "LOCAL_MODEL_TIMEOUT",
            Self::ModelInterrupted => "LOCAL_MODEL_INTERRUPTED",
            Self::ResourceBusy => "RESOURCE_BUSY",
            Self::ResourceDenied => "RESOURCE_DENIED",
            Self::QuiescenceUnconfirmed => "RESOURCE_QUIESCENCE_UNCONFIRMED",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Workspace(e) => e.message(),
            Self::InvalidTask => "Invalid read-only delegation task.",
            Self::ContextOverflow => "Task does not fit the verified model context budget.",
            Self::Tokenizer => "The local model tokenizer did not return a valid count.",
            Self::ModelUnavailable => "The configured local model is unavailable.",
            Self::ModelResponse => "The local model returned an invalid or incomplete draft.",
            Self::ModelOutputLimit => "The local model exhausted its bounded response budget.",
            Self::ModelTimeout => "The local model exceeded its execution deadline.",
            Self::ModelInterrupted => "The local model stream ended without a terminal result.",
            Self::ResourceBusy => "The shared resource authority is busy.",
            Self::ResourceDenied => "The shared resource authority declined the request.",
            Self::QuiescenceUnconfirmed => {
                "The previous model execution has no confirmed terminal state."
            }
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.message())
    }
}

impl std::error::Error for Failure {}

impl From<Error> for Failure {
    fn from(value: Error) -> Self {
        Self::Workspace(value)
    }
}

pub type Result<T> = std::result::Result<T, Failure>;

impl Control {
    pub fn for_delegation(timeout: Duration) -> Self {
        Self::bounded(timeout, MAX_DELEGATION_TIMEOUT)
    }

    pub fn remaining(&self) -> Duration {
        self.deadline
            .saturating_duration_since(std::time::Instant::now())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    Summarize,
    Logs,
    Documentation,
    Tests,
    Review,
    Transform,
}

impl TaskKind {
    fn name(self) -> &'static str {
        match self {
            Self::Summarize => "summarize",
            Self::Logs => "logs",
            Self::Documentation => "documentation",
            Self::Tests => "tests",
            Self::Review => "review",
            Self::Transform => "transform",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Grounding {
    #[default]
    Draft,
    Evidence,
    Safe,
    Extract,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Task {
    #[serde(default)]
    grounding: Grounding,
    kind: TaskKind,
    instruction: String,
    #[serde(default)]
    context: String,
    paths: Option<Vec<String>>,
    tail_bytes: Option<usize>,
    query: Option<String>,
    #[serde(default)]
    strategy: Strategy,
}

impl Task {
    pub fn deterministic(&self) -> bool {
        self.grounding == Grounding::Extract
    }

    pub fn inline_only(&self) -> bool {
        self.paths.is_none()
    }

    pub fn parse(value: Value) -> Result<Self> {
        if value
            .as_object()
            .is_none_or(|fields| fields.values().any(Value::is_null))
        {
            return Err(Failure::InvalidTask);
        }
        let task: Self = serde_json::from_value(value).map_err(|_| Failure::InvalidTask)?;
        let path_count = task.paths.as_ref().map_or(0, Vec::len);
        if task.instruction.trim().is_empty()
            || task.instruction.encode_utf16().count() > MAX_INSTRUCTION
            || task.instruction.contains('\0')
            || task.context.encode_utf16().count() > MAX_INLINE
            || task.context.contains('\0')
            || task.query.as_ref().is_some_and(|query| {
                query.encode_utf16().count() > MAX_QUERY || query.contains('\0')
            })
            || task.paths.is_some() && !(1..=MAX_PATHS).contains(&path_count)
            || task
                .tail_bytes
                .is_some_and(|bytes| bytes == 0 || path_count == 0)
            || path_count == 0 && task.context.trim().is_empty()
        {
            return Err(Failure::InvalidTask);
        }
        Ok(task)
    }
}

pub struct PreparedTask {
    grounding: Grounding,
    kind: TaskKind,
    instruction: String,
    query: Option<String>,
    strategy: Strategy,
    sources: Vec<Source>,
}

struct Source {
    digest: String,
    starts_at_line: bool,
    path: Option<String>,
    text: String,
    original_bytes: usize,
    hidden_entity: bool,
    offset_bytes: usize,
    first_line: usize,
}

impl Source {
    fn new(
        path: Option<String>,
        mut text: String,
        tail_bytes: Option<usize>,
        lookup: Option<&str>,
    ) -> Self {
        use sha2::{Digest, Sha256};
        let digest = crate::operations::hex_digest(&Sha256::digest(text.as_bytes()));
        let original_bytes = text.len();
        let mut start = original_bytes.saturating_sub(tail_bytes.unwrap_or(original_bytes));
        while !text.is_char_boundary(start) {
            start += 1;
        }
        let first_line = 1 + line_breaks(&text[..start]);
        let starts_at_line = start == 0 || text.as_bytes()[start - 1] == b'\n';
        // Only a one-bit veto survives clipping. No omitted bytes reach the provider,
        // response or a cache. Include the entire cut line to catch a split identifier.
        let hidden_entity = start > 0
            && lookup.is_none_or(|key| {
                let end = if starts_at_line {
                    start
                } else {
                    text[start..].find('\n').map_or(text.len(), |n| start + n)
                };
                text[..end]
                    .split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_')))
                    .any(|word| word == key)
            });
        if start > 0 {
            text.drain(..start);
        }
        Self {
            path,
            text,
            digest,
            starts_at_line,
            original_bytes,
            hidden_entity,
            offset_bytes: start,
            first_line,
        }
    }
}

fn line_breaks(text: &str) -> usize {
    text.bytes().filter(|&b| b == b'\n').count()
}

impl Workspace {
    /// Local workspace identity. Transport authentication remains required.
    pub fn delegation_scope(&self) -> String {
        use sha2::{Digest, Sha256};

        let mut hash = Sha256::new();
        hash.update(b"kvalah-delegation-authority/2");
        hash.update(self.scope.binding().as_bytes());
        for pattern in self.filter.patterns() {
            hash.update((pattern.len() as u64).to_le_bytes());
            hash.update(pattern.as_bytes());
        }
        crate::operations::hex_digest(&hash.finalize())
    }

    pub fn check_delegation_input(&self, task: &Task) -> Result<()> {
        self.require_delegation_text(&task.instruction)?;
        self.require_delegation_text(&task.context)?;
        if let Some(query) = &task.query {
            self.require_delegation_text(query)?;
        }
        if let Some(paths) = &task.paths {
            for path in paths {
                self.scope.normalize(path, &self.filter)?;
            }
        }
        Ok(())
    }

    pub fn prepare_delegation(&self, task: Task, control: &Control) -> Result<PreparedTask> {
        control.check()?;
        self.check_delegation_input(&task)?;
        let mut sources = Vec::new();
        let mut remaining = MAX_INPUT_BYTES;
        if !task.context.trim().is_empty() {
            remaining -= task.context.len();
            sources.push(Source::new(None, task.context, None, None));
        }
        let mut checked = HashSet::new();
        let mut read_budget = scope::Budget::default();
        for path in task.paths.unwrap_or_default() {
            let relative = self.scope.normalize(&path, &self.filter)?;
            if !checked.insert(relative.clone()) {
                continue;
            }
            let text = self.scope.read_text(
                &relative,
                remaining as u64,
                &self.filter,
                control,
                &mut read_budget,
            )?;
            remaining -= text.text.len();
            sources.push(Source::new(
                Some(relative),
                text.text,
                task.tail_bytes,
                context::evidence::question_entity(&task.instruction),
            ));
        }
        control.check()?;
        if sources.iter().all(|source| source.text.trim().is_empty()) {
            return Err(Failure::InvalidTask);
        }
        Ok(PreparedTask {
            grounding: task.grounding,
            kind: task.kind,
            instruction: task.instruction,
            query: task.query,
            strategy: task.strategy,
            sources,
        })
    }

    fn require_delegation_text(&self, value: &str) -> Result<()> {
        if self.filter.contains_secret(value) {
            return Err(Error::Sensitive.into());
        }
        Ok(())
    }

    /// Summarize bounded, policy-checked inputs without forwarding their contents.
    /// The Desktop always re-opens paths under its own grant before execution.
    pub fn routing_inputs(
        &self,
        task: Task,
        seen: &[String],
        control: &Control,
    ) -> Result<(usize, usize, bool, String, usize)> {
        let key = |p: &str| -> Result<String> {
            let name = self.scope.normalize(p, &self.filter)?;
            Ok(if cfg!(any(windows, target_os = "macos")) {
                name.to_lowercase()
            } else {
                name
            })
        };
        let mut known = seen
            .iter()
            .map(|p| key(p))
            .collect::<Result<HashSet<_>>>()?;
        let prepared = self.prepare_delegation(task, control)?;
        let (mut fresh, mut files) = (0, 0);
        for source in &prepared.sources {
            if let Some(name) = &source.path {
                if known.insert(key(name)?) && !source.text.trim().is_empty() {
                    files += 1;
                    fresh += source.original_bytes;
                }
            } else {
                fresh += source.original_bytes;
            }
        }
        let (snapshot, _, _) = bundle::manifest(self, &prepared)?;
        let read = prepared
            .sources
            .iter()
            .filter(|s| s.path.is_some())
            .map(|s| s.original_bytes)
            .sum();
        Ok((
            fresh,
            files,
            context::evidence::lookup(&prepared),
            snapshot,
            read,
        ))
    }

    pub fn extract_records(&self, task: Task, control: &Control) -> Result<Value> {
        if !task.deterministic() {
            return Err(Failure::InvalidTask);
        }
        let prepared = self.prepare_delegation(task, control)?;
        context::evidence::extract(self, &prepared, control)
    }

    pub async fn execute_delegation(
        &self,
        task: PreparedTask,
        model: &mut impl Model,
        budget: Budget,
        control: &Control,
    ) -> Result<Value> {
        context::execute(self, task, model, budget, control).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_task_denies_provider_and_unknown_fields() {
        assert!(
            Task::parse(json!({"kind":"summarize","instruction":"State a fact","context":"one"}))
                .is_ok()
        );
        for input in [
            json!({"kind":"summarize","instruction":"State a fact","context":"one","provider":"https://example.org"}),
            json!({"kind":"summarize","instruction":"State a fact","context":"one","paths":null}),
            json!({"kind":"logs","instruction":"Read logs","paths":[]}),
            json!({"kind":"logs","instruction":"Read logs","context":"one","tailBytes":10}),
        ] {
            assert!(matches!(Task::parse(input), Err(Failure::InvalidTask)));
        }
    }

    #[test]
    fn path_scope_secrets_and_tail_are_checked_before_model_use() {
        let dir = tempfile::tempdir().unwrap();
        let work = Workspace::open(dir.path(), &["project-private-marker".into()]).unwrap();
        std::fs::write(dir.path().join("sample.log"), "first\nnext\nПривет 🌍\n").unwrap();
        std::fs::write(dir.path().join("private.txt"), "project-private-marker").unwrap();
        let control = Control::for_delegation(Duration::from_secs(2));
        let prepare = |args| work.prepare_delegation(Task::parse(args).unwrap(), &control);
        let prepared = prepare(json!({
            "kind":"logs","instruction":"Read logs","paths":["sample.log", "./sample.log"],
            "tailBytes":"Привет 🌍\n".len()
        }))
        .unwrap();
        assert_eq!(prepared.sources.len(), 1);
        assert_eq!(prepared.sources[0].text, "Привет 🌍\n");
        assert_eq!(prepared.sources[0].first_line, 3);
        assert_eq!(prepared.sources[0].offset_bytes, 11);
        assert!(matches!(
            prepare(json!({
                "kind":"review","instruction":"Read source","paths":["../outside"]
            })),
            Err(Failure::Workspace(Error::InvalidPath))
        ));
        assert!(matches!(
            prepare(json!({
                "kind":"review","instruction":"Read source","paths":["private.txt"],"tailBytes":1
            })),
            Err(Failure::Workspace(Error::Sensitive))
        ));
        assert!(matches!(
            prepare(json!({
                "kind":"summarize","instruction":"Read source","context":"project-private-marker"
            })),
            Err(Failure::Workspace(Error::Sensitive))
        ));
    }
}
