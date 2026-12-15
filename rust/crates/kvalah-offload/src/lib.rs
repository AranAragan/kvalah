//! Workspace-scoped deterministic operations and read-only local delegation.

mod analysis_cache;
#[cfg(test)]
mod analysis_cache_tests;
pub mod delegation;
mod dependency_graph;
pub mod egress;
mod filter;
mod intelligence;
pub mod ipc;
pub mod logic;
mod operations;
pub mod panel;
pub mod queue;
mod scope;
pub mod semantic;
mod syntax;
mod timings;
pub mod typed;

use filter::SecretFilter;
use scope::Scope;
use serde::Deserialize;
use serde_json::Value;
use std::fmt;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

pub use analysis_cache::{AnalysisCacheStats, CacheStats};
pub use dependency_graph::MAX_GRAPH_IMPORTS;
pub use intelligence::MAX_INDEXED_FILES;
pub use syntax::{AST_FILE_BYTES, AST_ITEM_LIMIT, AST_NODE_LIMIT};

pub const OPERATIONS: [&str; 8] = [
    "search",
    "outline",
    "symbols",
    "references",
    "deps",
    "hash",
    "stats",
    "todo",
];
pub const MAX_PATHS: usize = 2_000;
pub const MAX_FILES: usize = 20_000;
pub const MAX_ENTRIES: usize = 200_000;
pub const MAX_SCAN_BYTES: u64 = 256_000_000;
pub const TEXT_FILE_BYTES: u64 = 4_000_000;
pub const HASH_FILE_BYTES: u64 = 50_000_000;
pub const DEFAULT_TIMEOUT_MS: u64 = 20_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidArguments,
    InvalidPattern,
    InvalidSecretPolicy,
    InvalidWorkspace,
    InvalidPath,
    DeniedPath,
    Link,
    NotFound,
    NotRegular,
    TooLarge,
    Changed,
    Binary,
    Sensitive,
    ReadFailed,
    ParseFailed,
    Budget,
    Cancelled,
    Deadline,
}

impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidArguments => "INVALID_ARGUMENTS",
            Self::InvalidPattern => "INVALID_PATTERN",
            Self::InvalidSecretPolicy => "INVALID_SECRET_POLICY",
            Self::InvalidWorkspace => "INVALID_WORKSPACE",
            Self::InvalidPath => "INVALID_PATH",
            Self::DeniedPath => "PATH_DENIED",
            Self::Link => "LINK_DENIED",
            Self::NotFound => "NOT_FOUND",
            Self::NotRegular => "NOT_REGULAR",
            Self::TooLarge => "FILE_TOO_LARGE",
            Self::Changed => "FILE_CHANGED",
            Self::Binary => "NON_TEXT_FILE",
            Self::Sensitive => "SENSITIVE_CONTENT",
            Self::ReadFailed => "READ_FAILED",
            Self::ParseFailed => "PARSE_FAILED",
            Self::Budget => "READ_BUDGET_EXCEEDED",
            Self::Cancelled => "CANCELLED",
            Self::Deadline => "DEADLINE_EXCEEDED",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidArguments => "Invalid arguments for a supported deterministic operation.",
            Self::InvalidPattern => "Invalid or unsupported regular expression or glob.",
            Self::InvalidSecretPolicy => "Invalid or unsupported secret deny pattern.",
            Self::InvalidWorkspace => "The configured workspace is unavailable or uses a link.",
            Self::InvalidPath => "Expected an unambiguous workspace-relative file path.",
            Self::DeniedPath => "Path denied by the workspace or secrets policy.",
            Self::Link => "Linked, reparse, and cross-volume entries are denied.",
            Self::NotFound => "File not found.",
            Self::NotRegular => "Expected a regular file.",
            Self::TooLarge => "File exceeds the operation's byte limit.",
            Self::Changed => "File changed while it was being read.",
            Self::Binary => "Binary or invalid UTF-8 file skipped.",
            Self::Sensitive => "Secret-like content withheld.",
            Self::ReadFailed => "Could not read the workspace entry.",
            Self::ParseFailed => "The native parser could not finish the source tree.",
            Self::Budget => "The operation exhausted its aggregate read budget.",
            Self::Cancelled => "Operation cancelled.",
            Self::Deadline => "Operation exceeded its execution deadline.",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.message())
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone)]
pub struct Control {
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
    timings: Option<Arc<timings::Timings>>,
}

impl Control {
    pub fn new(timeout: Duration) -> Self {
        Self::bounded(timeout, Duration::from_millis(DEFAULT_TIMEOUT_MS))
    }

    fn bounded(timeout: Duration, limit: Duration) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            deadline: Instant::now() + timeout.min(limit),
            timings: std::env::var("KVALAH_OFFLOAD_STAGE_TIMES")
                .ok()
                .filter(|s| matches!(s.as_str(), "1" | "serial"))
                .map(|s| {
                    Arc::new(timings::Timings {
                        sequential: s == "serial",
                        ..Default::default()
                    })
                }),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(Error::Deadline)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Operation {
    Search,
    Outline,
    Symbols,
    References,
    Deps,
    Hash,
    Stats,
    Todo,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Outline => "outline",
            Self::Symbols => "symbols",
            Self::References => "references",
            Self::Deps => "deps",
            Self::Hash => "hash",
            Self::Stats => "stats",
            Self::Todo => "todo",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Request {
    op: Operation,
    pattern: Option<String>,
    regex: Option<bool>,
    case_sensitive: Option<bool>,
    glob: Option<String>,
    context_lines: Option<usize>,
    max_results: Option<usize>,
    paths: Option<Vec<String>>,
    path: Option<String>,
    name: Option<String>,
    fuzzy: Option<bool>,
    full: Option<bool>,
}

impl Request {
    pub fn parse(arguments: Value) -> Result<Self> {
        if arguments
            .as_object()
            .is_none_or(|fields| fields.values().any(Value::is_null))
        {
            return Err(Error::InvalidArguments);
        }
        let request: Self =
            serde_json::from_value(arguments).map_err(|_| Error::InvalidArguments)?;
        let search = request.op == Operation::Search;
        let limits_results = matches!(
            request.op,
            Operation::Search | Operation::Todo | Operation::Symbols | Operation::References
        );
        let valid_pattern = request
            .pattern
            .as_ref()
            .is_some_and(|p| !p.is_empty() && p.encode_utf16().count() <= 300);
        if (search && !valid_pattern)
            || request.name.as_ref().is_some_and(|name| {
                !matches!(request.op, Operation::Symbols | Operation::References)
                    || name.encode_utf16().count() > 300
            })
            || (request.op == Operation::References
                && request.name.as_ref().is_none_or(String::is_empty))
            || (request.op == Operation::Outline
                && (request.path.as_ref().is_none_or(String::is_empty) || request.glob.is_some()))
            || request.path.as_ref().is_some_and(|path| {
                !matches!(request.op, Operation::Outline | Operation::Deps) || path.is_empty()
            })
            || (request.fuzzy.is_some() && request.op != Operation::Symbols)
            || (request.full.is_some() && request.op != Operation::Deps)
            || (!search
                && (request.pattern.is_some()
                    || request.regex.is_some()
                    || request.case_sensitive.is_some()
                    || request.context_lines.is_some()))
            || request
                .glob
                .as_ref()
                .is_some_and(|g| g.encode_utf16().count() > 200)
            || request.context_lines.is_some_and(|n| n > 5)
            || request
                .max_results
                .is_some_and(|n| !limits_results || !(1..=5_000).contains(&n))
            || request.paths.as_ref().is_some_and(|p| {
                request.op != Operation::Hash || request.glob.is_some() || p.len() > MAX_PATHS
            })
        {
            return Err(Error::InvalidArguments);
        }
        Ok(request)
    }
}

pub struct Workspace {
    scope: Scope,
    filter: SecretFilter,
    analysis_cache: Option<analysis_cache::AnalysisCache>,
}

impl Workspace {
    /// The caller explicitly grants read access to this directory.
    pub fn open(root: &Path, deny_patterns: &[String]) -> Result<Self> {
        Ok(Self {
            scope: Scope::open(root)?,
            filter: SecretFilter::new(deny_patterns)?,
            analysis_cache: None,
        })
    }

    /// Enable the memory-only AST and graph cache for this immutable grant.
    pub fn open_with_analysis_cache(root: &Path, deny_patterns: &[String]) -> Result<Self> {
        let mut workspace = Self::open(root, deny_patterns)?;
        workspace.analysis_cache = Some(analysis_cache::AnalysisCache::new());
        Ok(workspace)
    }

    pub fn analysis_cache_stats(&self) -> Option<AnalysisCacheStats> {
        self.analysis_cache.as_ref().map(|cache| cache.stats())
    }

    pub fn clear_analysis_cache(&self) {
        if let Some(cache) = &self.analysis_cache {
            cache.clear();
        }
    }

    /// The interactive panel always supplies a single explicit selector.
    /// Never silently substitute an all-workspace walk for missing input.
    pub fn panel_request(&self, args: Value) -> Result<Request> {
        let r = Request::parse(args)?;
        let path = match r.op {
            Operation::Hash => r
                .paths
                .as_ref()
                .filter(|v| v.len() == 1)
                .map(|v| v[0].as_str()),
            Operation::Outline | Operation::Deps => r.path.as_deref(),
            _ => r.glob.as_deref(),
        }
        .ok_or(Error::InvalidArguments)?;
        if path.is_empty()
            || path.len() > 256
            || path
                .chars()
                .any(|ch| ch.is_control() || "*?[]{}!\\".contains(ch))
            || self.scope.normalize(path, &self.filter)? != path
        {
            return Err(Error::InvalidPath);
        }
        Ok(r)
    }

    pub fn execute(&self, request: Request, control: &Control) -> Result<Value> {
        let start = Instant::now();
        control.check()?;
        let op = request.op;
        let mut result = self.run(request, control)?;
        control.check()?;
        result.insert("level".into(), 1.into());
        result.insert("op".into(), op.name().into());
        result.insert("ms".into(), (start.elapsed().as_millis() as u64).into());
        Ok(Value::Object(result))
    }
}

/// Apply the same built-in secret patterns to an explicit paired prompt. These
/// previews have no workspace grants, tool execution or attachment resolution.
pub fn preview_prompt_allowed(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= 512
        && !text.contains(['<', '>', '[', ']'])
        && !text.chars().any(|c| c.is_control() && c != '\n')
        && SecretFilter::new(&[]).is_ok_and(|filter| !filter.contains_secret(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn declared_scope_and_number_of_operations_are_enforced() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(directory.path(), &[]).unwrap();
        std::fs::write(directory.path().join("value.js"), "export const value = 1;").unwrap();
        for name in OPERATIONS {
            let input = match name {
                "search" => json!({"op":name,"pattern":"value"}),
                "references" => json!({"op":name,"name":"value"}),
                "outline" => json!({"op":name,"path":"value.js"}),
                _ => json!({"op":name}),
            };
            let call = Request::parse(input).unwrap();
            let result = workspace
                .execute(call, &Control::new(Duration::from_secs(2)))
                .unwrap();
            assert_eq!(result["op"], name);
            assert_eq!(result["level"], 1);
        }
        assert!(Request::parse(json!({"op":"outline"})).is_err());
    }

    #[test]
    fn execution_honors_cancelled_and_expired_controls() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(directory.path(), &[]).unwrap();
        let request = || Request::parse(json!({"op":"stats"})).unwrap();
        let expired = Control::new(Duration::ZERO);
        assert_eq!(workspace.execute(request(), &expired), Err(Error::Deadline));
        let cancelled = Control::new(Duration::from_secs(2));
        cancelled.clone().cancel();
        assert_eq!(
            workspace.execute(request(), &cancelled),
            Err(Error::Cancelled)
        );
    }
}
