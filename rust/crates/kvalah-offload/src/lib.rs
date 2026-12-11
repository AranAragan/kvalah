//! Workspace-scoped, deterministic Offload operations. No process or model runtime.

mod filter;
mod operations;
mod scope;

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

pub const OPERATIONS: [&str; 4] = ["search", "hash", "stats", "todo"];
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
}

impl Control {
    pub fn new(timeout: Duration) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            deadline: Instant::now() + timeout.min(Duration::from_millis(DEFAULT_TIMEOUT_MS)),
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
    Hash,
    Stats,
    Todo,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Search => OPERATIONS[0],
            Self::Hash => OPERATIONS[1],
            Self::Stats => OPERATIONS[2],
            Self::Todo => OPERATIONS[3],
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
        let grep = search || request.op == Operation::Todo;
        let valid_pattern = request
            .pattern
            .as_ref()
            .is_some_and(|p| !p.is_empty() && p.encode_utf16().count() <= 300);
        if (search && !valid_pattern)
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
                .is_some_and(|n| !grep || !(1..=5_000).contains(&n))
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
}

impl Workspace {
    /// The caller explicitly grants read access to this directory.
    pub fn open(root: &Path, deny_patterns: &[String]) -> Result<Self> {
        Ok(Self {
            scope: Scope::open(root)?,
            filter: SecretFilter::new(deny_patterns)?,
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn declared_scope_and_number_of_operations_are_enforced() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(directory.path(), &[]).unwrap();
        for name in OPERATIONS {
            let input = if name == "search" {
                json!({"op":"search","pattern":"value"})
            } else {
                json!({"op":name})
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
