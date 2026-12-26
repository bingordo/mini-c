//! M2.25: byte-accurate parser diagnostics and bounded malformed-input tests.
use mini_c_syntax::{
    ast::Span,
    parser::Parser,
    source::SourceFile,
    stream::ItemSource,
};

fn syntax_error(source: &str) -> mini_c_syntax::diag::Diagnostic {
    let mut parser = Parser::new(source);
    loop {
        match parser.next_item() {
            Err(e) => return e,
            Ok(Some(_)) => (),
            Ok(None) => panic!("invalid input was silently accepted: {source:?}"),
        }
    }
}

#[test]
fn truncated_top_level_specifiers_are_rejected_at_eof() {
    for source in ["typedef", "extern", "static", "typedef  ", "int a;\nextern"] {
        let error = syntax_error(source);
        assert!(
            error.message.contains("expected type specifier"),
            "{source:?}: {error:?}"
        );
        assert_eq!(
            error.span,
            Span { lo: source.len(), hi: source.len() },
            "{source:?}"
        );
    }
}

#[test]
fn eof_diagnostics_use_end_of_source_not_byte_zero() {
    for (source, expected) in [
        ("int x", "expected ';'"),
        ("int", "expected identifier"),
        ("int f(", "expected parameter type"),
        ("int f(void", "expected ')'"),
        ("int f(void) {", "unterminated function body"),
        ("int f(void) { return", "expected expression"),
        ("int f(void) { return 1", "expected ';'"),
        ("int f(void) { { int x;", "unterminated function body"),
        ("int f(void) { int *", "expected identifier"),
    ] {
        let error = syntax_error(source);
        assert!(
            error.message.contains(expected),
            "for {source:?} expected {expected:?}, found {error:?}"
        );
        assert_eq!(
            error.span,
            Span { lo: source.len(), hi: source.len() },
            "for {source:?}"
        );
    }
}

#[test]
fn unexpected_non_eof_token_retains_its_span() {
    for (source, location, expected) in [
        ("int x )", Span { lo: 6, hi: 7 }, "expected ';'"),
        ("int f(void) { return ) ; }", Span { lo: 21, hi: 22 }, "expected expression"),
        ("int f(,);", Span { lo: 6, hi: 7 }, "expected parameter type"),
    ] {
        let error = syntax_error(source);
        assert_eq!(error.span, location, "{source:?}: {error:?}");
        assert!(error.message.contains(expected), "{error:?}");
    }
}

#[test]
fn diagnostic_positions_are_utf8_byte_offsets() {
    // This is a comment, so the scanner accepts the non-ASCII text.
    let source = "/* β */\nint x";
    let error = syntax_error(source);
    assert_eq!(error.span.lo, source.len());
    let file = SourceFile::new("input.c", source);
    assert_eq!(file.location(error.span.lo), (2, 6));
}

#[test]
fn bad_input_mutations_terminate_without_panicking() {
    let good = "int f(int x) { if (x) { return x + 1; } return 0; }";
    // Remove each byte once from an all-ASCII valid program. Accept a valid
    // mutation or report an error, but never panic or loop indefinitely.
    for i in 0..good.len() {
        let mut source = good.to_owned();
        source.remove(i);
        let completed = std::panic::catch_unwind(|| {
            let mut parser = Parser::new(&source);
            for _ in 0..8 {
                match parser.next_item() {
                    Ok(Some(_)) => (),
                    Ok(None) | Err(_) => return,
                }
            }
            panic!("parser produced too many items from {source:?}");
        });
        assert!(completed.is_ok(), "parser panic for mutation at {i}");
    }
}

#[test]
fn broad_diagnostic_codes_remain_stable() {
    use mini_c_syntax::diag::DiagnosticCode;
    let syntax = syntax_error("int = 4;");
    assert_eq!(syntax.code, DiagnosticCode::SyntaxExpectedDeclarator);
    assert_eq!(syntax.code.as_str(), "S0104");

    let lexical = syntax_error("int x; @");
    assert_eq!(lexical.code, DiagnosticCode::LexicalInvalidCharacter);
    assert_eq!(lexical.code.as_str(), "L0103");

    let semantic = mini_c_syntax::diag::Diagnostic::semantic(
        Span { lo: 3, hi: 4 }, "bad type",
    );
    assert_eq!(semantic.code.as_str(), "T0001");
}

#[test]
fn recovers_multiple_bad_declarations_and_keeps_valid_following_items() {
    use mini_c_syntax::stream::ExternalItem;
    let source = "int first = ; int ok; int second = ; int tail;";
    let mut parser = Parser::new(source);
    let mut names = Vec::new();
    let errors = parser.for_each_item_recovering(4, |item| {
        if let ExternalItem::Declaration(decl) = item { names.push(decl.name); }
    });
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert_eq!(names, ["ok", "tail"]);
    assert!(errors[0].span.lo < errors[1].span.lo);
}

#[test]
fn recovery_skips_failed_function_body_and_resumes_at_next_item() {
    use mini_c_syntax::stream::ExternalItem;
    let source = "int bad(void) { int x = ; return 0; } int good;";
    let mut parser = Parser::new(source);
    let mut names = Vec::new();
    let errors = parser.for_each_item_recovering(4, |item| {
        if let ExternalItem::Declaration(decl) = item { names.push(decl.name); }
    });
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(names, ["good"]);
}

#[test]
fn recovery_clears_failed_typedef_without_losing_prior_typedefs() {
    use mini_c_syntax::stream::ExternalItem;
    let source = "typedef int Good; typedef long Bad = ; Good ok; Bad broken;";
    let mut parser = Parser::new(source);
    let mut names = Vec::new();
    let errors = parser.for_each_item_recovering(8, |item| {
        if let ExternalItem::Declaration(decl) = item { names.push(decl.name); }
    });
    assert_eq!(names, ["ok"]);
    assert_eq!(errors.len(), 2, "{errors:?}");
}

#[test]
fn recovery_does_not_loop_on_invalid_utf8_or_missing_semicolon() {
    use mini_c_syntax::stream::ExternalItem;
    for (source, expected_declarations) in [
        ("int x = ; @; int y;", 1),
        ("int x int y; int z;", 2),
        ("int f(void) { /* unfinished", 0),
        ("int a = 123abc; int y;", 1),
    ] {
        let mut parser = Parser::new(source);
        let mut count = 0;
        let errors = parser.for_each_item_recovering(4, |item| {
            if matches!(item, ExternalItem::Declaration(_)) { count += 1; }
        });
        assert!(!errors.is_empty(), "{source:?}");
        assert!(errors.len() <= 4);
        assert_eq!(count, expected_declarations, "{source:?}");
    }
}

#[test]
fn recovery_error_limit_bounds_work_and_zero_disables_parsing() {
    let source = "int a = ; int b = ; int c = ; int good;";
    let mut parser = Parser::new(source);
    assert!(parser.for_each_item_recovering(0, |_| panic!("should not parse")).is_empty());
    let errors = parser.for_each_item_recovering(2, |_| ());
    assert_eq!(errors.len(), 2);
}

#[test]
fn fine_grained_syntax_codes_are_independent_of_messages() {
    use mini_c_syntax::diag::DiagnosticCode;
    let cases = [
        ("int x", DiagnosticCode::SyntaxExpectedToken, "S0101"),
        ("int f(void) { return 3 ) }", DiagnosticCode::SyntaxExpectedToken, "S0101"),
        ("int f(void) { return ) ; }", DiagnosticCode::SyntaxExpectedExpression, "S0102"),
        ("int x = 18446744073709551616;", DiagnosticCode::SyntaxIntegerOverflow, "S0103"),
        ("int x; @", DiagnosticCode::LexicalInvalidCharacter, "L0103"),
        ("int x = 123abc;", DiagnosticCode::LexicalNumericSuffix, "L0102"),
        ("int x; /*", DiagnosticCode::LexicalUnterminatedComment, "L0101"),
    ];
    for (source, kind, code) in cases {
        let error = syntax_error(source);
        assert_eq!(error.code, kind, "{source:?}: {error:?}");
        assert_eq!(error.code.as_str(), code);
    }
}


#[test]
fn declarator_errors_have_stable_codes_and_precise_tokens() {
    use mini_c_syntax::diag::DiagnosticCode;
    let cases = [
        ("int *;", ";", DiagnosticCode::SyntaxExpectedDeclarator, "S0104"),
        ("int;", ";", DiagnosticCode::SyntaxExpectedDeclarator, "S0104"),
        ("typedef int;", ";", DiagnosticCode::SyntaxExpectedDeclarator, "S0104"),
        ("int f(,);", ",", DiagnosticCode::SyntaxExpectedParameter, "S0106"),
        ("int f(int x,);", ")", DiagnosticCode::SyntaxExpectedParameter, "S0106"),
        ("int f(void x);", "void", DiagnosticCode::SyntaxExpectedParameter, "S0106"),
        ("typedef static int T;", "static", DiagnosticCode::SyntaxInvalidDeclaration, "S0105"),
        ("typedef int T = 1;", "=", DiagnosticCode::SyntaxInvalidDeclaration, "S0105"),
        ("int x { return 0; }", "{", DiagnosticCode::SyntaxInvalidDeclaration, "S0105"),
        ("int f(void) { typedef extern int T; }", "extern", DiagnosticCode::SyntaxInvalidDeclaration, "S0105"),
        ("int f(void) { typedef int T = 1; }", "=", DiagnosticCode::SyntaxInvalidDeclaration, "S0105"),
    ];
    for (source, needle, code, expected_code) in cases {
        let error = syntax_error(source);
        let lo = source.find(needle).unwrap();
        assert_eq!(error.code, code, "{source:?}: {error:?}");
        assert_eq!(error.code.as_str(), expected_code);
        assert_eq!(error.span, Span { lo, hi: lo + needle.len() }, "{source:?}: {error:?}");
    }
}

#[test]
fn incomplete_parameter_lists_report_eof_with_specific_code() {
    use mini_c_syntax::diag::DiagnosticCode;
    for source in ["int f(", "int f(int x,", "int f(int x,   "] {
        let error = syntax_error(source);
        assert_eq!(error.code, DiagnosticCode::SyntaxExpectedParameter, "{source:?}: {error:?}");
        assert_eq!(error.span, Span { lo: source.len(), hi: source.len() });
    }
}

#[test]
fn bounded_declarator_mutations_cannot_panic_or_loop() {
    // Bounded, deterministic insertions, deletions, and truncation at every
    // character boundary in nested declarators and typedef-scope fixtures.
    let seeds = [
        "typedef int Value; Value values[3];",
        "int (*callback)(int);",
        "int (*table[2])(int);",
        "struct Pair { int left; long right; };",
        "int run(int *p, int a[4]) { return p[0] + a[1]; }",
        "int f(void) { typedef int T; T x=1; return x; }",
    ];
    for seed in seeds {
        assert!(seed.is_ascii());
        for at in 0..=seed.len() {
            let mut inserted = seed.to_owned();
            inserted.insert(at, '@');
            for source in [inserted.as_str(), &seed[..at]] {
                for located in [false, true] {
                    let result = std::panic::catch_unwind(|| {
                        let mut parser = if located {
                            Parser::new_with_spans(source)
                        } else {
                            Parser::new(source)
                        };
                        let errors = parser.for_each_item_recovering(4, |_| ());
                        assert!(errors.len() <= 4);
                    });
                    assert!(result.is_ok(),
                        "parser panicked for located={located} mutated={source:?}");
                }
            }
            if at < seed.len() {
                let mut deleted = seed.to_owned();
                deleted.remove(at);
                let result = std::panic::catch_unwind(|| {
                    let mut parser = Parser::new_with_spans(&deleted);
                    let errors = parser.for_each_item_recovering(4, |_| ());
                    assert!(errors.len() <= 4);
                });
                assert!(result.is_ok(), "parser panicked for deletion={deleted:?}");
            }
        }
    }
}

#[test]
fn recovery_collects_independent_block_errors_without_delivering_damaged_function() {
    use mini_c_syntax::stream::ExternalItem;
    let source = "int bad(void) { int x = ; { int y = ; } return ; } int good;";
    let mut parser = Parser::new(source);
    let mut names = Vec::new();
    let errors = parser.for_each_item_recovering(8, |item| match item {
        ExternalItem::Declaration(decl) => names.push(decl.name),
        ExternalItem::Function(_) => panic!("damaged function delivered"),
        _ => (),
    });
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].span.lo < errors[1].span.lo);
    assert_eq!(names, ["good"]);
}

#[test]
fn block_recovery_respects_error_budget_and_preserves_fail_fast_api() {
    let source = "int bad(void) { int x = ; int y = ; int z = ; } int good;";
    let mut parser = Parser::new(source);
    let errors = parser.for_each_item_recovering(2, |_| panic!("unexpected item"));
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(Parser::new(source).next_item().is_err());
}

#[test]
fn silent_consumer_rejection_restores_parser_typedef_binding() {
    use mini_c_syntax::stream::ExternalItem;
    let mut parser = Parser::new("typedef int T; int f(void) { T = 1; return 0; }");
    let mut saw_function = false;
    let errors = parser.for_each_item_diagnosing(8, |item, _, damaged| {
        assert!(!damaged);
        match item {
            ExternalItem::Typedef(_) => (false, Vec::new()),
            ExternalItem::Function(_) => {
                saw_function = true;
                (true, Vec::new())
            }
            _ => panic!("unexpected item"),
        }
    });
    assert!(errors.is_empty(), "{errors:?}");
    assert!(saw_function);
}
