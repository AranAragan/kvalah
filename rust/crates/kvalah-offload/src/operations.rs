use crate::scope::Budget;
use crate::{
    Control, Error, HASH_FILE_BYTES, MAX_PATHS, Operation, Request, Result, TEXT_FILE_BYTES,
    Workspace,
};
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::LazyLock;

pub(crate) const CODE_GLOB: &str = "**/*.{js,mjs,cjs,jsx,ts,tsx,mts,cts,py,go,rs,java,kt,cs}";
const MAX_LINE: usize = 4_000;
const MAX_MATCHES: usize = 2_000;
const MAX_STATS_FILES: usize = 10_000;

static TODO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)(?:TODO|FIXME|HACK|XXX|BUG)(?-u:\b)[:(]?").expect("static TODO expression")
});
static NESTED_QUANTIFIERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\([^)]*[+*][^)]*\)|\[[^\]]*\][+*]|\\[wsdWSD.][+*])[+*{]")
        .expect("static legacy nested-quantifier check")
});

impl Workspace {
    pub(crate) fn run(&self, request: Request, control: &Control) -> Result<Map<String, Value>> {
        match request.op {
            Operation::Search => {
                let pattern = request.pattern.as_deref().ok_or(Error::InvalidArguments)?;
                let expression = if request.regex.unwrap_or(false) {
                    if NESTED_QUANTIFIERS.is_match(pattern) {
                        return Err(Error::InvalidPattern);
                    }
                    pattern.to_owned()
                } else {
                    regex::escape(pattern)
                };
                let re = compile(&expression, !request.case_sensitive.unwrap_or(false))?;
                self.grep(
                    LineMatch::Regex(&re),
                    request.glob.as_deref(),
                    request.max_results.unwrap_or(200).min(MAX_MATCHES),
                    request.context_lines.unwrap_or(0),
                    control,
                )
            }
            Operation::Todo => self.grep(
                LineMatch::Regex(&TODO),
                request
                    .glob
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .or(Some(CODE_GLOB)),
                request.max_results.unwrap_or(300).min(MAX_MATCHES),
                0,
                control,
            ),
            Operation::Outline => self.outline(&request, control),
            Operation::Symbols => self.symbols(&request, control),
            Operation::Deps => self.deps(&request, control),
            Operation::References => self.grep(
                LineMatch::Word(request.name.as_deref().ok_or(Error::InvalidArguments)?),
                request
                    .glob
                    .as_deref()
                    .filter(|glob| !glob.is_empty())
                    .or(Some(CODE_GLOB)),
                request.max_results.unwrap_or(300).min(MAX_MATCHES),
                0,
                control,
            ),
            Operation::Hash => self.hash(&request, control),
            Operation::Stats => self.stats(request.glob.as_deref(), control),
        }
    }

    fn selected(&self, glob: Option<&str>, control: &Control) -> Result<crate::scope::Walk> {
        self.selected_with(glob, control, |_| false)
    }

    pub(crate) fn selected_with(
        &self,
        glob: Option<&str>,
        control: &Control,
        additional: impl Fn(&str) -> bool,
    ) -> Result<crate::scope::Walk> {
        let glob = glob.filter(|glob| !glob.is_empty());
        let re = glob.map(glob_regex).transpose()?;
        let use_basename = glob.is_some_and(|glob| !glob.contains('/'));
        self.scope.walk(&self.filter, control, |path, name| {
            additional(name)
                || re
                    .as_ref()
                    .is_none_or(|re| re.is_match(path) || (use_basename && re.is_match(name)))
        })
    }

    fn grep(
        &self,
        matcher: LineMatch<'_>,
        glob: Option<&str>,
        max_results: usize,
        context: usize,
        control: &Control,
    ) -> Result<Map<String, Value>> {
        let walk = self.selected(glob, control)?;
        let mut budget = Budget::default();
        let mut matches = Vec::new();
        let mut skipped = Skipped::default();
        let mut files_scanned = 0;
        let mut files_matched = 0;
        let mut total = 0;
        let mut scanned_bytes = 0;
        let mut capped = false;
        let mut line_clipped = false;

        for path in &walk.paths {
            let item = match self.scope.read_text(
                path,
                TEXT_FILE_BYTES,
                &self.filter,
                control,
                &mut budget,
            ) {
                Ok(item) => item,
                Err(Error::Budget) => {
                    capped = true;
                    break;
                }
                Err(e @ (Error::Cancelled | Error::Deadline)) => return Err(e),
                Err(e) => {
                    skipped.add(path, e);
                    continue;
                }
            };
            files_scanned += 1;
            scanned_bytes += item.bytes;
            let (file_matches, clipped) = grep_file(
                matcher,
                path,
                &item.text,
                context,
                max_results,
                &mut matches,
                control,
            )?;
            line_clipped |= clipped;
            files_matched += usize::from(file_matches != 0);
            total += file_matches;
        }

        let kept = matches.len();
        let complete =
            total == kept && skipped.is_empty() && !walk.truncated && !capped && !line_clipped;
        let mut value = [
            ("matches".into(), Value::Array(matches)),
            ("totalMatches".into(), total.into()),
            ("filesScanned".into(), files_scanned.into()),
            ("filesMatched".into(), files_matched.into()),
            ("scannedBytes".into(), scanned_bytes.into()),
            (
                "skipped".into(),
                serde_json::to_value(skipped).map_err(|_| Error::ReadFailed)?,
            ),
            (
                "truncated".into(),
                (total > kept || walk.truncated || capped).into(),
            ),
        ]
        .into_iter()
        .collect::<Map<_, _>>();
        if capped {
            value.insert("scanCapped".into(), true.into());
        }
        if matches!(matcher, LineMatch::Word(_)) {
            value.insert("precision".into(), "textual".into());
            value.insert("complete".into(), complete.into());
            value.insert("lineTruncated".into(), line_clipped.into());
            value.insert("note".into(), "Textual whole-word matches (not type-resolved): may include unrelated identifiers with the same name and miss aliased/re-exported uses.".into());
        }
        if total > kept {
            value.insert(
                "notice".into(),
                format!(
                    "{total} matches, first {kept} returned; narrow with glob or raise maxResults"
                )
                .into(),
            );
        }
        Ok(value)
    }

    fn hash(&self, request: &Request, control: &Control) -> Result<Map<String, Value>> {
        let selected;
        let mut truncated = false;
        let paths = if let Some(paths) = &request.paths {
            paths.as_slice()
        } else {
            selected = self.selected(request.glob.as_deref().or(Some("**/*")), control)?;
            truncated = selected.truncated || selected.paths.len() > MAX_PATHS;
            &selected.paths[..selected.paths.len().min(MAX_PATHS)]
        };
        let mut files = Vec::with_capacity(paths.len());
        let mut combined = Sha256::new();
        let mut budget = Budget::default();

        for input in paths {
            control.check()?;
            let path = match self.scope.normalize(input, &self.filter) {
                Ok(path) => path,
                Err(e) => {
                    files.push(json!({"path":"[withheld]","error":e.code()}));
                    continue;
                }
            };
            match self
                .scope
                .read_text(&path, HASH_FILE_BYTES, &self.filter, control, &mut budget)
            {
                Ok(item) => {
                    let sha = hex_digest(&Sha256::digest(item.text.as_bytes()));
                    combined.update(path.as_bytes());
                    combined.update(b"\0");
                    combined.update(sha.as_bytes());
                    combined.update(b"\n");
                    files.push(json!({"path":path,"sha256":sha,"bytes":item.bytes}));
                }
                Err(Error::Budget) => {
                    files.push(json!({"path":path,"error":Error::Budget.code()}));
                    truncated = true;
                    break;
                }
                Err(e @ (Error::Cancelled | Error::Deadline)) => return Err(e),
                Err(e) => files.push(json!({"path":path,"error":file_reason(e)})),
            }
        }
        let mut value = [
            ("files".into(), Value::Array(files)),
            ("combined".into(), hex_digest(&combined.finalize()).into()),
            ("algorithm".into(), "sha256".into()),
        ]
        .into_iter()
        .collect::<Map<_, _>>();
        if truncated {
            value.insert("truncated".into(), true.into());
        }
        Ok(value)
    }

    fn stats(&self, glob: Option<&str>, control: &Control) -> Result<Map<String, Value>> {
        let walk = self.selected(glob.or(Some("**/*")), control)?;
        let mut counts = BTreeMap::<String, Counts>::new();
        let mut lines = 0;
        let mut bytes = 0;
        let mut budget = Budget::default();
        let mut truncated = walk.truncated || walk.paths.len() > MAX_STATS_FILES;

        for path in walk.paths.iter().take(MAX_STATS_FILES) {
            let item = match self.scope.read_text(
                path,
                TEXT_FILE_BYTES,
                &self.filter,
                control,
                &mut budget,
            ) {
                Ok(item) => item,
                Err(Error::Budget) => {
                    truncated = true;
                    break;
                }
                Err(e @ (Error::Cancelled | Error::Deadline)) => return Err(e),
                Err(_) => continue,
            };
            let extension = Path::new(path)
                .extension()
                .and_then(|part| part.to_str())
                .map_or_else(|| "(none)".to_owned(), |part| format!(".{part}"));
            let count = counts.entry(extension).or_default();
            let n = 1 + item.text.bytes().filter(|&b| b == b'\n').count();
            count.files += 1;
            count.lines += n;
            count.bytes += item.bytes;
            lines += n;
            bytes += item.bytes;
        }
        Ok([
            ("files".into(), walk.paths.len().into()),
            ("lines".into(), lines.into()),
            ("bytes".into(), bytes.into()),
            (
                "byExtension".into(),
                serde_json::to_value(counts).map_err(|_| Error::ReadFailed)?,
            ),
            ("truncated".into(), truncated.into()),
        ]
        .into_iter()
        .collect())
    }
}

pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        hex.push(char::from(HEX[usize::from(byte >> 4)]));
        hex.push(char::from(HEX[usize::from(byte & 15)]));
    }
    hex
}

fn compile(pattern: &str, insensitive: bool) -> Result<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(insensitive)
        .size_limit(1024 * 1024)
        .dfa_size_limit(1024 * 1024)
        .build()
        .map_err(|_| Error::InvalidPattern)
}

fn glob_regex(glob: &str) -> Result<Regex> {
    let glob = glob.strip_prefix("./").unwrap_or(glob);
    let mut tokens = glob.chars().peekable();
    let mut pattern = String::from("^");
    while let Some(c) = tokens.next() {
        match c {
            '*' if tokens.peek() == Some(&'*') => {
                tokens.next();
                if tokens.peek() == Some(&'/') {
                    tokens.next();
                    pattern.push_str("(?:.*/)?");
                } else {
                    pattern.push_str(".*");
                }
            }
            '*' => pattern.push_str("[^/]*"),
            '?' => pattern.push_str("[^/]"),
            '{' if tokens.clone().any(|token| token == '}') => {
                let alternatives: String =
                    tokens.by_ref().take_while(|&token| token != '}').collect();
                pattern.push_str("(?:");
                for (i, alternative) in alternatives.split(',').enumerate() {
                    if i != 0 {
                        pattern.push('|');
                    }
                    for (n, literal) in alternative.split('*').enumerate() {
                        if n != 0 {
                            pattern.push_str("[^/]*");
                        }
                        pattern.push_str(&regex::escape(literal));
                    }
                }
                pattern.push(')');
            }
            other => pattern.push_str(&regex::escape(other.encode_utf8(&mut [0; 4]))),
        }
    }
    pattern.push('$');
    compile(&pattern, false)
}

#[derive(Clone, Copy)]
enum LineMatch<'a> {
    Regex(&'a Regex),
    Word(&'a str),
}

impl LineMatch<'_> {
    fn find(self, line: &str) -> Option<usize> {
        match self {
            Self::Regex(re) => re.find(line).map(|hit| hit.start()),
            Self::Word(name) => {
                // JavaScript word boundaries in the Offload contract are ASCII
                // letters, digits, underscore and dollar, including near Unicode.
                let word = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$');
                let mut offset = 0;
                while let Some(relative) = line.get(offset..)?.find(name) {
                    let start = offset + relative;
                    let end = start + name.len();
                    let left = start
                        .checked_sub(1)
                        .is_some_and(|i| word(line.as_bytes()[i]));
                    let right = line.as_bytes().get(end).is_some_and(|&byte| word(byte));
                    if !left && !right {
                        return Some(start);
                    }
                    offset = start + line[start..].chars().next()?.len_utf8();
                }
                None
            }
        }
    }
}

fn grep_file(
    matcher: LineMatch<'_>,
    path: &str,
    text: &str,
    context: usize,
    max_results: usize,
    matches: &mut Vec<Value>,
    control: &Control,
) -> Result<(usize, bool)> {
    let mut history: VecDeque<&str> = VecDeque::with_capacity(context);
    let mut lines = text.split('\n').enumerate();
    let mut total = 0;
    let mut clipped = false;
    while let Some((i, line)) = lines.next() {
        if i.is_multiple_of(128) {
            control.check()?;
        }
        let line_prefix = utf16_prefix(line, MAX_LINE);
        clipped |= line_prefix.len() < line.len();
        if let Some(found) = matcher.find(line_prefix) {
            total += 1;
            if matches.len() < max_results {
                let trimmed = line_prefix.trim_matches(|c: char| {
                    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
                });
                let column = line_prefix[..found].encode_utf16().count() + 1;
                let mut row = json!({
                    "path":path,"line":i+1,"col":column,"text":utf16_prefix(trimmed,300)
                });
                if context != 0 {
                    row["before"] = json!(
                        history
                            .iter()
                            .map(|line| utf16_prefix(line, 300))
                            .collect::<Vec<_>>()
                    );
                    row["after"] = json!(
                        lines
                            .clone()
                            .take(context)
                            .map(|(_, line)| utf16_prefix(line, 300))
                            .collect::<Vec<_>>()
                    );
                }
                matches.push(row);
            }
        }
        if context != 0 {
            if history.len() == context {
                history.pop_front();
            }
            history.push_back(line);
        }
    }
    Ok((total, clipped))
}

fn utf16_prefix(text: &str, units: usize) -> &str {
    if text.len() <= units {
        return text;
    }
    let mut remaining = units;
    for (offset, ch) in text.char_indices() {
        if ch.len_utf16() > remaining {
            return &text[..offset];
        }
        remaining -= ch.len_utf16();
    }
    text
}

#[derive(Default, Serialize)]
struct Counts {
    files: usize,
    lines: usize,
    bytes: u64,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Skipped {
    too_large: usize,
    binary: usize,
    changed: usize,
    errors: usize,
    sample: Vec<Value>,
}

impl Skipped {
    fn is_empty(&self) -> bool {
        self.too_large == 0 && self.binary == 0 && self.changed == 0 && self.errors == 0
    }

    fn add(&mut self, path: &str, error: Error) {
        let counter = match error {
            Error::TooLarge => &mut self.too_large,
            Error::Changed => &mut self.changed,
            Error::Binary => &mut self.binary,
            _ => &mut self.errors,
        };
        *counter += 1;
        if self.sample.len() < 20 {
            let reason = match error {
                Error::NotFound
                | Error::DeniedPath
                | Error::Link
                | Error::ReadFailed
                | Error::NotRegular => "errors",
                other => file_reason(other),
            };
            self.sample.push(json!({"path":path,"reason":reason}));
        }
    }
}

fn file_reason(error: Error) -> &'static str {
    match error {
        Error::TooLarge => "too-large",
        Error::Changed => "changed",
        Error::Binary => "binary",
        Error::Sensitive => "sensitive",
        _ => error.code(),
    }
}
