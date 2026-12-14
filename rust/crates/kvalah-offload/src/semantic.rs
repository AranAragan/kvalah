//! Bounded, opt-in lexical binding index. No subprocess, project config or plugin.
use crate::{Control, Error, Workspace, operations::hex_digest, scope::Budget};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::{Node, Parser};
mod rust_scope;
type Result<T> = std::result::Result<T, Error>;
const MAX_NODES: usize = 32768;
const MAX_ITEMS: usize = 4096;
const MAX_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Language {
    TypeScript,
    JavaScript,
    Rust,
    Python,
    Go,
    Java,
    Kotlin,
    CSharp,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Resolution {
    SameDirectoryExact,
    LocalOnly,
}
pub trait LanguageAdapter {
    fn language(&self) -> Language;
    fn schema(&self) -> &'static str;
    fn supported(&self) -> bool;
}
impl LanguageAdapter for Language {
    fn language(&self) -> Language {
        *self
    }
    fn schema(&self) -> &'static str {
        match self {
            Self::TypeScript => "lex/3:tree-sitter-0.26.11:ts-0.23.2:no-config",
            Self::JavaScript => "lex/3:tree-sitter-0.26.11:js-0.25.0:no-config",
            Self::Rust => "lex/2:rust-scalar-closure:2024:no-config",
            _ => "unsupported",
        }
    }
    fn supported(&self) -> bool {
        matches!(self, Self::TypeScript | Self::JavaScript | Self::Rust)
    }
}
fn language(path: &str) -> Result<Language> {
    match path.rsplit_once('.').map(|x| x.1) {
        Some("ts" | "mts") => Ok(Language::TypeScript),
        Some("rs") => Ok(Language::Rust),
        Some("js" | "mjs") => Ok(Language::JavaScript),
        _ => Err(Error::InvalidArguments),
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Location {
    pub path: String,
    pub byte: usize,
}
#[derive(Debug, Clone, Serialize)]
pub struct Definition {
    pub id: String,
    pub name: String,
    pub location: Location,
    pub annotation: Option<String>,
    pub exported: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct Reference {
    pub name: String,
    pub location: Location,
    pub target: Option<String>,
    pub call: bool,
    pub from: Option<String>,
}
#[derive(Debug, Serialize)]
pub struct View {
    pub snapshot: String,
    pub definitions: Vec<Definition>,
    pub references: Vec<Reference>,
    pub reverse: BTreeMap<String, Vec<String>>,
    pub cache_hits: usize,
    pub partial: bool,
    pub unsupported: usize,
}
impl View {
    pub fn definition_at(&self, path: &str, byte: usize) -> Option<&Definition> {
        let t = self
            .references
            .iter()
            .find(|r| r.location.path == path && r.location.byte == byte)?
            .target
            .as_deref()?;
        self.definitions.iter().find(|d| d.id == t)
    }
    pub fn impact(&self, id: &str) -> impl Iterator<Item = &Location> {
        self.references
            .iter()
            .filter(move |r| r.target.as_deref() == Some(id))
            .map(|r| &r.location)
    }
}
#[derive(PartialEq, Eq, Serialize)]
struct Key {
    authority: String,
    path: String,
    device: u64,
    inode: u64,
    digest: String,
    schema: &'static str,
    mode: Resolution,
}
#[derive(Default)]
pub struct Index {
    files: BTreeMap<String, (Key, Unit)>,
}
#[derive(Default)]
struct Unit {
    scopes: Vec<Scope>,
    defs: Vec<Definition>,
    uses: Vec<Usage>,
    imports: Vec<Import>,
    forwards: BTreeMap<String, usize>,
    unsupported: usize,
    tainted: bool,
}
struct Scope {
    parent: Option<usize>,
    names: BTreeMap<String, Binding>,
    function: Option<String>,
}
#[derive(Clone, Copy)]
enum Binding {
    Def(usize),
    Import(usize),
    Ambiguous,
}
struct Import {
    name: String,
    target: String,
}
struct Usage {
    scope: usize,
    name: String,
    byte: usize,
    call: bool,
}

fn sha(x: &[u8]) -> String {
    hex_digest(&Sha256::digest(x))
}
fn plain(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
}
fn child<'a>(n: Node<'a>, name: &str) -> Result<Node<'a>> {
    n.child_by_field_name(name).ok_or(Error::ParseFailed)
}
fn text<'s>(n: Node<'_>, s: &'s str) -> &'s str {
    &s[n.byte_range()]
}
impl Unit {
    fn items(&self) -> usize {
        self.uses.len() + self.defs.len() + self.imports.len() + self.scopes.len()
    }
    fn add_scope(&mut self, parent: Option<usize>, function: Option<String>) -> usize {
        self.scopes.push(Scope {
            parent,
            names: BTreeMap::new(),
            function,
        });
        self.scopes.len() - 1
    }
    fn bind(&mut self, scope: usize, name: &str, b: Binding) {
        if !plain(name) {
            self.tainted = true;
            return;
        }
        if let Some(old) = self.scopes[scope].names.get_mut(name) {
            *old = Binding::Ambiguous;
            self.unsupported += 1;
        } else {
            self.scopes[scope].names.insert(name.into(), b);
        }
    }
    fn define(
        &mut self,
        scope: usize,
        name: Node<'_>,
        declaration: Node<'_>,
        src: &str,
        key: &Key,
        exported: bool,
    ) -> Result<String> {
        if name.kind() != "identifier" {
            return Err(Error::ParseFailed);
        }
        let label = text(name, src);
        if !plain(label) {
            return Err(Error::ParseFailed);
        }
        let id =
            sha(&serde_json::to_vec(&(key, name.start_byte())).map_err(|_| Error::ParseFailed)?);
        let annotation = declaration
            .child_by_field_name("type")
            .or_else(|| declaration.child_by_field_name("return_type"))
            .map(|t| text(t, src).trim_start_matches(':').trim())
            .filter(|v| matches!(*v, "number" | "string" | "boolean" | "void"))
            .map(str::to_owned);
        self.bind(scope, label, Binding::Def(self.defs.len()));
        self.defs.push(Definition {
            id: id.clone(),
            name: label.into(),
            location: Location {
                path: key.path.clone(),
                byte: name.start_byte(),
            },
            annotation,
            exported,
        });
        Ok(id)
    }
    fn import(&mut self, n: Node<'_>, src: &str, key: &Key) -> Result<()> {
        let reexport = n.kind() == "export_statement";
        let raw = text(child(n, "source")?, src);
        let Some(name) = raw
            .get(1..raw.len().saturating_sub(1))
            .and_then(|s| s.strip_prefix("./"))
        else {
            self.tainted = true;
            return Ok(());
        };
        let Some((stem, ext)) = name.rsplit_once('.') else {
            self.tainted = true;
            return Ok(());
        };
        if !plain(stem)
            || !matches!(ext, "ts" | "js" | "mjs" | "mts")
            || text(n, src).trim_start().starts_with("import type")
            || text(n, src).trim_start().starts_with("export type")
        {
            self.tainted = true;
            return Ok(());
        }
        let target = key
            .path
            .rsplit_once('/')
            .map(|(dir, _)| format!("{dir}/{name}"))
            .unwrap_or_else(|| name.into());
        let clause = n.named_child(0);
        let named = if reexport {
            clause.filter(|v| v.kind() == "export_clause")
        } else {
            clause
                .filter(|v| v.kind() == "import_clause" && v.named_child_count() == 1)
                .and_then(|v| v.named_child(0))
                .filter(|v| v.kind() == "named_imports")
        };
        let Some(named) = named else {
            self.tainted = true;
            return Ok(());
        };
        if named.named_child_count() > 128 {
            return Err(Error::Budget);
        }
        for spec in named.named_children(&mut named.walk()) {
            if spec.kind()
                != (if reexport {
                    "export_specifier"
                } else {
                    "import_specifier"
                })
                || text(spec, src).starts_with("type ")
            {
                self.tainted = true;
                continue;
            }
            let original = child(spec, "name")?;
            let local = spec.child_by_field_name("alias").unwrap_or(original);
            if !plain(text(original, src)) {
                self.tainted = true;
                continue;
            }
            if reexport {
                if !plain(text(local, src))
                    || self
                        .forwards
                        .insert(text(local, src).into(), self.imports.len())
                        .is_some()
                {
                    self.tainted = true
                }
            } else {
                self.bind(0, text(local, src), Binding::Import(self.imports.len()));
            }
            self.imports.push(Import {
                name: text(original, src).into(),
                target: target.clone(),
            });
        }
        Ok(())
    }
}
struct Walker<'a> {
    src: &'a str,
    key: &'a Key,
    control: &'a Control,
    count: usize,
    unit: Unit,
}
impl Walker<'_> {
    fn walk(&mut self, n: Node<'_>, scope: usize, depth: usize, exported: bool) -> Result<()> {
        self.control.check()?;
        self.count += 1;
        if self.count > MAX_NODES || depth > 64 || self.unit.items() > MAX_ITEMS {
            return Err(Error::Budget);
        }
        let src = self.src;
        let mut next = scope;
        let mut pass_export = false;
        match n.kind() {
            "program"
            | "formal_parameters"
            | "expression_statement"
            | "call_expression"
            | "arguments"
            | "return_statement"
            | "binary_expression"
            | "parenthesized_expression"
            | "unary_expression"
            | "ternary_expression" => {}
            "export_statement" => {
                if scope == 0 && n.child_by_field_name("source").is_some() {
                    return self.unit.import(n, src, self.key);
                }

                if scope != 0
                    || n.child_by_field_name("declaration").is_none()
                    || text(n, src).contains("default ")
                {
                    self.unit.unsupported += 1;
                    return Ok(());
                }
                pass_export = true;
            }
            "import_statement" if scope == 0 => return self.unit.import(n, src, self.key),
            "lexical_declaration" => pass_export = exported,
            "function_declaration" => {
                let id = self
                    .unit
                    .define(scope, child(n, "name")?, n, src, self.key, exported)?;
                next = self.unit.add_scope(Some(scope), Some(id));
            }
            "statement_block" => {
                next = self
                    .unit
                    .add_scope(Some(scope), self.unit.scopes[scope].function.clone())
            }
            "variable_declarator" => {
                self.unit
                    .define(scope, child(n, "name")?, n, src, self.key, exported)?;
                if let Some(v) = n.child_by_field_name("value") {
                    self.walk(v, scope, depth + 1, false)?
                }
                return Ok(());
            }
            "required_parameter" => {
                if n.child_by_field_name("value").is_some() {
                    self.unit.tainted = true;
                    return Ok(());
                }
                self.unit
                    .define(scope, child(n, "pattern")?, n, src, self.key, false)?;
                return Ok(());
            }
            "identifier" => {
                let parent = n.parent().ok_or(Error::ParseFailed)?;
                if parent.kind() == "function_declaration"
                    && parent.child_by_field_name("name") == Some(n)
                {
                    return Ok(());
                }
                if parent.kind() == "formal_parameters" {
                    self.unit.define(scope, n, n, src, self.key, false)?;
                    return Ok(());
                }
                let name = text(n, src);
                if !plain(name) {
                    self.unit.unsupported += 1;
                    return Ok(());
                }
                let call = parent.kind() == "call_expression"
                    && parent.child_by_field_name("function") == Some(n);
                if call && name == "eval" {
                    self.unit.tainted = true;
                }
                self.unit.uses.push(Usage {
                    scope,
                    name: name.into(),
                    byte: n.start_byte(),
                    call,
                });
                return Ok(());
            }
            "comment" | "type_annotation" | "type_parameters" | "number" | "string" | "true"
            | "false" | "null" => return Ok(()),
            _ => {
                self.unit.tainted = true;
                self.unit.unsupported += 1;
                return Ok(());
            }
        }
        for item in n.named_children(&mut n.walk()) {
            self.walk(item, next, depth + 1, pass_export)?
        }
        Ok(())
    }
}
// An unsupported construct invalidates module-level resolution. A simple
// parameter in a statically bounded function can still be proven locally. Never
// infer a global, import, export, property or dynamic binding from this pass.
impl Walker<'_> {
    fn tick(&mut self, depth: usize) -> Result<()> {
        self.control.check()?;
        self.count += 1;
        if self.count > MAX_NODES || depth > 64 || self.unit.items() > MAX_ITEMS {
            return Err(Error::Budget);
        }
        Ok(())
    }
    fn isolated(&mut self, n: Node<'_>, depth: usize) -> Result<()> {
        self.tick(depth)?;
        if matches!(
            n.kind(),
            "function_declaration" | "function_expression" | "method_definition" | "arrow_function"
        ) && n
            .parent()
            .is_none_or(|p| p.kind() != "parenthesized_expression")
        {
            self.local_return(n)?;
        }
        // Descend only to discover new independent scopes. No capture or
        // outer symbol is inherited when linking an inner parameter.
        // Type-only subtrees and leaves cannot introduce a callable body.
        // Every visited expression is still charged by local_uses.
        for item in n.named_children(&mut n.walk()) {
            self.control.check()?;
            if item.named_child_count() > 0
                && !matches!(
                    item.kind(),
                    "type_arguments"
                        | "type_parameters"
                        | "type_annotation"
                        | "type_alias_declaration"
                        | "interface_declaration"
                        | "template_type"
                        | "comment"
                )
            {
                self.isolated(item, depth + 1)?;
            }
        }
        Ok(())
    }
    // Isolated parameter proofs. Reject shadowing for the entire local
    // parameter instead of guessing where an unsupported declaration ends.
    fn local_uses(
        &mut self,
        n: Node<'_>,
        depth: usize,
        shadow: &mut BTreeSet<String>,
        refs: &mut Vec<Usage>,
    ) -> Result<bool> {
        self.tick(depth)?;
        match n.kind() {
            "with_statement"
            | "variable_declaration"
            | "internal_module"
            | "module"
            | "enum_declaration"
            | "using_declaration"
            | "namespace_export" => return Ok(false),
            "class_declaration"
            | "abstract_class_declaration"
            | "function_declaration"
            | "generator_function_declaration"
            | "function_signature" => {
                let Some(id) = n.child_by_field_name("name") else {
                    return Ok(false);
                };
                if !plain(text(id, self.src)) {
                    return Ok(false);
                }
                shadow.insert(text(id, self.src).into());
                return Ok(true);
            }
            "arrow_function" | "function_expression" | "generator_function"
                if n.parent()
                    .is_some_and(|p| p.kind() == "parenthesized_expression") =>
            {
                return Ok(false);
            }
            "arrow_function"
            | "function_expression"
            | "generator_function"
            | "class"
            | "method_definition"
            | "type_annotation"
            | "type_arguments"
            | "type_parameters"
            | "interface_declaration"
            | "type_alias_declaration"
            | "type_query"
            | "type_predicate"
            | "type_assertion"
            | "decorator"
            | "object_pattern"
            | "array_pattern"
            | "pair_pattern"
            | "assignment_pattern" => return Ok(true),
            "for_in_statement" => {
                // Both loop-head declarations and destructuring may shadow.
                return Ok(false);
            }
            "variable_declarator" | "catch_clause" => {
                let field = if n.kind() == "catch_clause" {
                    "parameter"
                } else {
                    "name"
                };
                if let Some(id) = n.child_by_field_name(field) {
                    let name = text(id, self.src);
                    if id.kind() != "identifier" || !plain(name) {
                        return Ok(false);
                    }
                    shadow.insert(name.to_owned());
                } else if field == "name" {
                    return Ok(false);
                }
            }
            "identifier" => {
                let name = text(n, self.src);
                if !plain(name) || matches!(name, "eval" | "arguments") {
                    return Ok(false);
                }
                let p = n.parent().ok_or(Error::ParseFailed)?;
                let call =
                    p.kind() == "call_expression" && p.child_by_field_name("function") == Some(n);
                // Only runtime expression operand positions. No labels, keys,
                // binding sites, property names, type identifiers or JSX.
                let value = match p.kind() {
                    "variable_declarator" | "pair" => p.child_by_field_name("value") == Some(n),
                    "member_expression" => p.child_by_field_name("object") == Some(n),
                    "assignment_expression" | "augmented_assignment_expression" => {
                        p.child_by_field_name("right") == Some(n)
                    }
                    "as_expression" | "satisfies_expression" => p.named_child(0) == Some(n),
                    "return_statement"
                    | "call_expression"
                    | "arguments"
                    | "binary_expression"
                    | "unary_expression"
                    | "non_null_expression"
                    | "subscript_expression"
                    | "parenthesized_expression"
                    | "ternary_expression"
                    | "array"
                    | "await_expression"
                    | "throw_statement"
                    | "spread_element"
                    | "template_substitution"
                    | "switch_case"
                    | "new_expression"
                    | "yield_expression" => true,
                    _ => false,
                };
                if value {
                    if refs.len() >= MAX_NODES {
                        return Err(Error::Budget);
                    }
                    refs.push(Usage {
                        scope: 0,
                        name: name.into(),
                        byte: n.start_byte(),
                        call,
                    });
                }
                return Ok(true);
            }
            _ => (),
        }
        for item in n.named_children(&mut n.walk()) {
            if !self.local_uses(item, depth + 1, shadow, refs)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn local_return(&mut self, n: Node<'_>) -> Result<()> {
        let (Some(params), Some(body)) = (
            n.child_by_field_name("parameters"),
            n.child_by_field_name("body"),
        ) else {
            return Ok(());
        };
        if params.named_child_count() > 64 {
            return Ok(());
        }
        let ret = body
            .named_child(0)
            .filter(|n| body.named_child_count() == 1 && n.kind() == "return_statement");
        let mut args = BTreeMap::new();
        for p in params.named_children(&mut params.walk()) {
            let name = match p.kind() {
                "identifier" => p,
                "required_parameter" | "optional_parameter" => {
                    let Some(id) = p
                        .child_by_field_name("pattern")
                        .filter(|n| n.kind() == "identifier")
                    else {
                        return Ok(());
                    };
                    id
                }
                _ => return Ok(()),
            };
            let s = text(name, self.src);
            if !plain(s)
                || matches!(s, "arguments" | "eval" | "this")
                || args.insert(s, (name, p)).is_some()
            {
                return Ok(());
            }
        }
        if args.is_empty() {
            return Ok(());
        }
        let mut refs = Vec::new();
        if let Some(r) = ret
            && self.expression(r, 0, &mut refs)?
        {
            // Existing small-expression proof.
        } else {
            refs.clear();
            let mut shadow = BTreeSet::new();
            if !self.local_uses(body, 0, &mut shadow, &mut refs)? {
                return Ok(());
            }
            args.retain(|name, _| !shadow.contains(*name));
        }
        refs.retain(|u| args.contains_key(u.name.as_str()));
        if refs.is_empty() {
            return Ok(());
        }
        // Index zero is always the empty, non-exporting module scope.
        let scope = self.unit.add_scope(None, None);
        for (_, (name, p)) in args {
            self.unit
                .define(scope, name, p, self.src, self.key, false)?;
        }
        for mut u in refs {
            u.scope = scope;
            self.unit.uses.push(u);
        }
        if self.unit.items() > MAX_ITEMS {
            return Err(Error::Budget);
        }
        Ok(())
    }
    fn expression(&mut self, n: Node<'_>, depth: usize, refs: &mut Vec<Usage>) -> Result<bool> {
        self.tick(depth)?;
        match n.kind() {
            "identifier" => {
                let name = text(n, self.src);
                if !plain(name) || matches!(name, "eval" | "arguments") {
                    return Ok(false);
                }
                let call = n.parent().is_some_and(|p| {
                    p.kind() == "call_expression" && p.child_by_field_name("function") == Some(n)
                });
                refs.push(Usage {
                    scope: 0,
                    name: name.to_owned(),
                    byte: n.start_byte(),
                    call,
                });
                return Ok(true);
            }
            "comment"
            | "property_identifier"
            | "number"
            | "string"
            | "true"
            | "false"
            | "null"
            | "undefined"
            | "optional_chain"
            | "this"
            | "type_arguments" => return Ok(true),
            "member_expression"
            | "subscript_expression"
            | "call_expression"
            | "arguments"
            | "return_statement"
            | "binary_expression"
            | "parenthesized_expression"
            | "unary_expression"
            | "ternary_expression"
            | "non_null_expression"
            | "array"
            | "spread_element" => (),
            _ => return Ok(false),
        }
        for child in n.named_children(&mut n.walk()) {
            if !self.expression(child, depth + 1, refs)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
// Complete-file grammar for scalar bindings only. No project metadata,
// procedural macros, filesystem resolution or invocation of rustc.
fn scalar_rust(key: &Key, source: &str, c: &Control) -> Result<Unit> {
    let grammar = regex::Regex::new(concat!(
        r"\A[ \t\r\n]*(?:pub[ \t\r\n]+)?fn[ \t\r\n]+([a-zA-Z][A-Za-z0-9_]{0,79})\s*\(\s*",
        r"([a-zA-Z][A-Za-z0-9_]{0,79})\s*:\s*(u32|u64|i32|i64|bool)\s*\)\s*->\s*",
        r"(u32|u64|i32|i64|bool)\s*\{\s*(return\s+)?([a-zA-Z][A-Za-z0-9_]{0,79})\s*(;?)\s*\}"
    ))
    .map_err(|_| Error::ParseFailed)?;
    let reserved = "as break const continue crate else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while async await dyn abstract become box do final macro override priv typeof unsized virtual yield try gen union raw safe macro_rules yeet bool i32 i64 u32 u64";
    if !source.is_ascii() {
        return Err(Error::ParseFailed);
    }
    let mut u = Unit::default();
    u.add_scope(None, None);
    let mut seen = BTreeSet::new();
    let mut at = 0;
    while at < source.len() {
        c.check()?;
        if u.items() >= MAX_ITEMS {
            return Err(Error::Budget);
        }
        let Some(m) = grammar.captures(&source[at..]) else {
            if source[at..].trim().is_empty() {
                break;
            }
            return Err(Error::ParseFailed);
        };
        if !seen.insert(m[1].to_owned())
            || m[1] == m[2]
            || m[2] != m[6]
            || m[3] != m[4]
            || m.get(5).is_some() == m[7].is_empty()
            || reserved
                .split_ascii_whitespace()
                .any(|s| s == &m[1] || s == &m[2])
        {
            return Err(Error::ParseFailed);
        }
        let name = m[2].to_owned();
        let byte = at + m.get(2).ok_or(Error::ParseFailed)?.start();
        let id = sha(&serde_json::to_vec(&(key, byte)).map_err(|_| Error::ParseFailed)?);
        let scope = u.add_scope(Some(0), None);
        u.bind(scope, &name, Binding::Def(u.defs.len()));
        u.defs.push(Definition {
            id,
            name: name.clone(),
            location: Location {
                path: key.path.clone(),
                byte,
            },
            annotation: Some(m[3].to_owned()),
            exported: false,
        });
        u.uses.push(Usage {
            scope,
            name,
            byte: at + m.get(6).ok_or(Error::ParseFailed)?.start(),
            call: false,
        });
        at += m[0].len();
    }
    if seen.is_empty() {
        return Err(Error::ParseFailed);
    }
    Ok(u)
}
fn parse(key: &Key, source: &str, c: &Control) -> Result<Unit> {
    let mut parser = Parser::new();
    let grammar = match language(&key.path)? {
        Language::Rust => {
            return match scalar_rust(key, source, c) {
                Err(Error::ParseFailed) => rust_scope::parse(key, source, c),
                other => other,
            };
        }
        Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        _ => return Err(Error::InvalidArguments),
    };
    parser
        .set_language(&grammar)
        .map_err(|_| Error::ParseFailed)?;
    let tree = crate::syntax::parse_tree(&mut parser, source, || c.check())?;
    if tree.root_node().has_error() {
        return Err(Error::ParseFailed);
    }
    let mut w = Walker {
        src: source,
        key,
        control: c,
        count: 0,
        unit: Unit::default(),
    };
    w.unit.add_scope(None, None);
    match w.walk(tree.root_node(), 0, 0, false) {
        Ok(()) if !w.unit.tainted => return Ok(w.unit),
        Ok(()) | Err(Error::ParseFailed) => (),
        Err(err) => return Err(err),
    }
    w.unit = Unit {
        unsupported: w.unit.unsupported + 1,
        ..Unit::default()
    };
    w.unit.add_scope(None, None);
    w.isolated(tree.root_node(), 0)?;
    Ok(w.unit)
}
impl Index {
    fn resolve(&self, unit: &Unit, usage: &Usage, mode: Resolution) -> Option<String> {
        let mut current = Some(usage.scope);
        while let Some(i) = current {
            let scope = unit.scopes.get(i)?;
            match scope.names.get(&usage.name) {
                Some(Binding::Def(j)) => return Some(unit.defs.get(*j)?.id.clone()),
                Some(Binding::Import(j)) if mode == Resolution::SameDirectoryExact => {
                    let import = unit.imports.get(*j)?;
                    let mut link = import;
                    for _ in 0..16 {
                        let unit = &self.files.get(&link.target)?.1;
                        if let Some(index) = unit.forwards.get(&link.name) {
                            if unit.scopes.first()?.names.contains_key(&link.name) {
                                return None;
                            }
                            link = unit.imports.get(*index)?;
                        } else {
                            let Binding::Def(found) = unit.scopes.first()?.names.get(&link.name)?
                            else {
                                return None;
                            };
                            let d = unit.defs.get(*found)?;
                            return d.exported.then(|| d.id.clone());
                        }
                    }
                    return None;
                }
                Some(_) => return None,
                None => current = scope.parent,
            }
        }
        None
    }
    /// Reauthorize all inputs. Reuse only unchanged local bindings, always relink.
    /// Failure drops the old index. A View is explicitly scoped to one snapshot.
    pub fn refresh(
        &mut self,
        work: &Workspace,
        paths: &[&str],
        mode: Resolution,
        c: &Control,
    ) -> Result<View> {
        let mut previous = std::mem::take(self);
        c.check()?;
        if paths.is_empty() || paths.len() > 128 {
            return Err(Error::InvalidArguments);
        }
        let mut left = MAX_BYTES;
        let mut items = 0;
        let mut hits = 0;
        let mut budget = Budget::default();
        let mut ids = BTreeSet::new();
        let mut fresh = Self::default();
        for &p in paths {
            c.check()?;
            if p.len() > 256
                || work.scope.normalize(p, &work.filter)? != p
                || fresh.files.contains_key(p)
            {
                return Err(Error::InvalidPath);
            }
            let lang = language(p)?;
            let file = work.scope.read_text(
                p,
                left.min(crate::AST_FILE_BYTES),
                &work.filter,
                c,
                &mut budget,
            )?;
            if !ids.insert((file.device, file.inode)) {
                return Err(Error::Link);
            }
            left -= file.bytes;
            let key = Key {
                path: p.into(),
                device: file.device,
                inode: file.inode,
                digest: sha(file.text.as_bytes()),
                authority: work.delegation_scope(),
                schema: lang.schema(),
                mode,
            };
            let unit = match previous.files.remove(p) {
                Some((k, u)) if k == key => {
                    hits += 1;
                    u
                }
                _ => parse(&key, &file.text, c)?,
            };
            items += unit.items();
            if items > MAX_ITEMS {
                return Err(Error::Budget);
            }
            fresh.files.insert(p.into(), (key, unit));
        }
        let manifest: Vec<_> = fresh.files.values().map(|(k, _)| k).collect();
        let snapshot = sha(&serde_json::to_vec(&manifest).map_err(|_| Error::Budget)?);
        let mut view = View {
            snapshot,
            definitions: vec![],
            references: vec![],
            reverse: BTreeMap::new(),
            cache_hits: hits,
            partial: true,
            unsupported: 0,
        };
        for (p, (_, u)) in &fresh.files {
            c.check()?;
            view.definitions.extend(u.defs.iter().cloned());
            view.unsupported += u.unsupported;
            for import in &u.imports {
                if !fresh.files.contains_key(&import.target)
                    || mode != Resolution::SameDirectoryExact
                {
                    view.unsupported += 1;
                    continue;
                }
                let rev = view.reverse.entry(import.target.clone()).or_default();
                if rev.last() != Some(p) {
                    rev.push(p.clone())
                }
            }
            for r in &u.uses {
                c.check()?;
                let target = fresh.resolve(u, r, mode);
                view.references.push(Reference {
                    name: r.name.clone(),
                    location: Location {
                        path: p.clone(),
                        byte: r.byte,
                    },
                    target,
                    call: r.call,
                    from: u.scopes[r.scope].function.clone(),
                });
            }
        }
        c.check()?;
        *self = fresh;
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, Instant},
    };
    const M: Resolution = Resolution::SameDirectoryExact;
    const A: &str = "export function increment(x: number): number { return x + 1; }";
    const B: &str = "import { increment as step } from './a.ts'; const x: number = 5; function calc(x: number) { { const x = 6; step(x); } return step(x); } calc(x); missing();";
    #[test]
    fn rust_bindings_cannot_cross_functions_or_partial_modules() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f.rs");
        let base = "fn take(x: i32)->i32{x} pub fn other(x:u64)->u64{return x;}";
        fs::write(&p, base).unwrap();
        let w = Workspace::open(d.path(), &[]).unwrap();
        let c = Control::new(Duration::from_secs(4));
        let mut idx = Index::default();
        let v = idx.refresh(&w, &["f.rs"], M, &c).unwrap();
        assert!(v.partial);
        for (r, d) in v.references.iter().zip(&v.definitions) {
            assert_eq!(r.target.as_ref(), Some(&d.id));
        }
        assert_ne!(v.references[0].target, v.references[1].target);
        for bad in [
            "#[cfg(test)]",
            "foo!();",
            "trait A {}",
            "fn has(x:u64)->u64{other}",
            "fn take(y:u32)->u32{y}",
            "fn do_it(if:u32)->u32{if}",
        ] {
            fs::write(&p, format!("{base}{bad}")).unwrap();
            assert!(idx.refresh(&w, &["f.rs"], M, &c).is_err());
        }
    }
    #[test]
    fn scope_and_alias_oracle() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        fs::write(p.join("a.ts"), A).unwrap();
        fs::write(p.join("b.ts"), B).unwrap();
        let w = Workspace::open(p, &[]).unwrap();
        let c = Control::new(Duration::from_secs(4));
        let mut index = Index::default();
        let paths = &["a.ts", "b.ts"];
        let clock = Instant::now();
        let v = index.refresh(&w, paths, M, &c).unwrap();
        let cold = clock.elapsed();
        assert_eq!(v.definitions.len(), 6);
        assert_eq!(v.references.len(), 8);
        assert_eq!(v.reverse["a.ts"], ["b.ts"]);
        let shape: Vec<_> = v
            .references
            .iter()
            .map(|r| {
                (
                    &r.location,
                    v.definition_at(&r.location.path, r.location.byte)
                        .map(|d| &d.location),
                )
            })
            .collect();
        println!("ns02 oracle={}", serde_json::to_string(&shape).unwrap());
        assert_eq!(
            v.definition_at("b.ts", B.rfind("step").unwrap())
                .unwrap()
                .name,
            "increment"
        );
        assert_eq!(
            v.definition_at("b.ts", B.rfind('x').unwrap())
                .unwrap()
                .location
                .byte,
            B.find("x:").unwrap()
        );
        assert!(v.references.last().unwrap().target.is_none());
        assert_eq!(v.impact(&v.definitions[0].id).count(), 2);
        assert_eq!(
            v.references
                .iter()
                .filter(|r| r.call && r.from.is_some())
                .count(),
            2
        );
        let start = Instant::now();
        let warm = index.refresh(&w, paths, M, &c).unwrap();
        let hot = start.elapsed();
        assert_eq!(warm.cache_hits, 2);
        assert_eq!(v.snapshot, warm.snapshot);
        let path = p.join("a.ts");
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, A.replace("increment", "decrement")).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let start = Instant::now();
        let changed = index.refresh(&w, paths, M, &c).unwrap();
        let delta = start.elapsed();
        assert_eq!(changed.cache_hits, 1);
        assert_ne!(changed.snapshot, v.snapshot);
        assert!(
            changed
                .references
                .iter()
                .filter(|r| r.name == "step")
                .all(|r| r.target.is_none())
        );
        assert_eq!(
            0,
            index
                .refresh(&w, paths, Resolution::LocalOnly, &c)
                .unwrap()
                .cache_hits
        );
        println!(
            "ns02 cold_us={} warm_us={} changed_us={} bytes={} reused={}",
            cold.as_micros(),
            hot.as_micros(),
            delta.as_micros(),
            serde_json::to_vec(&v).unwrap().len(),
            changed.cache_hits
        );
    }
    #[test]
    fn authority_replace_delete_and_partial() {
        let mut idx = Index::default();
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let w = Workspace::open(p, &[]).unwrap();
        let c = Control::new(Duration::from_secs(4));
        let a = p.join("a.js");
        let js = "function f(x) {return x;} f(1);";
        fs::write(&a, js).unwrap();
        let v = idx.refresh(&w, &["a.js"], M, &c).unwrap();
        assert_eq!(v.references.len(), 2);
        assert!(v.partial);
        fs::rename(&a, p.join("b.js")).unwrap();
        fs::write(&a, js).unwrap();
        assert_eq!(idx.refresh(&w, &["a.js"], M, &c).unwrap().cache_hits, 0);
        assert_eq!(idx.refresh(&w, &["b.js"], M, &c).unwrap().cache_hits, 0);
        fs::remove_file(p.join("b.js")).unwrap();
        assert!(idx.refresh(&w, &["b.js"], M, &c).is_err());
        assert!(idx.files.is_empty());
        fs::hard_link(&a, p.join("link.js")).unwrap();
        assert!(idx.refresh(&w, &["a.js"], M, &c).is_err());
        fs::remove_file(p.join("link.js")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&a, p.join("link.js")).unwrap();
            assert!(idx.refresh(&w, &["link.js"], M, &c).is_err())
        }
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("a.js"), js).unwrap();
        let w2 = Workspace::open(other.path(), &[]).unwrap();
        assert_ne!(
            idx.refresh(&w2, &["a.js"], M, &c).unwrap().snapshot,
            v.snapshot
        );
        let restricted = Workspace::open(p, &["a.js".into()]).unwrap();
        assert!(idx.refresh(&restricted, &["a.js"], M, &c).is_err());
        fs::write(&a, "export { x } from './b.js';").unwrap();
        assert!(idx.refresh(&w, &["a.js"], M, &c).unwrap().unsupported > 0);
        fs::write(&a, "const token = 'synthetic-credential-0123456789';").unwrap();
        assert!(idx.refresh(&w, &["a.js"], M, &c).is_err());
        assert!(Language::Rust.supported());
        assert!(idx.refresh(&w, &["a.rs"], M, &c).is_err());
        c.cancel();
        assert!(matches!(
            idx.refresh(&w, &["a.js"], M, &c),
            Err(Error::Cancelled)
        ));
    }
    #[test]
    fn named_forwarding_and_cycle() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        fs::write(p.join("a.ts"), "export function ident<T>(a:T):T{return a;}").unwrap();
        fs::write(p.join("b.ts"), "export {ident as send} from './a.ts';").unwrap();
        fs::write(p.join("c.ts"), "import {send} from './b.ts'; send(1);").unwrap();
        let w = Workspace::open(p, &[]).unwrap();
        let c = Control::new(Duration::from_secs(4));
        let mut idx = Index::default();
        let paths = &["a.ts", "b.ts", "c.ts"];
        let v = idx.refresh(&w, paths, M, &c).unwrap();
        assert_eq!(v.definition_at("c.ts", 29).unwrap().name, "ident");
        fs::write(p.join("a.ts"), "export {send as ident} from './b.ts';").unwrap();
        let v = idx.refresh(&w, paths, M, &c).unwrap();
        assert_eq!(v.cache_hits, 2);
        assert!(v.references[0].target.is_none());
    }

    #[test]
    fn local_expressions_quarantine_shadowing_and_dynamic_code() {
        let d = tempfile::tempdir().unwrap();
        let code = "interface T { x:number }\nfunction good(x:T,y:number=1) { const z=x.x; if (z) return y+z; return x.x; }\nfunction bad(x:number){ {let x=3; return x;} }\nfunction dynamic(x:number){eval('x');return x;}\nfunction skip(x:number){const {x:y}=obj;return x;}\nfunction nested(x:number){return (()=>x)();}";
        fs::write(d.path().join("t.ts"), code).unwrap();
        let w = Workspace::open(d.path(), &[]).unwrap();
        let v = Index::default()
            .refresh(
                &w,
                &["t.ts"],
                Resolution::SameDirectoryExact,
                &Control::new(Duration::from_secs(4)),
            )
            .unwrap();
        let pos = code.find("x.x;").unwrap();
        assert_eq!(
            v.definition_at("t.ts", pos).unwrap().location.byte,
            code.find("x:T").unwrap()
        );
        assert!(v.definition_at("t.ts", pos + 2).is_none());
        assert_eq!(
            v.definition_at("t.ts", code.find("y+z").unwrap())
                .unwrap()
                .location
                .byte,
            code.find("y:number").unwrap()
        );
        assert!(
            v.references
                .iter()
                .all(|r| r.location.byte < code.find("function bad").unwrap())
        );
    }

    #[test]
    fn incomplete_module_cannot_leak_names_into_return_only_scopes() {
        let d = tempfile::tempdir().unwrap();
        let code = r#"import { x } from 'outside';
interface Sample { x: number }
export function first(x: Sample) { return x.x + other(x); }
function second(x: number) { return x; }
function closure(x: number) { return ((x:number) => x)(x); }
function changed(x: number) { var y=x; return y; }
function dynamic(x: number) { return eval("x"); }
function destructured({x}: Sample) { return x; }"#;
        let consumer = "import { first } from './partial.ts'; first(1);";
        fs::write(d.path().join("partial.ts"), code).unwrap();
        fs::write(d.path().join("consumer.ts"), consumer).unwrap();
        let w = Workspace::open(d.path(), &[]).unwrap();
        let c = Control::new(Duration::from_secs(4));
        let v = Index::default()
            .refresh(&w, &["partial.ts", "consumer.ts"], M, &c)
            .unwrap();
        assert!(v.partial && v.unsupported > 0);
        let edges = v
            .references
            .iter()
            .filter_map(|r| {
                v.definition_at(&r.location.path, r.location.byte)
                    .map(|d| (r.location.byte, d.location.byte))
            })
            .collect::<Vec<_>>();
        let x = code.find("x: Sample)").unwrap();
        assert_eq!(
            edges,
            vec![
                (code.find("x.x").unwrap(), x),
                (code.find("other(x)").unwrap() + 6, x),
                (
                    code.find("return x;").unwrap() + 7,
                    code.find("second(x").unwrap() + 7
                )
            ]
        );
        assert!(
            v.definition_at("consumer.ts", consumer.rfind("first").unwrap())
                .is_none()
        );
        assert!(v.definitions.iter().all(|d| !d.exported));
    }
}
