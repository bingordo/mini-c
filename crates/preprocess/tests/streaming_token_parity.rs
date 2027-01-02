//! Streaming parser tokens must preserve the vendored rcc preprocessor's exact
//! spellings, macro expansion traces, physical origins and virtual offsets.
#![cfg(feature = "internal-rcc")]
use mini_c_preprocess::internal_rcc::{stream, CppTokens};
use mini_c_preprocess::token_origins::{MacroOrigin, TokenOrigins};
use mini_c_preprocess::{file, Config};
use mini_c_syntax::lexer::{scan, ParserTokenSource};
use mini_c_syntax::ast::Span;
use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

fn fixture(label: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mini-c-stream-parity-{label}-{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("input.c");
    std::fs::write(&root, source).unwrap();
    root
}

fn expansion_names(mut expansion: Option<&MacroOrigin>) -> Vec<String> {
    let mut names = Vec::new();
    while let Some(frame) = expansion {
        names.push(frame.name.to_string());
        expansion = frame.parent.as_deref();
    }
    names
}

#[test]
fn vendor_stream_and_parser_tokens_preserve_spellings_expansions_and_origins() {
    let source = concat!(
        "#define CAT(a,b) a ## b\n",
        "#define STR(x) #x\n",
        "#define APPLY(f,x) f(x)\n",
        "#define PICK(x) ((x) + CAT(v, 12))\n",
        "int CAT(val, ue) = PICK(7);\n",
        "const char *text = STR(hello world);\n",
        "const char *spliced = \"ab\\\n",
        "cd\";\n",
        "/* ordinary comment */\n",
        "#line 40 \"logical.h\"\n",
        "int line_value = __LINE__;\n",
    );
    let root = fixture("parity", source);
    let args: Vec<OsString> = ["-E", "-std=c11", "-nostdinc"].into_iter()
        .map(OsString::from).collect();

    // Raw vendored-rcc streaming spellings (the worker boundary).
    let raw: Vec<_> = stream::start(&root, &args).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap();
    assert!(raw.iter().any(|token| token.expansion.is_some()));
    assert!(raw.iter().any(|token| token.spelling.as_ref() == "v12"));
    assert!(raw.iter().any(|token| token.spelling.as_ref() == "\"abcd\""));

    // Internal batch output tokenized through the same syntax scanner.
    let batch = file(&root, &Config {
        executable: "internal".into(), args: args.clone(),
    }).unwrap();
    let batch_tokens: Vec<String> = scan(&batch).unwrap().into_iter()
        .map(|token| token.text.to_string()).collect();
    let raw_spellings: Vec<&str> = raw.iter()
        .map(|token| token.spelling.as_ref()).collect();
    assert_eq!(raw_spellings, batch_tokens.iter().map(String::as_str)
        .collect::<Vec<_>>(), "vendor stream/batch token parity");

    if Command::new("cc").arg("--version").output().is_ok() {
        let external = file(&root, &Config {
            executable: "cc".into(), args: args.clone(),
        }).unwrap();
        let external_tokens: Vec<String> = scan(&external).unwrap().into_iter()
            .map(|token| token.text.to_string()).collect();
        assert_eq!(external_tokens, batch_tokens, "host cc/internal spelling parity");
    }

    let origins = Rc::new(RefCell::new(TokenOrigins::default()));
    let mut tokens = CppTokens::new(
        stream::start(&root, &args).expect("start parser stream"),
        Rc::clone(&origins),
    );
    let mut expected_start = 0usize;
    let mut seen = 0usize;
    while let Some(token) = tokens.next_parser_token(None).expect("parser token") {
        let raw_token = raw.get(seen)
            .unwrap_or_else(|| panic!("extra parser token {:?}", token.text.as_ref()));
        let text = token.text.as_ref();
        assert_eq!(text, raw_token.spelling.as_ref(), "spelling at token {seen}");
        assert_eq!(token.span, Span { lo: expected_start, hi: expected_start + text.len() },
            "virtual span at token {seen}");
        {
            let origins = origins.borrow();
            let origin = origins.lookup(expected_start)
                .unwrap_or_else(|| panic!("missing origin at offset {expected_start}"));
            assert_eq!(origin.output_start, expected_start);
            assert_eq!(origin.output_end, expected_start + text.len());
            assert_eq!(origin.source_start, raw_token.site.start);
            assert_eq!(origin.source_end, raw_token.site.end);
            assert_eq!(origin.source.as_ref(), raw_token.site.source.as_ref());
            assert_eq!(origin.file.as_ref(), raw_token.site.file.as_ref());
            assert_eq!(origin.line, raw_token.site.line);
            assert_eq!(origin.column, raw_token.column);
            assert_eq!(expansion_names(origin.expansion.as_deref()),
                expansion_names(raw_token.expansion.as_deref()),
                "macro expansion trace at token {seen}");
        }
        expected_start = expected_start.saturating_add(text.len().saturating_add(1));
        seen += 1;
    }
    assert_eq!(seen, raw.len(), "all vendored tokens reached parser");
    let root_dir = root.parent().unwrap().to_path_buf();
    std::fs::remove_dir_all(root_dir).unwrap();
}
