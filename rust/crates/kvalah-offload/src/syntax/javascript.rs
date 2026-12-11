use super::{
    AST_ITEM_LIMIT, AST_NODE_LIMIT, DIAGNOSTIC_LIMIT, Diagnostic, Import, Outline, Positions,
    Range, Symbol, Truncation, admitted,
};
use crate::{Control, Result, filter::SecretFilter};
use serde_json::{Value, json};
use tree_sitter::{Node, TreeCursor};

mod literal;

const BINDING_LIMIT: usize = 128;
const PARAMETER_LIMIT: usize = 32;

pub(super) fn extract(
    root: Node<'_>,
    text: &str,
    positions: &Positions,
    filter: &SecretFilter,
    control: &Control,
    outline: &mut Outline,
) -> Result<()> {
    let mut extract = Extract {
        text,
        positions,
        filter,
        outline,
        remaining_specifiers: AST_ITEM_LIMIT,
    };
    let mut cursor = root.walk();
    for visited in 0..AST_NODE_LIMIT {
        if visited % 128 == 0 {
            control.check()?;
        }
        extract.visit(cursor.node());
        if !advance(&mut cursor) {
            break;
        }
        if visited + 1 == AST_NODE_LIMIT {
            extract.outline.truncate(Truncation::NodeLimit);
        }
    }

    // Match the Node oracle's static declarations first, then runtime calls.
    extract
        .outline
        .imports
        .sort_by_key(|entry| matches!(entry.kind, "require" | "dynamic"));
    extract
        .outline
        .exports
        .sort_by_key(|entry| entry["name"] == "module.exports");
    if root.has_error() && extract.outline.parse_errors == 0 {
        extract.problem(root, "SYNTAX_ERROR");
    }
    Ok(())
}

fn advance(cursor: &mut TreeCursor<'_>) -> bool {
    if cursor.goto_first_child() {
        return true;
    }
    loop {
        if cursor.goto_next_sibling() {
            return true;
        }
        if !cursor.goto_parent() {
            return false;
        }
    }
}

struct Extract<'a> {
    text: &'a str,
    positions: &'a Positions,
    filter: &'a SecretFilter,
    outline: &'a mut Outline,
    remaining_specifiers: usize,
}

impl Extract<'_> {
    fn visit(&mut self, node: Node<'_>) {
        if node.is_error() || node.is_missing() {
            let code = if node.is_missing() {
                "MISSING_TOKEN"
            } else {
                "SYNTAX_ERROR"
            };
            self.problem(node, code);
            return;
        }

        match node.kind() {
            "import_statement" => self.import_statement(node),
            "export_statement" => self.export_statement(node),
            "call_expression" => self.call(node),
            "assignment_expression" | "augmented_assignment_expression" => self.assignment(node),
            "variable_declarator" => self.variable(node),
            "method_definition"
            | "abstract_method_signature"
            | "method_signature"
            | "field_definition"
            | "public_field_definition" => self.class_member(node),
            _ => {
                if let Some(kind) = declaration_kind(node) {
                    self.declaration(node, kind);
                }
            }
        }
    }

    fn range(&self, node: Node<'_>) -> Range {
        self.positions.range(node.start_byte(), node.end_byte())
    }

    fn line(&self, node: Node<'_>) -> usize {
        self.positions.locate(node.start_byte()).line
    }

    fn problem(&mut self, node: Node<'_>, code: &'static str) {
        self.outline.parse_errors += 1;
        if self.outline.diagnostics.len() < DIAGNOSTIC_LIMIT {
            let range = self.range(node);
            self.outline.diagnostics.push(Diagnostic { code, range });
        }
    }

    fn token(&mut self, node: Node<'_>) -> Option<String> {
        if node.is_missing() || node.is_error() {
            return None;
        }
        let raw = self.text.get(node.byte_range())?;
        let payload = if node.kind() == "string" {
            raw.get(1..raw.len().checked_sub(1)?)?
        } else {
            raw
        };
        // An escaped spelling can decode to a value caught by the secret policy.
        // Check both the source file and the value before exposing it.
        let Some(value) = literal::decode(payload) else {
            self.outline.truncate(Truncation::InvalidEscape);
            return None;
        };
        admitted(&value, self.filter, self.outline).then_some(value)
    }

    fn declaration(&mut self, node: Node<'_>, kind: &'static str) {
        let owner = export_owner(node);
        let name = if let Some(name) = node.child_by_field_name("name") {
            self.token(name)
        } else if owner.is_some_and(|export| has_token(export, "default")) {
            Some(String::from("default"))
        } else {
            None
        };
        let Some(name) = name else {
            return;
        };
        let mut symbol = Symbol::new(name, kind, self.range(node), Some(owner.is_some()));
        match kind {
            "function" => self.function_metadata(node, &mut symbol),
            "class" => symbol.extends = self.class_base(node),
            _ => {}
        }
        self.record(symbol, owner);
    }

    fn record(&mut self, symbol: Symbol, owner: Option<Node<'_>>) {
        if let Some(export) = owner
            && !has_token(export, "default")
            && export
                .parent()
                .is_some_and(|parent| parent.kind() == "program")
        {
            self.outline
                .export(json!({"name":symbol.name,"line":self.line(export)}));
        }
        self.outline.symbol(symbol);
    }

    fn variable(&mut self, node: Node<'_>) {
        let Some(binding) = node.child_by_field_name("name") else {
            return;
        };
        let owner = export_owner(node);
        let range = self.range(node);
        let value = node.child_by_field_name("value");
        let kind = match value.map(|node| node.kind()) {
            Some("arrow_function" | "function_expression" | "generator_function") => "function",
            Some("class") => "class",
            _ => "variable",
        };
        let mut todo = vec![binding];
        let mut total = 0;
        while let Some(binding) = todo.pop() {
            total += 1;
            if total > BINDING_LIMIT {
                self.outline.truncate(Truncation::BindingLimit);
                break;
            }
            match binding.kind() {
                "identifier" | "shorthand_property_identifier_pattern" => {
                    if let Some(name) = self.token(binding) {
                        let mut symbol = Symbol::new(name, kind, range, Some(owner.is_some()));
                        if kind == "function"
                            && let Some(value) = value
                        {
                            self.function_metadata(value, &mut symbol);
                        }
                        self.record(symbol, owner);
                    }
                }
                "pair_pattern" | "assignment_pattern" | "object_assignment_pattern" => {
                    let field = if binding.kind() == "pair_pattern" {
                        "value"
                    } else {
                        "left"
                    };
                    todo.extend(binding.child_by_field_name(field));
                }
                "rest_pattern" | "object_pattern" | "array_pattern" => {
                    let mut cursor = binding.walk();
                    let from = todo.len();
                    todo.extend(binding.named_children(&mut cursor).take(BINDING_LIMIT + 1));
                    todo[from..].reverse();
                }
                _ => {}
            }
        }
    }

    fn function_metadata(&mut self, node: Node<'_>, symbol: &mut Symbol) {
        symbol.asynchronous = Some(has_token(node, "async"));
        let mut params = Vec::new();
        if let Some(list) = node.child_by_field_name("parameters") {
            let mut cursor = list.walk();
            for item in list
                .named_children(&mut cursor)
                .filter(|item| item.kind() != "comment")
            {
                if params.len() == PARAMETER_LIMIT {
                    self.outline.truncate(Truncation::ParameterLimit);
                    break;
                }
                params.push(self.parameter(item));
            }
        } else if let Some(item) = node.child_by_field_name("parameter") {
            params.push(self.parameter(item));
        }
        symbol.params = Some(params);
    }

    fn parameter(&mut self, parameter: Node<'_>) -> String {
        let pattern = parameter
            .child_by_field_name("pattern")
            .or_else(|| parameter.child_by_field_name("name"))
            .unwrap_or(parameter);
        let defaulted = parameter.child_by_field_name("value").is_some()
            || pattern.kind() == "assignment_pattern";
        let rest = pattern.kind() == "rest_pattern";
        let name = match pattern.kind() {
            "assignment_pattern" => pattern.child_by_field_name("left"),
            "rest_pattern" => pattern.named_child(0),
            _ => Some(pattern),
        };
        let Some(name) = name.filter(|item| matches!(item.kind(), "identifier" | "this")) else {
            return String::from("{…}");
        };
        let Some(name) = self.token(name) else {
            return String::from("{…}");
        };
        if rest {
            format!("...{name}")
        } else if defaulted {
            format!("{name}=")
        } else {
            name
        }
    }

    fn class_base(&mut self, node: Node<'_>) -> Option<String> {
        let clause = child(node, "class_heritage")?.named_child(0)?;
        let base = match clause.kind() {
            "extends_clause" => clause.child_by_field_name("value")?,
            "implements_clause" => return None,
            _ => clause,
        };
        if matches!(base.kind(), "identifier" | "type_identifier") {
            self.token(base)
        } else {
            Some(String::from("…"))
        }
    }

    fn class_member(&mut self, node: Node<'_>) {
        let Some(class) = node
            .parent()
            .filter(|body| body.kind() == "class_body")
            .and_then(|body| body.parent())
        else {
            return;
        };
        let binding = class
            .parent()
            .filter(|parent| parent.kind() == "variable_declarator");
        let owner = export_owner(binding.unwrap_or(class));
        let name = binding
            .and_then(|binding| binding.child_by_field_name("name"))
            .or_else(|| class.child_by_field_name("name"));
        let class_name = if let Some(name) =
            name.filter(|name| matches!(name.kind(), "identifier" | "type_identifier"))
        {
            self.token(name)
        } else {
            owner
                .filter(|owner| has_token(*owner, "default"))
                .map(|_| String::from("default"))
        };
        let Some(class_name) = class_name else {
            return;
        };
        let Some(key) = node
            .child_by_field_name("name")
            .or_else(|| node.child_by_field_name("property"))
        else {
            return;
        };
        let member = match key.kind() {
            "computed_property_name" | "number" => Some(String::from("[computed]")),
            _ => self.token(key),
        };
        let Some(member) = member else {
            return;
        };
        let static_member = has_token(node, "static");
        let kind = if matches!(node.kind(), "field_definition" | "public_field_definition") {
            "property"
        } else if member == "constructor" && !static_member {
            "constructor"
        } else {
            "method"
        };
        let name = format!("{class_name}.{member}");
        if admitted(&name, self.filter, self.outline) {
            let mut symbol = Symbol::new(name, kind, self.range(node), Some(owner.is_some()));
            symbol.static_member = Some(static_member);
            self.outline.symbol(symbol);
        }
    }

    fn import_statement(&mut self, node: Node<'_>) {
        let required = child(node, "import_require_clause");
        let source = node
            .child_by_field_name("source")
            .or_else(|| required.and_then(|clause| clause.child_by_field_name("source")));
        let Some(source) = source.and_then(|source| self.token(source)) else {
            return;
        };
        let mut names = Vec::new();
        if let Some(clause) = child(node, "import_clause") {
            let mut cursor = clause.walk();
            for item in clause.named_children(&mut cursor) {
                match item.kind() {
                    "identifier" => names.push(Some(String::from("default"))),
                    "namespace_import" => names.push(Some(String::from("*"))),
                    "named_imports" => names.extend(self.specifier_names(item, "import_specifier")),
                    _ => {}
                }
            }
        }
        let kind = if required.is_some() {
            "require"
        } else if has_token(node, "type") {
            "type"
        } else {
            "import"
        };
        self.outline.import(Import {
            source,
            line: self.line(node),
            kind,
            names,
        });
    }

    fn take_specifier(&mut self) -> bool {
        if self.remaining_specifiers == 0 {
            self.outline.truncate(Truncation::SpecifierLimit);
            return false;
        }
        self.remaining_specifiers -= 1;
        true
    }

    fn specifier_names(&mut self, node: Node<'_>, kind: &str) -> Vec<Option<String>> {
        let mut cursor = node.walk();
        let mut names = Vec::new();
        for specifier in node
            .named_children(&mut cursor)
            .filter(|node| node.kind() == kind)
        {
            if !self.take_specifier() {
                break;
            }
            names.push(
                specifier
                    .child_by_field_name("name")
                    .and_then(|name| self.token(name)),
            );
        }
        names
    }

    fn export_statement(&mut self, node: Node<'_>) {
        let line = self.line(node);
        if has_token(node, "default") {
            self.outline.export(json!({"name":"default","line":line}));
            return;
        }

        let source_node = node.child_by_field_name("source");
        let source = source_node.and_then(|source| self.token(source));
        if source_node.is_some() && source.is_none() {
            return;
        }

        let mut names = Vec::new();
        if let Some(clause) = child(node, "export_clause") {
            let mut cursor = clause.walk();
            for spec in clause
                .named_children(&mut cursor)
                .filter(|item| item.kind() == "export_specifier")
            {
                if !self.take_specifier() {
                    break;
                }
                let local = spec
                    .child_by_field_name("name")
                    .and_then(|name| self.token(name));
                let name = spec
                    .child_by_field_name("alias")
                    .and_then(|name| self.token(name))
                    .or_else(|| local.clone());
                if let Some(name) = name {
                    self.export_alias(&name, local.as_deref(), source.as_deref(), line);
                }
                names.push(local);
            }
        } else if let Some(namespace) = child(node, "namespace_export") {
            if let Some(name) = namespace.named_child(0).and_then(|name| self.token(name)) {
                self.export_alias(&name, None, source.as_deref(), line);
            }
            names.push(None);
        } else if source.is_some() && has_token(node, "*") {
            self.outline
                .export(json!({"name":"*","from":source,"line":line}));
            names.push(Some(String::from("*")));
        }
        if let Some(source) = source {
            self.outline.import(Import {
                source,
                line,
                kind: "reexport",
                names,
            });
        }
    }

    fn export_alias(&mut self, name: &str, local: Option<&str>, source: Option<&str>, line: usize) {
        let mut entry = json!({"name":name,"local":local,"line":line});
        if let Some(source) = source {
            entry["from"] = Value::from(source);
        }
        self.outline.export(entry);
    }

    fn call(&mut self, node: Node<'_>) {
        let Some(callee) = node.child_by_field_name("function") else {
            return;
        };
        let kind = if callee.kind() == "import" {
            "dynamic"
        } else if callee.kind() == "identifier"
            && self.text.get(callee.byte_range()) == Some("require")
        {
            "require"
        } else {
            return;
        };
        let argument = node
            .child_by_field_name("arguments")
            .filter(|item| item.kind() == "arguments")
            .and_then(|args| {
                let mut cursor = args.walk();
                args.named_children(&mut cursor)
                    .find(|item| item.kind() != "comment")
            });
        if let Some(argument) = argument.filter(|argument| argument.kind() == "string") {
            if let Some(source) = self.token(argument) {
                self.outline.import(Import {
                    source,
                    line: self.line(node),
                    kind,
                    names: Vec::new(),
                });
            }
        } else {
            self.outline.dynamic_non_literal += 1;
        }
    }

    fn assignment(&mut self, node: Node<'_>) {
        let Some(left) = node.child_by_field_name("left") else {
            return;
        };
        let module = left.child_by_field_name("object").is_some_and(|object| {
            object.kind() == "identifier" && self.text.get(object.byte_range()) == Some("module")
        });
        if module
            && left
                .child_by_field_name("property")
                .or_else(|| left.child_by_field_name("index"))
                .and_then(|key| self.token(key))
                .as_deref()
                == Some("exports")
        {
            self.outline
                .export(json!({"name":"module.exports","line":self.line(node)}));
        }
    }
}

fn child<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|item| item.kind() == kind)
}

fn has_token(node: Node<'_>, kind: &str) -> bool {
    node.children(&mut node.walk())
        .any(|child| child.kind() == kind)
}

fn export_owner(node: Node<'_>) -> Option<Node<'_>> {
    let mut parent = node.parent();
    while parent.is_some_and(|node| {
        matches!(
            node.kind(),
            "lexical_declaration" | "variable_declaration" | "ambient_declaration"
        )
    }) {
        parent = parent.and_then(|node| node.parent());
    }
    parent.filter(|node| node.kind() == "export_statement")
}

fn declaration_kind(node: Node<'_>) -> Option<&'static str> {
    Some(match node.kind() {
        "function_declaration" | "generator_function_declaration" | "function_signature" => {
            "function"
        }
        "function_expression" | "generator_function"
            if export_owner(node).is_some_and(|owner| has_token(owner, "default")) =>
        {
            "function"
        }
        "class_declaration" | "abstract_class_declaration" => "class",
        "class" if export_owner(node).is_some_and(|owner| has_token(owner, "default")) => "class",
        "interface_declaration" => "interface",
        "type_alias_declaration" => "type",
        "enum_declaration" => "enum",
        "internal_module" | "module" => "namespace",
        _ => return None,
    })
}
