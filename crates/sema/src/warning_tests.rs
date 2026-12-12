//! Semantic warning tests for lexical scope behavior and rollback after errors.
use super::*;
use mini_c_syntax::parser::Parser;

/// Collect warnings from successfully checked items without retaining the AST.
fn warnings_from(source: &str) -> Result<Vec<ReportedDiagnostic>, Diagnostic> {
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut policy = WarningPolicy::default();
    policy.apply_flag("-Wshadow").unwrap();
    checker.set_warning_policy(policy);
    while let Some(item) = parser.next_item()? {
        checker.check_item(item)?;
    }
    Ok(checker.take_warnings())
}

#[test]
fn shadow_of_global_by_parameter_or_local_is_reported() {
    let reports = warnings_from(
        "int value; int f(int value) { int local = value; { int local = 7; } return local; }"
    ).unwrap();
    assert_eq!(reports.len(), 2);
    assert!(reports.iter().all(|r| r.warning_group == Some("shadow")));
}

#[test]
fn sibling_blocks_do_not_shadow_each_other() {
    let reports = warnings_from(
        "int f(void) { { int x = 1; } { int x = 2; } return 0; }"
    ).unwrap();
    assert!(reports.is_empty(), "{reports:?}");
}

#[test]
fn failing_item_does_not_leak_emitted_warning() {
    let mut parser = Parser::new_with_spans(
        "int value; int f(void) { int value = 1; int value = 2; return value; }"
    );
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut policy = WarningPolicy::default();
    policy.apply_flag("-Wshadow").unwrap();
    checker.set_warning_policy(policy);
    checker.check_item(parser.next_item().unwrap().unwrap()).unwrap();
    assert!(checker.check_item(parser.next_item().unwrap().unwrap()).is_err());
    assert!(checker.take_warnings().is_empty());
}

#[test]
fn recovery_keeps_independent_expression_warnings_without_inventing_unused_bindings() {
    let source = "int f(int arg) { int local = 1; missing + arg + local; return 1 / 0; }";
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut policy = WarningPolicy::default();
    for flag in ["-Wunused-variable", "-Wunused-parameter", "-Wdiv-by-zero"] {
        policy.apply_flag(flag).unwrap();
    }
    checker.set_warning_policy(policy);
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 10);
    assert_eq!(errors.len(), 1, "{errors:?}");
    let warnings = checker.take_warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].warning_group, Some("div-by-zero"));
    assert!(checker.global("f").is_none());
}

#[test]
fn recovery_does_not_keep_speculative_warnings_from_rejected_statement() {
    let source = "int f(void) { (1 / 0) + missing; return 2 / 0; }";
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut policy = WarningPolicy::default();
    policy.apply_flag("-Wdiv-by-zero").unwrap();
    checker.set_warning_policy(policy);
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 10);
    assert_eq!(errors.len(), 1, "{errors:?}");
    let warnings = checker.take_warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].warning_group, Some("div-by-zero"));
    assert!(warnings[0].diagnostic.span.lo > source.find("return").unwrap());
}

#[test]
fn syntax_damaged_function_keeps_independent_semantic_diagnostics() {
    let source = "int f(void) { int local = 1; int broken = ; missing; return 2 / 0; } int good;";
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut policy = WarningPolicy::default();
    policy.apply_flag("-Wunused-variable").unwrap();
    policy.apply_flag("-Wdiv-by-zero").unwrap();
    checker.set_warning_policy(policy);
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 10);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].span.lo < errors[1].span.lo);
    assert!(errors[1].message.contains("missing"), "{errors:?}");
    let warnings = checker.take_warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].warning_group, Some("div-by-zero"));
    assert!(checker.global("f").is_none());
    assert!(checker.global("good").is_some());
}

#[test]
fn syntax_damaged_function_rolls_back_even_without_semantic_errors() {
    let mut parser = Parser::new("int f(void) { int broken = ; return 0; } int good;");
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 10);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(checker.global("f").is_none());
    assert!(checker.global("good").is_some());
}
