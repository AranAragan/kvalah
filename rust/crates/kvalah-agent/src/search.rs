//! Bounded read-only traversal, search and symbol outlines.
use crate::{context::prefix, workspace::Workspace};
use kvalah_storage::Directory;
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

const HEAVY: &[&str] = &[
    "node_modules",
    ".git",
    ".kvalah",
    ".venv",
    "venv",
    "env",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".tox",
    "target",
    "obj",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".gradle",
    ".vs",
    ".idea",
    "dist",
    "build",
    "out",
    "vendor",
    "coverage",
    ".cache",
    ".parcel-cache",
    ".turbo",
];
const BINARY: &[&str] = &[
    "exe", "dll", "pdb", "so", "dylib", "bin", "pak", "png", "jpg", "jpeg", "gif", "webp", "ico",
    "bmp", "zip", "7z", "rar", "gz", "tgz", "xz", "pdf", "doc", "docx", "xls", "xlsx", "ppt",
    "pptx", "mp3", "mp4", "wav", "ogg", "mov", "avi", "woff", "woff2", "ttf", "otf", "eot",
    "class", "jar", "pyc", "o", "a", "lib", "node", "wasm", "db", "sqlite",
];

fn wildcard(glob: &str) -> String {
    let mut source = String::new();
    let mut chars = glob.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' => {
                if chars.peek() == Some(&'*') {
                    chars.next();
                    if chars.peek() == Some(&'/') {
                        chars.next();
                        source.push_str("(?:.*/)?");
                    } else {
                        source.push_str(".*");
                    }
                } else {
                    source.push_str("[^/]*");
                }
            }
            '?' => source.push_str("[^/]"),
            '[' if chars.clone().any(|c| c == ']') => {
                source.push('[');
                if chars.peek() == Some(&'!') {
                    chars.next();
                    source.push('^');
                }
                for next in chars.by_ref() {
                    if next == '\\' {
                        source.push('\\');
                    }
                    source.push(next);
                    if next == ']' {
                        break;
                    }
                }
            }
            '{' if chars.clone().any(|c| c == '}') => {
                let mut pattern = String::new();
                for next in chars.by_ref() {
                    if next == '}' {
                        break;
                    }
                    pattern.push(next);
                }
                source.push_str("(?:");
                source.push_str(
                    &pattern
                        .split(',')
                        .map(|s| regex::escape(s).replace("\\*", "[^/]*"))
                        .collect::<Vec<_>>()
                        .join("|"),
                );
                source.push(')');
            }
            _ => source.push_str(&regex::escape(&c.to_string())),
        }
    }
    source
}

fn compile(source: &str, insensitive: bool) -> io::Result<Regex> {
    RegexBuilder::new(source)
        .case_insensitive(insensitive)
        .size_limit(2 << 20)
        .build()
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid or unsupported search pattern",
            )
        })
}

struct Rule {
    base: String,
    negate: bool,
    only_directory: bool,
    pattern: Regex,
}

fn load_rules(dir: &Directory, name: &str, base: &str, rules: &mut Vec<Rule>) {
    let Ok(Some(data)) = dir.read(name, 256_000) else {
        return;
    };
    let text = String::from_utf8_lossy(&data);
    for line in text.lines() {
        if line.trim().is_empty()
            || line.starts_with('#')
            || line.len() > 4096
            || rules.len() >= 4096
        {
            continue;
        }
        let line = if line.trim_end().ends_with('\\') {
            line
        } else {
            line.trim_end()
        };
        let neg = line.strip_prefix('!');
        let line = neg.unwrap_or(line);
        let line = line.strip_prefix('\\').unwrap_or(line);
        let only_directory = line.ends_with('/');
        let line = line.strip_suffix('/').unwrap_or(line);
        let anchored = line.contains('/');
        let line = line.strip_prefix('/').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let start = if anchored { "^" } else { "(?:^|/)" };
        if let Ok(pattern) = compile(&format!("{start}{}(?:/.*)?$", wildcard(line)), false) {
            rules.push(Rule {
                base: base.into(),
                negate: neg.is_some(),
                only_directory,
                pattern,
            });
        }
    }
}

fn ignored(rules: &[Rule], path: &str, directory: bool) -> bool {
    rules
        .iter()
        .filter(|rule| !rule.only_directory || directory)
        .rfind(|rule| {
            let candidate = if rule.base.is_empty() {
                Some(path)
            } else {
                path.strip_prefix(&rule.base)
                    .and_then(|s| s.strip_prefix('/'))
            };
            candidate.is_some_and(|s| !s.is_empty() && rule.pattern.is_match(s))
        })
        .is_some_and(|r| !r.negate)
}

fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[derive(Serialize)]
pub struct Entry {
    pub path: String,
    pub directory: bool,
}

pub struct Walk {
    pub files: Vec<Entry>,
    pub truncated: bool,
}

struct Scan {
    records: Vec<Entry>,
    max_depth: usize,
    limit: usize,
    include_dirs: bool,
    buffer: Vec<Rule>,
    scanned: usize,
}
impl Scan {
    fn visit(&mut self, dir: &Directory, relative: &Path, depth: usize) {
        if depth > self.max_depth || self.records.len() >= self.limit || self.scanned >= 100_000 {
            return;
        }
        let before = self.buffer.len();
        if !relative.as_os_str().is_empty() {
            load_rules(dir, ".gitignore", &slash(relative), &mut self.buffer);
        }
        let Ok(mut entries) = dir.entries() else {
            self.buffer.truncate(before);
            return;
        };
        let has_obj = entries.iter().any(|(name, _)| name == "obj");
        entries.sort_by(|(left, _), (right, _)| {
            left.to_lowercase()
                .cmp(&right.to_lowercase())
                .then_with(|| right.cmp(left))
        });
        for (name, kind) in entries {
            if self.records.len() >= self.limit || self.scanned >= 100_000 {
                break;
            }
            self.scanned += 1;
            let is_dir = kind == "directory";
            if kind == "link"
                || is_dir && (HEAVY.contains(&name.as_str()) || name == "bin" && has_obj)
            {
                continue;
            }
            let path = relative.join(&name);
            let wire = slash(&path);
            if ignored(&self.buffer, &wire, is_dir) {
                continue;
            }
            if !is_dir || self.include_dirs {
                self.records.push(Entry {
                    path: wire,
                    directory: is_dir,
                });
            }
            if is_dir && let Ok(child) = dir.child(&name, false) {
                self.visit(&child, &path, depth + 1);
            }
        }
        self.buffer.truncate(before);
    }
}

pub fn walk(
    root: &Workspace,
    start: &Path,
    limit: usize,
    max_depth: usize,
    include_dirs: bool,
) -> io::Result<Walk> {
    let top = root.root();
    let mut scan = Scan {
        records: vec![],
        max_depth: max_depth.min(40),
        limit: limit.clamp(1, 20_000),
        include_dirs,
        buffer: vec![],
        scanned: 0,
    };
    load_rules(top, ".gitignore", "", &mut scan.buffer);
    if let Ok(exclude) = top
        .child(".git", false)
        .and_then(|d| d.child("info", false))
    {
        load_rules(&exclude, "exclude", "", &mut scan.buffer);
    }
    let start = if start == Path::new(".") {
        Path::new("")
    } else {
        start
    };
    let opened = root.dir(start, false)?;
    scan.visit(opened.as_ref().unwrap_or(top), start, 0);
    Ok(Walk {
        truncated: scan.records.len() >= scan.limit || scan.scanned >= 100_000,
        files: scan.records,
    })
}

fn split_globs(glob: &str) -> Vec<&str> {
    let mut globs = vec![];
    let (mut depth, mut start) = (0usize, 0);
    for (i, c) in glob.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ';' | ',' if depth == 0 => {
                let s = glob[start..i].trim();
                if !s.is_empty() {
                    globs.push(s);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let s = glob[start..].trim();
    if !s.is_empty() {
        globs.push(s);
    }
    globs
}

fn globset(glob: &str) -> io::Result<Vec<(Regex, bool)>> {
    if glob.len() > 4096 {
        return Err(io::Error::other("File selection exceeds limit"));
    }
    split_globs(glob)
        .into_iter()
        .map(|p| compile(&format!("^{}$", wildcard(p)), false).map(|re| (re, !p.contains('/'))))
        .collect()
}

fn matches_glob(set: &[(Regex, bool)], path: &str) -> bool {
    set.is_empty()
        || set.iter().any(|(re, base)| {
            re.is_match(path) || *base && path.rsplit('/').next().is_some_and(|p| re.is_match(p))
        })
}

pub fn find(root: &Workspace, start: &Path, pattern: &str, limit: usize) -> io::Result<Value> {
    let globs = globset(pattern)?;
    let scanned = walk(root, start, 20_000, 40, false)?;
    let mut files: Vec<_> = scanned
        .files
        .into_iter()
        .filter(|f| matches_glob(&globs, &f.path))
        .map(|f| f.path)
        .collect();
    let total = files.len();
    files.truncate(limit);
    Ok(
        json!({"pattern":pattern,"files":files,"total":total,"truncated":total>limit||scanned.truncated}),
    )
}

pub struct Query<'a> {
    pub pattern: &'a str,
    pub glob: &'a str,
    pub regex: bool,
    pub case_sensitive: bool,
    pub max_results: usize,
}

pub fn search(root: &Workspace, start: &Path, query: Query<'_>) -> io::Result<Value> {
    let Query {
        pattern,
        glob,
        regex,
        case_sensitive,
        max_results,
    } = query;
    if pattern.is_empty() || pattern.encode_utf16().count() > 500 {
        return Err(io::Error::other("pattern ≤500 chars"));
    }
    let source = if regex {
        pattern.into()
    } else {
        regex::escape(pattern)
    };
    let re = compile(&source, !case_sensitive)?;
    let globs = globset(glob)?;
    let scanned = walk(root, start, 20_000, 40, false)?;
    let mut found = vec![];
    let max = max_results.clamp(1, 300);
    'files: for f in scanned.files {
        let path = PathBuf::from(&f.path);
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| BINARY.contains(&e.to_ascii_lowercase().as_str()))
            || !matches_glob(&globs, &f.path)
        {
            continue;
        }
        let Ok(Some(data)) = root.read_bytes(&path, 1_500_000) else {
            continue;
        };
        if data[..data.len().min(8000)].contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&data);
        for (index, line) in text.lines().enumerate() {
            if re.is_match(line) {
                found.push(json!({"path":f.path,"line":index+1,"text":prefix(line.trim(),300)}));
                if found.len() >= max {
                    break 'files;
                }
            }
        }
    }
    Ok(
        json!({"pattern":pattern,"engine":"builtin","matches":found,"truncated":found.len()>=max||scanned.truncated}),
    )
}

type Outline = Vec<(&'static [&'static str], Vec<(Regex, &'static str)>)>;
type OutlineRuleSpec = (
    &'static [&'static str],
    &'static [(&'static str, &'static str)],
);
static OUTLINE: LazyLock<Outline> = LazyLock::new(|| {
    let specs: &[OutlineRuleSpec] = &[
        (
            &["js", "jsx", "mjs", "mjsx", "cjs", "ts", "tsx", "mts", "cts"],
            &[
                (
                    r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s*\*?\s*([\w$]+)",
                    "function",
                ),
                (
                    r"^\s*(?:export\s+)?(?:default\s+)?(?:abstract\s+)?class\s+([\w$]+)",
                    "class",
                ),
                (r"^\s*(?:export\s+)?interface\s+([\w$]+)", "interface"),
                (
                    r"^\s*(?:export\s+)?type\s+([\w$]+)\s*(?:<[^>]*>)?\s*=",
                    "type",
                ),
                (
                    r"^\s*(?:export\s+)?(?:const|let|var)\s+([\w$]+)\s*=\s*(?:async\s*)?(?:\([^)]*\)|[\w$]+)\s*=>",
                    "function",
                ),
                (r"^\s*(?:export\s+)?enum\s+([\w$]+)", "enum"),
                (
                    r"^\s+(?:public\s+|private\s+|protected\s+|static\s+|async\s+|get\s+|set\s+)*([\w$]+)\s*\([^)]*\)\s*\{\s*$",
                    "method",
                ),
            ],
        ),
        (
            &["py"],
            &[
                (r"^\s*(?:async\s+)?def\s+(\w+)", "function"),
                (r"^\s*class\s+(\w+)", "class"),
            ],
        ),
        (
            &["cs", "java", "kt", "scala"],
            &[
                (
                    r"^\s*(?:[\w\[\]]+\s+)*(?:class|interface|enum|struct|record|object)\s+(\w+)",
                    "type",
                ),
                (
                    r"^\s*(?:(?:public|private|protected|internal|static|override|virtual|abstract|async|final|sealed|suspend|fun)\s+)+[\w<>\[\],.? ]*?\b(\w+)\s*\([^;]*$",
                    "method",
                ),
            ],
        ),
        (
            &["go"],
            &[
                (r"^func\s+(?:\([^)]*\)\s*)?(\w+)", "function"),
                (r"^type\s+(\w+)", "type"),
            ],
        ),
        (
            &["rs"],
            &[
                (
                    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)",
                    "function",
                ),
                (
                    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait|mod|type)\s+(\w+)",
                    "type",
                ),
                (r"^\s*impl(?:<[^>]*>)?\s+([\w:<>]+)", "impl"),
            ],
        ),
        (
            &["c", "h", "cc", "cpp", "hpp", "cxx"],
            &[
                (r"^\s*(?:class|struct|enum|namespace)\s+(\w+)", "type"),
                (
                    r"^[\w:<>*&\s]+?\b(\w+)\s*\([^;]*\)\s*(?:const\s*)?\{?\s*$",
                    "function",
                ),
            ],
        ),
        (
            &["ps1", "psm1"],
            &[(r"(?i)^\s*function\s+([\w-]+)", "function")],
        ),
        (&["md", "markdown"], &[(r"^#{1,4}\s+(.+)", "heading")]),
    ];
    specs
        .iter()
        .map(|(types, rules)| {
            (
                *types,
                rules
                    .iter()
                    .map(|(r, k)| (Regex::new(r).unwrap(), *k))
                    .collect(),
            )
        })
        .collect()
});

pub fn outline(path: &Path, text: &str, limit: usize) -> Value {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let Some((_, patterns)) = OUTLINE
        .iter()
        .find(|(types, _)| types.contains(&ext.as_str()))
    else {
        return json!({"supported":false,"symbols":[]});
    };
    let mut symbols = vec![];
    let limit = limit.clamp(1, 300);
    for (i, line) in text.lines().enumerate() {
        let symbol = patterns.iter().find_map(|(re, kind)| {
            let captures = re.captures(line)?;
            let name = captures[1].trim();
            if *kind == "method"
                && [
                    "if", "for", "while", "switch", "catch", "return", "function",
                ]
                .contains(&name)
            {
                return None;
            }
            let indent = line[..line.len() - line.trim_start().len()]
                .encode_utf16()
                .count();
            Some(json!({"line":i+1,"kind":kind,"name":name,"indent":indent}))
        });
        if let Some(symbol) = symbol {
            symbols.push(symbol);
            if symbols.len() >= limit {
                break;
            }
        }
    }
    json!({"supported":true,"symbols":symbols,"truncated":symbols.len()>=limit})
}
