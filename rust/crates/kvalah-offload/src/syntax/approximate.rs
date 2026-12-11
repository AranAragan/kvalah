use super::{Import, Language, Outline, Positions, Symbol, admitted};
use crate::{Control, Result, filter::SecretFilter};
use regex::Regex;
use std::sync::LazyLock;

struct Rules {
    language: Language,
    symbols: Vec<(Regex, &'static str)>,
    imports: Vec<Regex>,
}

static RULES: LazyLock<Vec<Rules>> = LazyLock::new(|| {
    [
        (
            Language::Python,
            &[
                (r"^(\s*)(?:async\s+)?def\s+([A-Za-z_][A-Za-z_0-9]*)\s*\(", "function"),
                (r"^(\s*)class\s+([A-Za-z_][A-Za-z_0-9]*)", "class"),
            ][..],
            &[r"^\s*(?:from\s+([A-Za-z0-9_.]+)\s+import|import\s+([A-Za-z0-9_.]+))"][..],
        ),
        (
            Language::Go,
            &[
                (r"^()func\s+(?:\([^)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)\s*\(", "function"),
                (r"^()type\s+([A-Za-z_][A-Za-z0-9_]*)\s+(?:struct|interface)", "type"),
            ][..],
            &[r#"^\s*(?:import\s+)?"([^"]+)""#][..],
        ),
        (
            Language::Rust,
            &[
                (r"^(\s*)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)", "function"),
                (r"^(\s*)(?:pub\s+)?(?:struct|enum|trait)\s+([A-Za-z_][A-Za-z0-9_]*)", "type"),
            ][..],
            &[r"^\s*use\s+([A-Za-z0-9_:]+)"][..],
        ),
        (
            Language::Jvm,
            &[
                (r"^(\s*)(?:public|private|protected|internal|static|final|abstract|\s)*\s*(?:class|interface|enum|record)\s+([A-Za-z_][A-Za-z_0-9]*)", "class"),
                (r"^(\s+)(?:public|private|protected|internal|static|final|override|suspend|async|\s)+[A-Za-z_0-9<>\[\]\s?]*\s([A-Za-z_][A-Za-z0-9_]*)\s*\([^;]*$", "method"),
            ][..],
            &[r"^\s*(?:import|using)\s+([A-Za-z0-9_.]+)"][..],
        ),
    ]
    .into_iter()
    .map(|(language, symbols, imports)| Rules {
        language,
        symbols: symbols.iter().map(|(pattern, kind)| (expression(pattern), *kind)).collect(),
        imports: imports.iter().map(|pattern| expression(pattern)).collect(),
    })
    .collect()
});

fn expression(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static outline expression")
}

pub(super) fn extract(
    language: Language,
    text: &str,
    positions: &Positions,
    filter: &SecretFilter,
    control: &Control,
    outline: &mut Outline,
) -> Result<()> {
    let Some(rules) = RULES.iter().find(|rule| rule.language == language) else {
        return Ok(());
    };
    let mut offset = 0;
    for (row, line) in text.split_inclusive('\n').enumerate() {
        if row % 128 == 0 {
            control.check()?;
        }
        for (pattern, kind) in &rules.symbols {
            if let Some(captures) = pattern.captures(line)
                && let Some(name) = captures.get(2)
            {
                if admitted(name.as_str(), filter, outline) {
                    let kind = if language == Language::Python
                        && *kind == "function"
                        && !captures[1].is_empty()
                    {
                        "method"
                    } else {
                        kind
                    };
                    let range = positions.range(offset + name.start(), offset + name.end());
                    let exported = (language == Language::Go)
                        .then(|| name.as_str().as_bytes()[0].is_ascii_uppercase());
                    let mut symbol = Symbol::new(name.as_str().into(), kind, range, exported);
                    symbol.end_line = None;
                    outline.symbol(symbol);
                }
                break;
            }
        }
        for pattern in &rules.imports {
            if let Some(captures) = pattern.captures(line)
                && let Some(source) = captures.get(1).or_else(|| captures.get(2))
                && admitted(source.as_str(), filter, outline)
            {
                outline.import(Import {
                    source: source.as_str().into(),
                    line: row + 1,
                    kind: "import",
                    names: Vec::new(),
                });
            }
        }
        offset += line.len();
    }
    Ok(())
}
