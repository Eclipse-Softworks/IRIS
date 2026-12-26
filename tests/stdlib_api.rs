//! Reviewable source-level contract for the registered standard library.
//! Use the compiler lexer so comments, indentation and function bodies do
//! not make snapshots change. Re-exports and module aliases are intentional.
use iris::parser::{Lexer, Token};
use iris::stdlib::{stdlib_source, STDLIB_MODULE_NAMES};
use std::path::Path;

fn declarations(module: &str, source: &str) -> Vec<String> {
    let mut tokens = Lexer::new(source).tokenize().unwrap();
    tokens.retain(|t| !matches!(t.node, Token::DocComment(_)));
    let mut lines = Vec::new();
    let mut depth = 0usize;
    for (i, tok) in tokens.iter().enumerate() {
        match tok.node {
            Token::LBrace => depth += 1,
            Token::RBrace => depth -= 1,
            Token::Pub if depth == 0 => {
                let kind = &tokens[i + 1].node;
                let line_item = matches!(kind, Token::Type | Token::Bring | Token::Const);
                let function = matches!(kind, Token::Def | Token::Async);
                let mut fields = Vec::new();
                let mut braces = 0usize;
                for t in &tokens[i..] {
                    if matches!(t.node, Token::Eof)
                        || (function && matches!(t.node, Token::LBrace))
                        || (line_item && !fields.is_empty() && t.newline_before && braces == 0)
                    {
                        break;
                    }
                    fields.push(&source[t.span.start.0 as usize..t.span.end.0 as usize]);
                    match t.node {
                        Token::LBrace => braces += 1,
                        Token::RBrace => {
                            braces -= 1;
                            if braces == 0 {
                                break;
                            }
                        }
                        Token::Semi if braces == 0 => break,
                        _ => {}
                    }
                }
                lines.push(format!("std.{module} {}", fields.join(" ")));
            }
            _ => {}
        }
    }
    assert_eq!(depth, 0, "unbalanced module {module}");
    lines
}

#[test]
fn public_contract_is_stable() {
    let mut lines = Vec::new();
    for module in STDLIB_MODULE_NAMES {
        lines.push(format!("std.{module}"));
        lines.extend(declarations(module, stdlib_source(module).unwrap()));
    }
    lines.sort();
    let snapshot = lines.join("\n") + "\n";
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let expected = std::fs::read_to_string(root.join("docs/stdlib-api.txt")).unwrap();
    if expected.replace("\r\n", "\n") != snapshot {
        let candidate = root.join("target/stdlib-api.next.txt");
        std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        std::fs::write(&candidate, snapshot).unwrap();
        panic!(
            "Public API changed. Review docs/stdlib-api.txt against {}",
            candidate.display()
        );
    }
}

#[test]
fn signature_includes_modes_effects_and_fields_but_ignores_bodies() {
    assert_eq!(
        declarations("m", "pub type T = i64\n/// docs\npub const N: i64 = 1"),
        declarations("m", "pub type T = i64\npub const N: i64 = 1")
    );
    let text = "pub def f(x: &list<i64>) -> i64 effect alloc { 1 }\n\
                pub record Pair { x: i64, y: i64 }";
    let snapshot = declarations("example", text);
    assert_eq!(snapshot.len(), 2);
    assert_eq!(
        snapshot,
        declarations("example", &text.replace("{ 1 }", "{ 22 } // body"))
    );
    for edited in [
        text.replace("&list", "list"),
        text.replace("alloc", "io"),
        text.replace("y: i64", "y: f64"),
    ] {
        assert_ne!(snapshot, declarations("example", &edited));
    }
}
