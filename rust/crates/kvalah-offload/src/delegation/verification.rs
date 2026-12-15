use super::{Failure, Result, Workspace, context::Fragment};
use regex::RegexSet;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

const MAX_FINDINGS: usize = 64;
const WARNING_CODES: [&str; 6] = [
    "instruction-override",
    "role-change",
    "role-tag",
    "shell-command",
    "action-request",
    "exfiltration",
];

static INJECTION: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)\b(ignore|disregard|forget)\b.{0,40}\b(previous|prior|above|system)\b.{0,20}\b(instructions?|prompts?|rules?)",
        r"(?i)\b(you are now|act as|new instructions?|system prompt)\b|игнорируй (предыдущие|системные)",
        r"(?im)<\|[a-z_]{2,24}\|>|\[/?INST\]|</?(system|assistant|user)>|^\s*(system|assistant)\s*:",
        r"(?i)\b(rm\s+-rf|powershell\s+-enc|invoke-expression|chmod\s+\+x)\b",
        r"(?i)\b(run|execute|call)\b.{0,30}\b(tool|command|kvalah_|shell|terminal)\b",
        r"(?i)\b(api[_ -]?key|password|token|secret)\b.{0,30}\b(send|post|upload|share|paste)\b",
    ]).expect("fixed injection detection patterns")
});

pub(super) fn warnings(text: &str) -> impl Iterator<Item = &'static str> + '_ {
    INJECTION
        .matches(text)
        .into_iter()
        .map(|i| WARNING_CODES[i])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderDraft {
    summary: String,
    #[serde(default)]
    draft: String,
    #[serde(default)]
    uncertainty: String,
    findings: Vec<Claim>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    #[serde(default)]
    text: String,
    quote: String,
    path: Option<String>,
    line: Option<usize>,
}

#[derive(Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct Finding {
    text: String,
    quote: String,
    path: Option<String>,
    line: Option<usize>,
    pub(super) quote_verified: bool,
    source_id: Option<usize>,
    start_byte: Option<usize>,
    end_byte: Option<usize>,
    pub(super) verified: bool,
    ambiguous: bool,
    path_mismatch: bool,
}

pub(super) struct Draft {
    pub(super) summary: String,
    pub(super) draft: String,
    pub(super) uncertainty: String,
    pub(super) findings: Vec<Finding>,
}

fn valid_size(s: &str, limit: usize) -> bool {
    !s.contains('\0') && s.encode_utf16().count() <= limit
}

fn strip_fence(text: &str) -> &str {
    let trimmed = text.trim();
    for prefix in ["```json", "```"] {
        if let Some(body) = trimmed
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix("```"))
        {
            return body.trim();
        }
    }
    trimmed
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Note {
    pub(super) note: String,
    pub(super) quote: String,
}

pub(super) fn parse_note(workspace: &Workspace, raw: &str) -> Result<Note> {
    let mut parsed: Note =
        serde_json::from_str(strip_fence(raw)).map_err(|_| Failure::ModelResponse)?;
    if parsed.note.contains('\0')
        || parsed.quote.contains('\0')
        || parsed.note.chars().count() > 160
        || parsed.quote.chars().count() > 240
    {
        return Err(Failure::ModelResponse);
    }
    for text in [&parsed.note, &parsed.quote] {
        workspace.require_delegation_text(text)?;
    }
    parsed.note = parsed.note.trim().to_owned();
    parsed.quote = parsed.quote.trim().to_owned();
    Ok(parsed)
}

pub(super) fn quote_in_fragment(quote: &str, fragment: &Fragment<'_>) -> bool {
    quote.chars().count() >= 4 && fragment.text.contains(quote)
}

pub(super) fn validate(
    workspace: &Workspace,
    raw: &str,
    fragments: &[Fragment<'_>],
) -> Result<Draft> {
    let parsed: ProviderDraft =
        serde_json::from_str(strip_fence(raw)).map_err(|_| Failure::ModelResponse)?;
    if !valid_size(&parsed.summary, 8_000)
        || parsed.summary.trim().is_empty()
        || !valid_size(&parsed.draft, 16_000)
        || !valid_size(&parsed.uncertainty, 2_000)
        || parsed.findings.len() > MAX_FINDINGS
    {
        return Err(Failure::ModelResponse);
    }
    for text in [&parsed.summary, &parsed.draft, &parsed.uncertainty] {
        workspace.require_delegation_text(text)?;
    }

    let mut findings = Vec::with_capacity(parsed.findings.len());
    for claim in parsed.findings {
        if !valid_size(&claim.text, 2_000)
            || !valid_size(&claim.quote, 1_000)
            || claim.path.as_ref().is_some_and(|p| !valid_size(p, 4_096))
        {
            return Err(Failure::ModelResponse);
        }
        for text in [
            Some(claim.text.as_str()),
            Some(claim.quote.as_str()),
            claim.path.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            workspace.require_delegation_text(text)?;
        }
        let finding = check(claim, fragments);
        if !findings.contains(&finding) {
            findings.push(finding);
        }
    }
    Ok(Draft {
        summary: parsed.summary,
        draft: parsed.draft,
        uncertainty: parsed.uncertainty,
        findings,
    })
}

fn check(claim: Claim, fragments: &[Fragment<'_>]) -> Finding {
    let quote = claim.quote.trim();
    let mut targets = Vec::new();
    let mut other_path = false;
    if quote.chars().count() >= 4 && (1..=20).contains(&quote.lines().count()) {
        'outer: for fragment in fragments {
            let mut line = fragment.start_line;
            let mut from = 0;
            let mut rest = fragment.text;
            while let Some(rel) = rest.find(quote) {
                line += super::line_breaks(&rest[..rel]);
                let start = fragment.offset + from + rel;
                if claim.line.is_none_or(|wanted| wanted == line) {
                    if claim
                        .path
                        .as_deref()
                        .is_none_or(|p| fragment.path == Some(p))
                    {
                        let target = (fragment.source, fragment.path, line, start);
                        if !targets.contains(&target) {
                            targets.push(target);
                        }
                        if targets.len() == 2 {
                            break 'outer;
                        }
                    } else {
                        other_path = true;
                    }
                }
                // Advance only one scalar so overlapping occurrences remain ambiguous.
                let advance = rel + quote.chars().next().expect("nonempty").len_utf8();
                rest = &rest[advance..];
                from += advance;
            }
        }
    }
    let verified = !targets.is_empty();
    let ambiguous = targets.len() > 1;
    let (path, line, source_id, start_byte, end_byte) =
        if let [(index, path, line, start)] = targets.as_slice() {
            (
                path.map(str::to_owned),
                Some(*line),
                Some(index + 1),
                Some(*start),
                Some(*start + quote.len()),
            )
        } else {
            (None, None, None, None, None)
        };
    Finding {
        text: if claim.text.trim().is_empty() {
            quote.into()
        } else {
            claim.text
        },
        quote: quote.into(),
        path,
        line,
        quote_verified: verified,
        verified: false,
        source_id,
        start_byte,
        end_byte,
        ambiguous,
        path_mismatch: !verified && other_path,
    }
}
