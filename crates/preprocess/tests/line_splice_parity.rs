//! Phase-2 line splices must produce logical ordinary tokens while physical
//! diagnostics map to the real token characters in batch and streaming CPP.
#![cfg(feature = "internal-rcc")]
use mini_c_preprocess::internal_rcc::{stream, CppTokens};
use mini_c_preprocess::token_origins::TokenOrigins;
use mini_c_preprocess::{file, file_with_origins, Config};
use mini_c_syntax::lexer::{scan, ParserTokenSource};
use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

fn fixture(label: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mini-c-line-splice-{label}-{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("input.c");
    std::fs::write(&root, source).unwrap();
    root
}

fn args() -> Vec<OsString> {
    ["-E", "-std=c99", "-nostdinc"].into_iter().map(OsString::from).collect()
}

fn token_texts(text: &str) -> Vec<String> {
    scan(text).expect("scan preprocessed text").into_iter()
        .map(|token| token.text.to_string()).collect()
}

fn gcc_tokens(root: &PathBuf) -> Option<Vec<String>> {
    let output = Command::new("cc")
        .args(["-std=c99", "-pedantic-errors", "-E", "-P"]).arg(root)
        .output().ok()?;
    assert!(output.status.success(), "GCC -E failed: {}",
        String::from_utf8_lossy(&output.stderr));
    Some(token_texts(&String::from_utf8_lossy(&output.stdout)))
}

#[test]
fn ordinary_identifier_and_pp_number_splices_match_gcc_in_batch_stream_and_parser() {
    for (label, eol) in [("lf", "\n"), ("crlf", "\r\n")] {
        let source = format!(concat!(
            "int var\\{eol}iable = 1;{eol}",
            "int number = 1\\{eol}2;{eol}",
            "int total = var\\{eol}iable + number;{eol}",
        ), eol = eol);
        let root = fixture(label, &source);
        let args = args();
        let gcc = gcc_tokens(&root);
        if let Some(gcc) = &gcc {
            for expected in ["variable", "12", "total"] {
                assert!(gcc.iter().any(|token| token == expected),
                    "GCC missing {expected}: {gcc:?}");
            }
        }

        let batch = file(&root, &Config { executable: "internal".into(), args: args.clone() })
            .expect("internal batch preprocessing");
        assert!(!batch.contains("\\\n") && !batch.contains("\\\r"), "raw splice leaked: {batch:?}");
        let batch_tokens = token_texts(&batch);
        let streamed: Vec<_> = stream::start(&root, &args).unwrap()
            .collect::<Result<Vec<_>, _>>().unwrap();
        let stream_spellings: Vec<String> = streamed.iter()
            .map(|token| token.spelling.to_string()).collect();
        assert_eq!(stream_spellings, batch_tokens, "{label} stream/batch tokens");
        if let Some(gcc) = &gcc {
            assert_eq!(&batch_tokens, gcc, "{label} internal/GCC tokens");
        }

        let (_, origins) = file_with_origins(&root, &Config {
            executable: "internal".into(), args: args.clone(),
        }).unwrap();
        let variable_output = batch.find("variable").expect("batch variable");
        let variable = origins.lookup(variable_output).expect("variable origin");
        assert_eq!(variable.line, 1, "{label}");
        assert_eq!(variable.column, 5, "{label}");
        assert_eq!(&variable.source[variable.source_start..variable.source_end],
            format!("var\\{eol}iable"), "{label} physical variable span");
        let first_line = variable.source.split('\n').next().unwrap();
        assert_eq!(variable.excerpt(variable_output, variable_output + "variable".len()),
            Some((first_line, 5, first_line.chars().count() + 1)), "{label}");

        let number_output = batch.rfind("12").expect("batch number");
        let number = origins.lookup(number_output).expect("number origin");
        assert_eq!(&number.source[number.source_start..number.source_end],
            format!("1\\{eol}2"), "{label} physical pp-number span");

        let parser_origins = Rc::new(RefCell::new(TokenOrigins::default()));
        let mut parser_tokens = CppTokens::new(
            stream::start(&root, &args).expect("start parser stream"),
            Rc::clone(&parser_origins),
        );
        let mut parser_texts = Vec::new();
        while let Some(token) = parser_tokens.next_parser_token(None).expect("parser token") {
            parser_texts.push(token.text.to_string());
        }
        assert_eq!(parser_texts, batch_tokens, "{label} parser/batch spellings");
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }
}

#[test]
fn leading_splice_token_origins_map_to_continuation_token_start() {
    let source = concat!(
        "int f(void) {\n",
        "    return \\\n",
        "missing_name;\n",
        "}\n",
        "int number = \\\n",
        "12;\n",
    );
    let root = fixture("leading", source);
    let args = args();
    let expected_start = source.find("missing_name").unwrap();
    let expected_end = expected_start + "missing_name".len();
    let number_start = source.find("12").unwrap();
    let number_end = number_start + 2;

    let (output, origins) = file_with_origins(&root, &Config {
        executable: "internal".into(), args: args.clone(),
    }).unwrap();
    let output_start = output.find("missing_name").expect("batch token");
    let origin = origins.lookup(output_start).expect("batch origin");
    assert_eq!((origin.source_start, origin.source_end), (expected_start, expected_end));
    assert_eq!((origin.line, origin.column), (3, 1));
    assert_eq!(origin.excerpt(output_start, output_start + "missing_name".len()),
        Some(("missing_name;", 1, 13)));
    let number_output = output.rfind("12").expect("batch number");
    let number_origin = origins.lookup(number_output).expect("batch number origin");
    assert_eq!((number_origin.source_start, number_origin.source_end),
        (number_start, number_end));
    assert_eq!((number_origin.line, number_origin.column), (6, 1));
    assert_eq!(number_origin.excerpt(number_output, number_output + 2),
        Some(("12;", 1, 3)));

    let streamed: Vec<_> = stream::start(&root, &args).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap();
    let token = streamed.iter().find(|token| token.spelling.as_ref() == "missing_name")
        .expect("stream token");
    assert_eq!((token.line, token.column), (3, 1));
    assert_eq!((token.site.start, token.site.end), (expected_start, expected_end));
    assert_eq!(&token.site.source[token.site.start..token.site.end], "missing_name");
    assert_eq!(token.site.excerpt(), Some(("missing_name;", 1, 13)), "stream SourceSite excerpt");
    let number = streamed.iter().find(|token| token.spelling.as_ref() == "12")
        .expect("stream pp-number");
    assert_eq!((number.line, number.column), (6, 1));
    assert_eq!((number.site.start, number.site.end), (number_start, number_end));
    assert_eq!(number.site.excerpt(), Some(("12;", 1, 3)), "stream pp-number excerpt");

    let parser_origins = Rc::new(RefCell::new(TokenOrigins::default()));
    let mut parser_tokens = CppTokens::new(
        stream::start(&root, &args).expect("start parser stream"), Rc::clone(&parser_origins),
    );
    let mut found = None;
    while let Some(token) = parser_tokens.next_parser_token(None).expect("parser token") {
        if token.text.as_ref() == "missing_name" {
            found = Some(token);
            break;
        }
    }
    let token = found.expect("parser missing_name");
    let origins = parser_origins.borrow();
    let origin = origins.lookup(token.span.lo).expect("parser origin");
    assert_eq!((origin.source_start, origin.source_end), (expected_start, expected_end));
    assert_eq!((origin.line, origin.column), (3, 1));
    assert_eq!(origin.excerpt(token.span.lo, token.span.hi), Some(("missing_name;", 1, 13)));
    std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
}
