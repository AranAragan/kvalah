mod approximate;
mod javascript;
#[cfg(test)]
mod tests;

use crate::{Control, Error, Result, filter::SecretFilter};
use serde::Serialize;
use std::{ops::ControlFlow, path::Path};
use tree_sitter::{Language as Grammar, ParseOptions, Parser, Tree};

pub(crate) const JS_GLOB: &str = "**/*.{js,mjs,cjs,jsx,ts,tsx,mts,cts}";
pub const AST_FILE_BYTES: u64 = 1_000_000;
pub const AST_NODE_LIMIT: usize = 200_000;
pub const AST_ITEM_LIMIT: usize = 4_096;
const DIAGNOSTIC_LIMIT: usize = 64;
const TOKEN_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    JavaScript,
    TypeScript,
    Tsx,
    Python,
    Go,
    Rust,
    Jvm,
    Unknown,
}

impl Language {
    fn from_path(path: &str) -> Self {
        let ext = Path::new(path)
            .extension()
            .and_then(std::ffi::OsStr::to_str);
        match ext.map(str::to_ascii_lowercase).as_deref() {
            Some("js" | "mjs" | "cjs" | "jsx") => Self::JavaScript,
            Some("ts" | "mts" | "cts") => Self::TypeScript,
            Some("tsx") => Self::Tsx,
            Some("py") => Self::Python,
            Some("go") => Self::Go,
            Some("rs") => Self::Rust,
            Some("java" | "kt" | "cs") => Self::Jvm,
            _ => Self::Unknown,
        }
    }

    fn label(self) -> Option<&'static str> {
        Some(match self {
            Self::JavaScript => "javascript",
            Self::TypeScript | Self::Tsx => "typescript",
            Self::Python => "python",
            Self::Go => "go",
            Self::Rust => "rust",
            Self::Jvm => "jvm/cs",
            Self::Unknown => return None,
        })
    }

    fn grammar(self) -> Option<Grammar> {
        Some(match self {
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Position {
    line: usize,
    col: usize,
    utf16: usize,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Range {
    start: Position,
    end: Position,
}

struct Positions {
    lines: Vec<usize>,
    utf16_delta: Vec<(usize, usize)>,
}

impl Positions {
    fn new(text: &str, control: &Control) -> Result<Self> {
        let mut lines = vec![0];
        let mut utf16_delta = Vec::new();
        let mut delta = 0;
        let mut chars = text.char_indices().peekable();
        for index in 0.. {
            let Some((offset, ch)) = chars.next() else {
                break;
            };
            if index % 8192 == 0 {
                control.check()?;
            }
            let next = offset + ch.len_utf8();
            if !ch.is_ascii() {
                delta += ch.len_utf8() - ch.len_utf16();
                utf16_delta.push((next, delta));
            }
            if matches!(ch, '\n' | '\u{2028}' | '\u{2029}')
                || (ch == '\r' && chars.peek().is_none_or(|(_, next)| *next != '\n'))
            {
                lines.push(next);
            }
        }
        Ok(Self { lines, utf16_delta })
    }

    fn offset(&self, byte: usize) -> usize {
        let count = self.utf16_delta.partition_point(|(end, _)| *end <= byte);
        let delta = count
            .checked_sub(1)
            .map_or(0, |index| self.utf16_delta[index].1);
        byte - delta
    }

    fn locate(&self, byte: usize) -> Position {
        let line = self.lines.partition_point(|start| *start <= byte);
        let utf16 = self.offset(byte);
        Position {
            line,
            col: utf16 - self.offset(self.lines[line - 1]) + 1,
            utf16,
        }
    }

    fn range(&self, start: usize, end: usize) -> Range {
        Range {
            start: self.locate(start),
            end: self.locate(end),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Symbol {
    pub(crate) name: String,
    kind: &'static str,
    line: usize,
    col: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_line: Option<usize>,
    range: Range,
    #[serde(skip_serializing_if = "Option::is_none")]
    exported: Option<bool>,
    #[serde(rename = "async", skip_serializing_if = "Option::is_none")]
    asynchronous: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Vec<String>>,
    #[serde(rename = "static", skip_serializing_if = "Option::is_none")]
    static_member: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extends: Option<String>,
}

impl Symbol {
    fn new(name: String, kind: &'static str, range: Range, exported: Option<bool>) -> Self {
        Self {
            name,
            kind,
            line: range.start.line,
            col: range.start.col,
            end_line: Some(range.end.line),
            range,
            exported,
            asynchronous: None,
            params: None,
            static_member: None,
            extends: None,
        }
    }

    pub(crate) fn size_hint(&self) -> usize {
        384 + self.name.len()
            + self.extends.as_ref().map_or(0, String::len)
            + self
                .params
                .as_ref()
                .map_or(0, |params| params.iter().map(|item| item.len() + 4).sum())
    }
}

#[derive(Serialize)]
pub(crate) struct Import {
    pub(crate) source: String,
    pub(crate) line: usize,
    pub(crate) kind: &'static str,
    names: Vec<Option<String>>,
}

#[derive(Serialize)]
struct Diagnostic {
    code: &'static str,
    range: Range,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Truncation {
    NodeLimit,
    BindingLimit,
    ParameterLimit,
    SpecifierLimit,
    CollectionLimit,
    TokenLimit,
    InvalidEscape,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Outline {
    language: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supported: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) approximate: bool,
    pub(crate) precision: &'static str,
    pub(crate) parse_errors: usize,
    pub(crate) dynamic_non_literal: usize,
    pub(crate) truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    truncation_reasons: Vec<Truncation>,
    pub(crate) withheld: usize,
    pub(crate) complete: bool,
    pub(crate) symbols: Vec<Symbol>,
    pub(crate) imports: Vec<Import>,
    exports: Vec<serde_json::Value>,
    diagnostics: Vec<Diagnostic>,
}

impl Outline {
    pub(crate) fn retained_bytes(&self) -> usize {
        fn entries<T>(items: &Vec<T>) -> usize {
            items.capacity() * size_of::<T>()
        }

        fn json_heap(value: &serde_json::Value) -> usize {
            match value {
                serde_json::Value::String(text) => text.capacity(),
                serde_json::Value::Array(items) => {
                    entries(items) + items.iter().map(json_heap).sum::<usize>()
                }
                serde_json::Value::Object(fields) => fields
                    .iter()
                    .map(|(key, value)| {
                        key.capacity()
                            + 8 * size_of::<(String, serde_json::Value)>()
                            + json_heap(value)
                    })
                    .sum(),
                _ => 0,
            }
        }

        size_of::<Self>()
            + entries(&self.symbols)
            + self
                .symbols
                .iter()
                .map(|symbol| {
                    symbol.name.capacity()
                        + symbol.extends.as_ref().map_or(0, String::capacity)
                        + symbol.params.as_ref().map_or(0, |params| {
                            entries(params) + params.iter().map(String::capacity).sum::<usize>()
                        })
                })
                .sum::<usize>()
            + entries(&self.imports)
            + self
                .imports
                .iter()
                .map(|import| {
                    import.source.capacity()
                        + entries(&import.names)
                        + import
                            .names
                            .iter()
                            .flatten()
                            .map(String::capacity)
                            .sum::<usize>()
                })
                .sum::<usize>()
            + entries(&self.exports)
            + self.exports.iter().map(json_heap).sum::<usize>()
            + entries(&self.truncation_reasons)
            + entries(&self.diagnostics)
    }

    fn new(language: Language, syntactic: bool) -> Self {
        Self {
            language: language.label(),
            supported: (language == Language::Unknown).then_some(false),
            approximate: !syntactic && language != Language::Unknown,
            precision: if syntactic {
                "syntactic"
            } else {
                "approximate"
            },
            parse_errors: 0,
            dynamic_non_literal: 0,
            truncated: false,
            truncation_reasons: Vec::new(),
            withheld: 0,
            complete: false,
            symbols: Vec::new(),
            imports: Vec::new(),
            exports: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    fn truncate(&mut self, reason: Truncation) {
        self.truncated = true;
        if !self.truncation_reasons.contains(&reason) {
            self.truncation_reasons.push(reason);
        }
    }

    fn symbol(&mut self, symbol: Symbol) {
        if !keep(&mut self.symbols, symbol) {
            self.truncate(Truncation::CollectionLimit);
        }
    }

    fn import(&mut self, import: Import) {
        if !keep(&mut self.imports, import) {
            self.truncate(Truncation::CollectionLimit);
        }
    }

    fn export(&mut self, export: serde_json::Value) {
        if !keep(&mut self.exports, export) {
            self.truncate(Truncation::CollectionLimit);
        }
    }
}

fn keep<T>(list: &mut Vec<T>, item: T) -> bool {
    if list.len() == AST_ITEM_LIMIT {
        return false;
    }
    list.push(item);
    true
}

#[derive(Default)]
pub(crate) struct Analyzer {
    parser: Option<Parser>,
    current: Option<Language>,
}

impl Analyzer {
    pub(crate) fn analyze(
        &mut self,
        text: &str,
        path: &str,
        filter: &SecretFilter,
        control: &Control,
    ) -> Result<Outline> {
        control.check()?;
        let language = Language::from_path(path);
        let grammar = language.grammar();
        let mut outline = Outline::new(language, grammar.is_some());
        if language == Language::Unknown {
            return Ok(outline);
        }
        let positions = Positions::new(text, control)?;
        if let Some(grammar) = grammar {
            let parser = self.parser.get_or_insert_with(Parser::new);
            if self.current != Some(language) {
                parser
                    .set_language(&grammar)
                    .map_err(|_| Error::ParseFailed)?;
                self.current = Some(language);
            }
            let tree = parse_tree(parser, text, || control.check())?;
            javascript::extract(
                tree.root_node(),
                text,
                &positions,
                filter,
                control,
                &mut outline,
            )?;
        } else {
            approximate::extract(language, text, &positions, filter, control, &mut outline)?;
        }
        outline.complete = outline.precision == "syntactic"
            && outline.parse_errors == 0
            && !outline.truncated
            && outline.withheld == 0;
        control.check()?;
        Ok(outline)
    }
}

pub(crate) fn parse_tree(
    parser: &mut Parser,
    text: &str,
    mut check: impl FnMut() -> Result<()>,
) -> Result<Tree> {
    let mut progress = |_: &tree_sitter::ParseState| match check() {
        Ok(()) => ControlFlow::Continue(()),
        Err(_) => ControlFlow::Break(()),
    };
    if let Some(tree) = parser.parse_with_options(
        &mut |offset, _| text.as_bytes().get(offset..).unwrap_or_default(),
        None,
        Some(ParseOptions::new().progress_callback(&mut progress)),
    ) {
        return Ok(tree);
    }
    // Tree-sitter can retain an interrupted parse for resumption. A later request owns new input.
    parser.reset();
    check()?;
    Err(Error::ParseFailed)
}

fn admitted(value: &str, filter: &SecretFilter, outline: &mut Outline) -> bool {
    if value.len() > TOKEN_BYTES {
        outline.truncate(Truncation::TokenLimit);
        return false;
    }
    if filter.contains_secret(value) {
        outline.withheld += 1;
        return false;
    }
    true
}
