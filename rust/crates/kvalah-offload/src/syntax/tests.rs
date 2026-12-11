use super::*;
use std::time::Duration;

fn analyze(source: &str) -> Outline {
    assert!(source.len() as u64 <= AST_FILE_BYTES);
    Analyzer::default()
        .analyze(
            source,
            "sample.ts",
            &SecretFilter::new(&[]).unwrap(),
            &Control::new(Duration::from_secs(10)),
        )
        .unwrap()
}

#[test]
fn named_imports_and_reexports_share_a_per_file_budget() {
    let names = |range: std::ops::Range<usize>| {
        range
            .map(|index| format!("binding_{index}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let split = AST_ITEM_LIMIT / 2;
    let source = format!(
        "import {{ {} }} from './first.js';\nexport {{ {} }} from './second.js';\n",
        names(0..split),
        names(split..AST_ITEM_LIMIT),
    );
    let outline = analyze(&source);
    assert!(outline.complete);
    assert_eq!(outline.imports[0].names.len(), split);
    assert_eq!(outline.imports[1].names.len(), AST_ITEM_LIMIT - split);
    assert_eq!(outline.exports.len(), AST_ITEM_LIMIT - split);

    let outline = analyze(&(source + "import { overflow } from './third.js';\n"));
    assert_eq!(outline.parse_errors, 0);
    assert!(outline.truncated && !outline.complete);
    assert!(outline.truncation_reasons == [Truncation::SpecifierLimit]);
    assert_eq!(outline.imports[2].source, "./third.js");
    assert!(outline.imports[2].names.is_empty());
}

#[test]
fn the_ast_node_limit_keeps_large_valid_input_incomplete() {
    let source = "if (true) { Math.abs(123 + 4); }\n".repeat(15_000);
    let outline = analyze(&source);
    assert_eq!(outline.parse_errors, 0);
    assert!(outline.truncated && !outline.complete);
    assert!(outline.truncation_reasons == [Truncation::NodeLimit]);
}

#[test]
fn cancellation_in_tree_sitter_progress_resets_the_parser() {
    let mut parser = Parser::new();
    parser
        .set_language(&Language::TypeScript.grammar().unwrap())
        .unwrap();
    let source = "const value = { property: 0 };\n".repeat(20_000);
    let control = Control::new(Duration::from_secs(10));
    let mut checks = 0;
    let run = parse_tree(&mut parser, &source, || {
        checks += 1;
        control.cancel();
        control.check()
    });
    assert!(matches!(run, Err(Error::Cancelled)));
    // The callback interrupted Tree-sitter before the final error check.
    assert!(checks >= 2);

    let next = "export const next = 7;";
    let control = Control::new(Duration::from_secs(10));
    let tree = parse_tree(&mut parser, next, || control.check()).unwrap();
    assert!(!tree.root_node().has_error());
    assert_eq!(tree.root_node().end_byte(), next.len());
}
