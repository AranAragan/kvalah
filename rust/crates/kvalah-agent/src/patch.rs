//! Text decoding, edit matching and bounded multi-file patch planning.
use serde::Serialize;
use std::io;

pub struct Text {
    pub text: String,
    pub bom: bool,
    pub crlf: bool,
    pub utf8: bool,
}

pub fn decode(bytes: &[u8]) -> Text {
    let body = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    let raw = String::from_utf8_lossy(body);
    let crlf = raw.matches("\r\n").count();
    Text {
        text: raw.replace("\r\n", "\n"),
        bom: body.len() != bytes.len(),
        crlf: crlf > raw.matches('\n').count() - crlf,
        utf8: std::str::from_utf8(body).is_ok() && !body.contains(&0),
    }
}

pub fn to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

pub fn encode(text: &str, bom: bool, crlf: bool) -> Vec<u8> {
    let mut result = if bom { vec![0xef, 0xbb, 0xbf] } else { vec![] };
    if crlf {
        result.extend(to_lf(text).replace('\n', "\r\n").bytes());
    } else {
        result.extend(text.bytes());
    }
    result
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Strategy {
    Exact,
    Whitespace,
    Indent,
}

impl Strategy {
    fn normalize(self, s: &str) -> &str {
        match self {
            Self::Exact => s,
            Self::Whitespace => s.trim_end(),
            Self::Indent => s.trim(),
        }
    }
}

const STRATEGIES: [Strategy; 3] = [Strategy::Exact, Strategy::Whitespace, Strategy::Indent];

fn indentation(s: &str) -> &str {
    &s[..s.len() - s.trim_start().len()]
}
fn reindent(text: &str, from: &str, to: &str) -> String {
    if from == to {
        return text.into();
    }
    text.split('\n')
        .map(|l| {
            if !l.trim().is_empty()
                && let Some(tail) = l.strip_prefix(from)
            {
                format!("{to}{tail}")
            } else {
                l.into()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub struct Replacement {
    pub content: String,
    pub count: usize,
    pub strategy: Strategy,
}

pub fn replace_fragment(
    content: &str,
    old: &str,
    replacement: &str,
    all: bool,
) -> io::Result<Replacement> {
    let old = to_lf(old);
    let replacement = to_lf(replacement);
    if old.is_empty() {
        return Err(io::Error::other(
            "old_text must not be empty. Use write_file or append_file to create content.",
        ));
    }
    let mut matches = vec![];
    let mut cursor = 0;
    while let Some(n) = content[cursor..].find(&old) {
        let start = cursor + n;
        matches.push((start, start + old.len(), "", ""));
        cursor = start
            + content[start..]
                .chars()
                .next()
                .expect("nonempty match")
                .len_utf8();
    }
    let mut strategy = Strategy::Exact;
    let mut hint = None;
    if matches.is_empty() {
        let mut offsets = vec![0];
        offsets.extend(content.match_indices('\n').map(|(i, _)| i + 1));
        let lines: Vec<_> = content.split('\n').collect();
        let old_lines: Vec<_> = old.strip_suffix('\n').unwrap_or(&old).split('\n').collect();
        let first = old_lines
            .iter()
            .position(|s| !s.trim().is_empty())
            .unwrap_or(old_lines.len());
        let last = old_lines
            .iter()
            .rposition(|s| !s.trim().is_empty())
            .map(|i| i + 1)
            .unwrap_or(first);
        let wanted = &old_lines[first..last];
        if !wanted.is_empty() {
            for method in [Strategy::Whitespace, Strategy::Indent] {
                for (i, window) in lines.windows(wanted.len()).enumerate() {
                    if window
                        .iter()
                        .zip(wanted)
                        .all(|(a, b)| method.normalize(a) == method.normalize(b))
                    {
                        let end = i + wanted.len() - 1;
                        matches.push((
                            offsets[i],
                            offsets[end] + lines[end].len(),
                            indentation(wanted[0]),
                            indentation(lines[i]),
                        ));
                    }
                }
                if !matches.is_empty() {
                    strategy = method;
                    break;
                }
            }
            if matches.is_empty() {
                let expected = wanted[0].trim();
                let mut best = 0.5;
                for (i, line) in lines.iter().enumerate() {
                    let ready = line.trim();
                    let same = ready
                        .chars()
                        .zip(expected.chars())
                        .filter(|(a, b)| a == b)
                        .count();
                    let score = same as f64
                        / ready.chars().count().max(expected.chars().count()).max(1) as f64;
                    if score > best {
                        best = score;
                        hint = Some(i + 1);
                    }
                }
            }
        }
    }
    if matches.is_empty() {
        let message = if let Some(line) = hint {
            format!(" Closest line: {line}. Read the file around it and copy the text exactly.")
        } else {
            " Read the file again and copy the text exactly.".into()
        };
        return Err(io::Error::other(format!(
            "Fragment not found (checked exact, trailing-whitespace and indentation-insensitive matches).{message}"
        )));
    }
    if matches.len() > 1 && !all {
        return Err(io::Error::other(format!(
            "Expected exactly one matching fragment; found {}. Include more surrounding lines or set replace_all=true.",
            matches.len()
        )));
    }
    let mut output = String::new();
    let mut pos = 0;
    for &(start, end, from, to) in &matches {
        // An overlapping edit has no unambiguous source preimage.
        if start < pos {
            return Err(io::Error::other("Overlapping fragment matches"));
        }
        output.push_str(&content[pos..start]);
        let short = replacement.strip_suffix('\n').unwrap_or(&replacement);
        match strategy {
            Strategy::Indent => output.push_str(&reindent(short, from, to)),
            Strategy::Whitespace => output.push_str(short),
            Strategy::Exact => output.push_str(&replacement),
        }
        pos = end;
    }
    output.push_str(&content[pos..]);
    Ok(Replacement {
        content: output,
        count: matches.len(),
        strategy,
    })
}

#[derive(Default)]
pub struct Hunk {
    pub header: String,
    pub lines: Vec<(char, String)>,
    pub eof: bool,
}
pub enum Operation {
    Add {
        path: String,
        lines: Vec<String>,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<Hunk>,
    },
}
impl Operation {
    pub fn path(&self) -> &str {
        match self {
            Self::Add { path, .. } | Self::Delete { path } | Self::Update { path, .. } => path,
        }
    }
}

fn hunk_line(line: &str) -> (char, String) {
    match line.chars().next() {
        Some(c @ ('-' | '+' | ' ')) => (c, line[1..].into()),
        _ => (' ', line.into()),
    }
}

fn parse_sectioned(text: &str) -> Vec<Operation> {
    let mut operations = vec![];
    for line in text.split('\n') {
        if line.starts_with("*** Begin Patch") {
            continue;
        }
        if line.starts_with("*** End Patch") {
            break;
        }
        if let Some(path) = line
            .strip_prefix("*** Add File:")
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            operations.push(Operation::Add {
                path: path.into(),
                lines: vec![],
            });
            continue;
        }
        if let Some(path) = line
            .strip_prefix("*** Delete File:")
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            operations.push(Operation::Delete { path: path.into() });
            continue;
        }
        if let Some(path) = line
            .strip_prefix("*** Update File:")
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            operations.push(Operation::Update {
                path: path.into(),
                move_to: None,
                hunks: vec![],
            });
            continue;
        }
        match operations.last_mut() {
            Some(Operation::Add { lines, .. }) => {
                lines.push(line.strip_prefix('+').unwrap_or(line).into())
            }
            Some(Operation::Update { move_to, hunks, .. }) => {
                if let Some(path) = line
                    .strip_prefix("*** Move to:")
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    *move_to = Some(path.into());
                } else if let Some(header) = line.strip_prefix("@@") {
                    let header = header.split("@@").next().unwrap_or("").trim();
                    hunks.push(Hunk {
                        header: header.into(),
                        ..Hunk::default()
                    });
                } else if line.starts_with("*** End of File") {
                    if let Some(h) = hunks.last_mut() {
                        h.eof = true;
                    }
                } else {
                    if hunks.is_empty() {
                        hunks.push(Hunk::default());
                    }
                    hunks.last_mut().expect("hunk").lines.push(hunk_line(line));
                }
            }
            _ => {}
        }
    }
    operations
}

fn clean_diff_path(path: &str) -> &str {
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path)
        .split('\t')
        .next()
        .unwrap_or("")
        .trim()
}

fn parse_unified(text: &str) -> Vec<Operation> {
    let mut operations = vec![];
    let mut lines = text.split('\n').peekable();
    let mut seen_hunk = false;
    while let Some(line) = lines.next() {
        if let Some(from) = line.strip_prefix("--- ")
            && let Some(to) = lines.peek().and_then(|l| l.strip_prefix("+++ "))
        {
            lines.next();
            let (from, to) = (clean_diff_path(from), clean_diff_path(to));
            let operation = if from == "/dev/null" {
                Operation::Add {
                    path: to.into(),
                    lines: vec![],
                }
            } else if to == "/dev/null" {
                Operation::Delete { path: from.into() }
            } else {
                Operation::Update {
                    path: from.into(),
                    move_to: (from != to).then(|| to.into()),
                    hunks: vec![],
                }
            };
            operations.push(operation);
            seen_hunk = false;
            continue;
        }
        if [
            "diff --git",
            "index ",
            "new file mode",
            "deleted file mode",
            "\\ No newline",
        ]
        .iter()
        .any(|p| line.starts_with(p))
        {
            continue;
        }
        if line.starts_with("@@") {
            seen_hunk = true;
            if let Some(Operation::Update { hunks, .. }) = operations.last_mut() {
                hunks.push(Hunk::default());
            }
        } else if seen_hunk {
            match operations.last_mut() {
                Some(Operation::Add { lines, .. }) => {
                    if let Some(content) = line.strip_prefix('+') {
                        lines.push(content.into());
                    }
                }
                Some(Operation::Update { hunks, .. }) => {
                    if let Some(h) = hunks.last_mut() {
                        h.lines.push(hunk_line(line));
                    }
                }
                _ => {}
            }
        }
    }
    operations
}

pub fn parse(input: &str) -> io::Result<Vec<Operation>> {
    let text = to_lf(input);
    let text = text
        .strip_prefix("```")
        .and_then(|s| s.split_once('\n').map(|(_, s)| s))
        .unwrap_or(&text);
    let text = text
        .trim_end_matches(['\r', '\n'])
        .strip_suffix("\n```")
        .unwrap_or(text);
    let mut ops = if text.lines().any(|l| {
        [
            "*** Begin Patch",
            "*** Add File",
            "*** Update File",
            "*** Delete File",
        ]
        .iter()
        .any(|p| l.starts_with(p))
    }) {
        parse_sectioned(text)
    } else if text.lines().any(|l| l.starts_with("--- "))
        && text.lines().any(|l| l.starts_with("+++ "))
    {
        parse_unified(text)
    } else {
        return Err(io::Error::other(
            "Patch format not recognized. Use *** Begin Patch and an explicit file operation.",
        ));
    };
    if ops.is_empty() || ops.len() > 256 {
        return Err(io::Error::other(
            "Patch must contain 1–256 file operations.",
        ));
    }
    for op in &mut ops {
        match op {
            Operation::Add { lines, .. } => {
                if lines.last().is_some_and(|s| s.is_empty()) {
                    lines.pop();
                }
            }
            Operation::Update { hunks, .. } => {
                for h in hunks {
                    while h
                        .lines
                        .last()
                        .is_some_and(|(op, line)| *op == ' ' && line.is_empty())
                    {
                        h.lines.pop();
                    }
                }
            }
            _ => {}
        }
    }
    Ok(ops)
}

fn locate(lines: &[String], wanted: &[&str], start: usize) -> Option<usize> {
    if start > lines.len() || wanted.is_empty() {
        return None;
    }
    STRATEGIES.into_iter().find_map(|strategy| {
        lines[start..]
            .windows(wanted.len())
            .position(|rows| {
                rows.iter()
                    .zip(wanted)
                    .all(|(a, b)| strategy.normalize(a) == strategy.normalize(b))
            })
            .map(|i| i + start)
    })
}

pub fn apply_hunks(content: &str, hunks: &[Hunk], file: &str) -> io::Result<String> {
    let mut lines: Vec<_> = content.split('\n').map(str::to_owned).collect();
    let mut cursor = 0;
    for (i, hunk) in hunks.iter().enumerate() {
        let old: Vec<_> = hunk
            .lines
            .iter()
            .filter(|(op, _)| *op != '+')
            .map(|(_, s)| s.as_str())
            .collect();
        let next: Vec<_> = hunk
            .lines
            .iter()
            .filter(|(op, _)| *op != '-')
            .map(|(_, s)| s.as_str())
            .collect();
        let header = (!hunk.header.is_empty())
            .then(|| locate(&lines, &[&hunk.header], cursor))
            .flatten();
        let at = if old.is_empty() {
            header
                .filter(|_| !hunk.eof)
                .map(|at| at + 1)
                .unwrap_or_else(|| {
                    lines.len() - usize::from(lines.last().is_some_and(|s| s.is_empty()))
                })
        } else {
            locate(&lines,&old,header.unwrap_or(cursor)).or_else(||locate(&lines,&old,cursor)).or_else(||locate(&lines,&old,0))
                    .ok_or_else(||io::Error::other(format!("{file}: hunk {} did not match. First expected line: {:?}. Read the file and regenerate the patch with exact context lines.",i+1,old[0])))?
        };
        let replaced =
            if !old.is_empty() && lines[at].trim() == old[0].trim() && lines[at] != old[0] {
                let from = indentation(old[0]);
                let to = indentation(&lines[at]);
                next.iter()
                    .map(|s| {
                        s.strip_prefix(from)
                            .map(|tail| format!("{to}{tail}"))
                            .unwrap_or_else(|| (*s).into())
                    })
                    .collect::<Vec<_>>()
            } else {
                next.iter().map(|s| (*s).into()).collect()
            };
        cursor = at + replaced.len();
        lines.splice(at..at + old.len(), replaced);
    }
    Ok(lines.join("\n"))
}

fn edits<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(char, &'a str)> {
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..]
        .iter()
        .rev()
        .zip(b[pre..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (x, y) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let (n, m) = (x.len() as isize, y.len() as isize);
    let max = (n + m) as usize;
    let mut ops: Vec<_> = a[..pre].iter().map(|s| (' ', *s)).collect();
    let mut middle = None;
    if max > 0 && x.len().saturating_mul(y.len()) <= 25_000_000 && max <= 20_000 {
        let off = max as isize + 1;
        let len = 2 * max + 2;
        let mut v = vec![0isize; len];
        let mut trace = vec![];
        'distance: for d in 0..=max.min(3000).min(4_000_000 / len) {
            trace.push(v.clone());
            let d = d as isize;
            for k in (-d..=d).step_by(2) {
                let at = (off + k) as usize;
                let mut i = if k == -d || (k != d && v[at - 1] < v[at + 1]) {
                    v[at + 1]
                } else {
                    v[at - 1] + 1
                };
                let mut j = i - k;
                while i < n && j < m && x[i as usize] == y[j as usize] {
                    i += 1;
                    j += 1;
                }
                v[at] = i;
                if i >= n && j >= m {
                    let mut script = vec![];
                    let (mut i, mut j) = (n, m);
                    for (d, row) in trace.iter().enumerate().rev() {
                        let (k, d) = (i - j, d as isize);
                        let prev = if k == -d
                            || (k != d && row[(off + k - 1) as usize] < row[(off + k + 1) as usize])
                        {
                            k + 1
                        } else {
                            k - 1
                        };
                        let pi = if d == 0 {
                            0
                        } else {
                            row[(off + prev) as usize]
                        };
                        let pj = if d == 0 { 0 } else { pi - prev };
                        while i > pi && j > pj {
                            script.push((' ', x[i as usize - 1]));
                            i -= 1;
                            j -= 1;
                        }
                        if d > 0 {
                            if i == pi {
                                script.push(('+', y[pj as usize]));
                            } else {
                                script.push(('-', x[pi as usize]));
                            }
                        }
                        i = pi;
                        j = pj;
                    }
                    script.reverse();
                    middle = Some(script);
                    break 'distance;
                }
            }
        }
    }
    ops.extend(middle.unwrap_or_else(|| {
        x.iter()
            .map(|s| ('-', *s))
            .chain(y.iter().map(|s| ('+', *s)))
            .collect()
    }));
    ops.extend(b[b.len() - suf..].iter().map(|s| (' ', *s)));
    ops
}

pub fn unified_diff(before: Option<&str>, after: Option<&str>, file: &str) -> String {
    let left = before.map(to_lf);
    let right = after.map(to_lf);
    let a: Vec<_> = left
        .as_ref()
        .map(|s| s.split('\n').collect())
        .unwrap_or_default();
    let b: Vec<_> = right
        .as_ref()
        .map(|s| s.split('\n').collect())
        .unwrap_or_default();
    let ops = edits(&a, &b);
    let mut pos = vec![];
    let (mut a_index, mut b_index) = (0, 0);
    for (op, _) in &ops {
        pos.push((a_index, b_index));
        if *op != '+' {
            a_index += 1;
        }
        if *op != '-' {
            b_index += 1;
        }
    }
    let mut body = String::new();
    let mut i = 0;
    while i < ops.len() {
        if ops[i].0 == ' ' {
            i += 1;
            continue;
        }
        let start = i.saturating_sub(3);
        let mut end = i;
        while end < ops.len() {
            if ops[end].0 != ' ' {
                end += 1;
                continue;
            }
            let gap = ops[end..].iter().take_while(|(op, _)| *op == ' ').count();
            if end + gap == ops.len() || gap > 6 {
                end = (end + 3).min(ops.len());
                break;
            }
            end += gap;
        }
        let hunk = &ops[start..end];
        let (a, b) = pos[start];
        let ac = hunk.iter().filter(|(op, _)| *op != '+').count();
        let bc = hunk.iter().filter(|(op, _)| *op != '-').count();
        body.push_str(&format!(
            "\n@@ -{},{} +{},{} @@",
            a + usize::from(ac > 0),
            ac,
            b + usize::from(bc > 0),
            bc
        ));
        for (op, line) in hunk {
            body.push('\n');
            body.push(*op);
            body.push_str(line);
        }
        i = end;
    }
    if body.is_empty() {
        return body;
    }
    let path = |side, optional: Option<&str>| {
        if optional.is_some() {
            format!("{side}/{file}")
        } else {
            "/dev/null".into()
        }
    };
    let diff = format!("--- {}\n+++ {}{body}", path('a', before), path('b', after));
    let show = crate::context::prefix(&diff, 14000);
    if show.len() < diff.len() {
        format!("{show}\n[diff truncated]")
    } else {
        diff
    }
}

pub fn diff_stats(diff: &str) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    for line in diff.split('\n') {
        if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed += 1;
        }
    }
    (added, removed)
}
