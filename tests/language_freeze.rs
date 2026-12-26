//! Reviewable RC6 language inventory. A failed comparison only writes to target/.
use clap::CommandFactory;
use iris::parser::{Lexer, Token};
use iris::pass::effect_registry::EffectRegistry;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::Path;

fn lexical_surface(lines: &mut Vec<String>) {
    // Probe the lexer itself. Candidate words from comments and local names
    // are harmless because ordinary identifiers are discarded.
    let words: BTreeSet<_> = include_str!("../src/parser/lexer.rs")
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'))
        .collect();
    for word in words {
        let tokens = Lexer::new(word).tokenize().unwrap();
        if !matches!(tokens[0].node, Token::Ident(_)) {
            lines.push(format!("word {word} {:?}", tokens[0].node));
        }
    }
    probe_symbols("", lines);
}

// Probe punctuation tokens of up to three characters. Skip comments,
// string delimiters and identifiers. A skipped suffix is not a token.
fn probe_symbols(prefix: &str, lines: &mut Vec<String>) {
    for sign in "!#$%&()*+,-./:;<=>?@[\\]^{|}~".chars() {
        let symbol = format!("{prefix}{sign}");
        if symbol.len() < 3 {
            probe_symbols(&symbol, lines);
        }
        let Ok(tokens) = Lexer::new(&symbol).tokenize() else {
            continue;
        };
        if tokens.len() == 2
            && tokens[0].span.start.0 == 0
            && tokens[0].span.end.0 as usize == symbol.len()
            && !matches!(tokens[0].node, Token::DocComment(_))
        {
            lines.push(format!("symbol {symbol} {:?}", tokens[0].node));
        }
    }
}

fn cli_surface(lines: &mut Vec<String>) {
    let mut cli = iris::cli::Cli::command();
    cli.build();
    for cmd in [
        &cli,
        cli.find_subcommand("run").unwrap(),
        cli.find_subcommand("build").unwrap(),
    ] {
        let mut position = 0;
        for arg in cmd.get_arguments() {
            let mut names = Vec::new();
            if let Some(short) = arg.get_short() {
                names.push(format!("-{short}"));
            }
            if let Some(long) = arg.get_long() {
                names.push(format!("--{long}"));
            }
            if names.is_empty() {
                position += 1;
                names.push(format!("{position}:<{}>", arg.get_id()));
            }
            let values = arg.get_possible_values();
            let choices = values.iter().map(|v| v.get_name()).collect::<Vec<_>>();
            lines.push(format!(
                "cli {} {} {:?} required={} default={:?} choices={:?}",
                cmd.get_name(),
                names.join(" "),
                arg.get_action(),
                arg.is_required_set(),
                arg.get_default_values(),
                choices
            ));
        }
    }
}

#[test]
fn rc6_language_surface_is_frozen() {
    let mut lines = Vec::new();
    lexical_surface(&mut lines);
    cli_surface(&mut lines);
    for name in iris::lsp::builtin_function_names()
        .iter()
        .collect::<BTreeSet<_>>()
    {
        lines.push(format!("completion {name}"));
    }
    for (name, effects) in EffectRegistry::new().builtins {
        lines.push(format!("effects {name} {}", effects.display()));
    }
    for code in iris::explain::codes() {
        lines.push(format!("explain {code}"));
    }
    // stdlib_api compares declarations to this snapshot. Pin the reviewed
    // snapshot too, so regenerating it alone cannot bypass the freeze.
    let api = include_str!("../docs/stdlib-api.txt").replace("\r\n", "\n");
    lines.push(format!(
        "stdlib-api sha256 {:x}",
        Sha256::digest(api.as_bytes())
    ));
    lines.sort();
    let actual = lines.join("\n") + "\n";
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let frozen = std::fs::read_to_string(root.join("docs/rc6-language.txt")).unwrap();
    if frozen.replace("\r\n", "\n") != actual {
        let path = root.join("target/rc6-language.next.txt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        panic!(
            "RC6 language surface changed. Compare docs/rc6-language.txt with {}",
            path.display()
        );
    }
}
