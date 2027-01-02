//! Source-local warning policy regressions, independent of directive parsing.
use super::*;
use crate::ast::Span;
use crate::diag::Diagnostic;

fn warning(offset: usize, group: &'static str) -> ReportedDiagnostic {
    ReportedDiagnostic::warning(Diagnostic::semantic(Span { lo: offset, hi: offset }, "test"), group)
}

#[test]
fn nested_scopes_restore_prior_state_and_resolve_late_reports() {
    let mut base = WarningPolicy::default();
    base.apply_flag("-Werror=shadow").unwrap();
    let mut source = SourceWarningPolicy::default();
    source.push(0).unwrap();
    source.set(10, "shadow", SourceWarningSetting::Ignored).unwrap();
    source.push(15).unwrap();
    source.set(20, "shadow", SourceWarningSetting::Warning).unwrap();
    source.pop(30).unwrap();
    source.pop(40).unwrap();
    for (offset, severity) in [
        (40, Some(DiagnosticSeverity::Error)), (10, None),
        (20, Some(DiagnosticSeverity::Warning)), (30, None),
        (9, Some(DiagnosticSeverity::Error)), (39, None),
    ] {
        assert_eq!(source.resolve(&base, &warning(offset, "shadow")), severity);
    }
}

#[test]
fn source_can_enable_disabled_producer_without_enabling_other_locations() {
    let base = WarningPolicy::default();
    let mut source = SourceWarningPolicy::default();
    source.push(0).unwrap();
    source.set(10, "unused-variable", SourceWarningSetting::Error).unwrap();
    source.pop(20).unwrap();
    let producers = source.producer_policy(&base);
    assert!(producers.enabled("unused-variable"));
    assert!(!producers.enabled("unused-parameter"));
    assert_eq!(source.resolve(&base, &warning(9, "unused-variable")), None);
    assert_eq!(source.resolve(&base, &warning(10, "unused-variable")), Some(DiagnosticSeverity::Error));
    assert_eq!(source.resolve(&base, &warning(20, "unused-variable")), None);
}

#[test]
fn global_suppression_does_not_hide_errors_even_with_source_override() {
    let mut base = WarningPolicy::default();
    base.apply_flag("-w").unwrap();
    let mut source = SourceWarningPolicy::default();
    source.set(0, "shadow", SourceWarningSetting::Error).unwrap();
    assert!(!source.producer_policy(&base).any_enabled());
    assert_eq!(source.resolve(&base, &warning(0, "shadow")), None);
    let error = ReportedDiagnostic::error(warning(0, "shadow").diagnostic);
    assert_eq!(source.resolve(&base, &error), Some(DiagnosticSeverity::Error));
}

#[test]
fn same_offset_last_setting_wins_and_invalid_events_do_not_change_state() {
    let base = WarningPolicy::default();
    let mut source = SourceWarningPolicy::default();
    assert!(source.pop(0).is_err());
    assert!(source.set(0, "unsupported", SourceWarningSetting::Error).is_err());
    source.set(10, "shadow", SourceWarningSetting::Error).unwrap();
    source.set(10, "shadow", SourceWarningSetting::Warning).unwrap();
    assert!(source.set(9, "shadow", SourceWarningSetting::Ignored).is_err());
    assert_eq!(source.resolve(&base, &warning(10, "shadow")), Some(DiagnosticSeverity::Warning));
    assert_eq!(source.changes.len(), 1);
    source.push(30).unwrap();
    assert!(source.pop(29).is_err());
    assert!(source.set(20, "shadow", SourceWarningSetting::Ignored).is_err());
    source.pop(30).unwrap();
    assert_eq!(source.changes.len(), 1);
}

#[test]
fn leading_comments_do_not_hide_diagnostic_directives() {
    let text = concat!(
        "/* lead */ #pragma GCC diagnostic error \"-Wconversion\"\n",
        "int first;\n",
        "/* multi\n",
        "line */ #pragma GCC diagnostic ignored \"-Wconversion\"\n",
        "int second;\n",
        "// line\n",
        "#pragma GCC diagnostic error \"-Wfloat-conversion\"\n",
        "int third;\n",
    );
    let policy = SourceWarningPolicy::from_preprocessed(text);
    let base = WarningPolicy::default();
    assert_eq!(policy.resolve(&base, &warning(text.find("first").unwrap(), "conversion")),
        Some(DiagnosticSeverity::Error));
    assert_eq!(policy.resolve(&base, &warning(text.find("second").unwrap(), "conversion")), None);
    assert_eq!(policy.resolve(&base, &warning(text.find("third").unwrap(), "float-conversion")),
        Some(DiagnosticSeverity::Error));
    for bad in [
        "int before; /* c */ #pragma GCC diagnostic error \"-Wconversion\"\nint after;\n",
        "int before; /* multi\nline */ #pragma GCC diagnostic error \"-Wconversion\"\nint after;\n",
    ] {
        let policy = SourceWarningPolicy::from_preprocessed(bad);
        assert_eq!(policy.resolve(&base, &warning(bad.find("after").unwrap(), "conversion")),
            None, "{bad}");
    }
    let after_line =
        "int before; /* multi\nline */\n#pragma GCC diagnostic error \"-Wconversion\"\nint after;\n";
    let policy = SourceWarningPolicy::from_preprocessed(after_line);
    assert_eq!(policy.resolve(&base, &warning(after_line.find("after").unwrap(), "conversion")),
        Some(DiagnosticSeverity::Error));
}

#[test]
fn preprocessed_directives_use_lexical_order_and_ignore_comment_contents() {
    let text = r#"
# 1 "header.h" 1
# pragma GCC diagnostic error "-Wconversion"
int first;
/*
#pragma GCC diagnostic ignored "-Wconversion"
*/
int second;
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wfloat-conversion"
int third;
#pragma GCC diagnostic pop
int fourth;
#pragma GCC diagnostic pop
int fifth;
"#;
    let policy = SourceWarningPolicy::from_preprocessed(text);
    let base = WarningPolicy::default();
    for (name, severity) in [
        ("first", Some(DiagnosticSeverity::Error)), ("second", Some(DiagnosticSeverity::Error)),
        ("third", None), ("fourth", Some(DiagnosticSeverity::Error)), ("fifth", None),
    ] {
        assert_eq!(policy.resolve(&base, &warning(text.find(name).unwrap(), "float-conversion")), severity, "{name}");
    }
    assert!(policy.producer_policy(&base).enabled("float-conversion"));
}

#[test]
fn c_umbrella_leaf_pragmas_override_cli_enablement_and_severity() {
    let text = concat!(
        "#pragma GCC diagnostic ignored \"-Wsign-compare\"\n",
        "int sc_ignored;\n",
        "#pragma GCC diagnostic warning \"-Wsign-compare\"\n",
        "int sc_warning;\n",
        "#pragma GCC diagnostic error \"-Wsign-compare\"\n",
        "int sc_error;\n",
    );
    let policy = SourceWarningPolicy::from_preprocessed(text);
    let mut base = WarningPolicy::default();
    base.apply_flag("-Wextra").unwrap();
    for (name, severity) in [
        ("sc_ignored", None), ("sc_warning", Some(DiagnosticSeverity::Warning)),
        ("sc_error", Some(DiagnosticSeverity::Error)),
    ] {
        assert_eq!(policy.resolve(&base, &warning(text.find(name).unwrap(), "sign-compare")),
            severity, "{name}");
    }

    let text = concat!(
        "#pragma GCC diagnostic ignored \"-Wunused-parameter\"\n",
        "int up_ignored;\n",
        "#pragma GCC diagnostic warning \"-Wunused-parameter\"\n",
        "int up_warning;\n",
        "#pragma GCC diagnostic error \"-Wunused-parameter\"\n",
        "int up_error;\n",
    );
    let policy = SourceWarningPolicy::from_preprocessed(text);
    let mut base = WarningPolicy::default();
    base.apply_flag("-Wall").unwrap();
    base.apply_flag("-Wextra").unwrap();
    for (name, severity) in [
        ("up_ignored", None), ("up_warning", Some(DiagnosticSeverity::Warning)),
        ("up_error", Some(DiagnosticSeverity::Error)),
    ] {
        assert_eq!(policy.resolve(&base, &warning(text.find(name).unwrap(), "unused-parameter")),
            severity, "{name}");
    }

    let text = concat!(
        "#pragma GCC diagnostic ignored \"-Wsign-conversion\"\n",
        "int sign_ignored;\n",
        "#pragma GCC diagnostic warning \"-Wsign-conversion\"\n",
        "int sign_warning;\n",
        "#pragma GCC diagnostic error \"-Wsign-conversion\"\n",
        "int sign_error;\n",
    );
    let policy = SourceWarningPolicy::from_preprocessed(text);
    let mut base = WarningPolicy::default();
    base.apply_flag("-Wconversion").unwrap();
    for (name, severity) in [
        ("sign_ignored", None), ("sign_warning", Some(DiagnosticSeverity::Warning)),
        ("sign_error", Some(DiagnosticSeverity::Error)),
    ] {
        assert_eq!(policy.resolve(&base, &warning(text.find(name).unwrap(), "sign-conversion")),
            severity, "{name}");
    }
}

#[test]
fn conversion_pragma_only_propagates_positive_settings_to_leaf_warnings() {
    let text = concat!(
        "#pragma GCC diagnostic error \"-Wconversion\"\n",
        "int first;\n",
        "#pragma GCC diagnostic ignored \"-Wconversion\"\n",
        "int second;\n",
        "#pragma GCC diagnostic warning \"-Wconversion\"\n",
        "int third;\n",
    );
    let policy = SourceWarningPolicy::from_preprocessed(text);
    let base = WarningPolicy::default();
    for group in ["conversion", "float-conversion", "sign-conversion"] {
        let first = warning(text.find("first").unwrap(), group);
        let second = warning(text.find("second").unwrap(), group);
        let third = warning(text.find("third").unwrap(), group);
        assert_eq!(policy.resolve(&base, &first), Some(DiagnosticSeverity::Error),
            "{group} first");
        assert_eq!(policy.resolve(&base, &second),
            (group != "conversion").then_some(DiagnosticSeverity::Error),
            "{group} second");
        assert_eq!(policy.resolve(&base, &third), Some(DiagnosticSeverity::Warning),
            "{group} third");
    }

    let text = "#pragma GCC diagnostic ignored \"-Wconversion\"\nint only;\n";
    let policy = SourceWarningPolicy::from_preprocessed(text);
    let mut base = WarningPolicy::default();
    base.apply_flag("-Wconversion").unwrap();
    let offset = text.find("only").unwrap();
    assert_eq!(policy.resolve(&base, &warning(offset, "conversion")), None);
    assert_eq!(policy.resolve(&base, &warning(offset, "float-conversion")),
        Some(DiagnosticSeverity::Warning));
    assert_eq!(policy.resolve(&base, &warning(offset, "sign-conversion")),
        Some(DiagnosticSeverity::Warning));
}

#[test]
fn shared_policy_discovery_skips_absent_hash_and_scans_once_preserving_shape() {
    use crate::lexer::{directive_walk_stats, reset_directive_walk_stats};
    use crate::pack::SourcePackPolicy;

    let false_positive = format!(
        "{}int ordinary_declarations_do_not_matter;\n",
        "int package_diagnostics;\n".repeat(64));
    assert!(!false_positive.contains('#'));
    reset_directive_walk_stats();
    let policies = SourcePolicies::from_preprocessed(&false_positive);
    assert_eq!(directive_walk_stats(), (0, 0, 0),
        "absent '#' must skip both policy scans");
    assert!(policies.warning.changes.is_empty());
    assert_eq!(policies.pack.active_at(0), None);

    reset_directive_walk_stats();
    assert!(SourceWarningPolicy::from_preprocessed(&false_positive).changes.is_empty());
    assert_eq!(SourcePackPolicy::from_preprocessed(&false_positive).active_at(0), None);
    assert_eq!(directive_walk_stats(), (0, 0, 0),
        "individual constructors also skip sources without '#'");

    let with_hash = "#line 7 \"logical.h\"\nint package_diagnostics;\nint pack_diagnostic_value;\n";
    reset_directive_walk_stats();
    let policies = SourcePolicies::from_preprocessed(with_hash);
    assert_eq!(directive_walk_stats(), (1, 6, 1),
        "one discovery walk over 6 tokens and 1 directive callback");
    assert!(policies.warning.changes.is_empty());
    assert_eq!(policies.pack.active_at(with_hash.find("int package").unwrap()), None);

    let real = concat!(
        "int package_diagnostics;\n",
        "/* #pragma pack(1) */\n",
        "const char *fake = \"#pragma GCC diagnostic error \\\"-Wconversion\\\"\";\n",
        "#pragma pack(push, 1)\n",
        "struct A { char c; long x; };\n",
        "#pragma GCC diagnostic error \"-Wconversion\"\n",
        "int after_warning;\n",
        "#pragma pack(pop)\n",
        "#pragma GCC diagnostic ignored \"-Wconversion\"\n",
        "int after_pop;\n",
    );
    let struct_offset = real.find("struct A").unwrap();
    let before_offset = real.find("int package_diagnostics").unwrap();
    let warning_offset = real.find("int after_warning").unwrap();
    let pop_offset = real.find("int after_pop").unwrap();
    reset_directive_walk_stats();
    let (warning_policy, pack_policy) = SourcePolicies::from_preprocessed(real).into_parts();
    let stats = directive_walk_stats();
    assert_eq!((stats.0, stats.2), (1, 4),
        "four real pragmas in one discovery pass; comments/literals ignored");
    assert_eq!(pack_policy.active_at(struct_offset), Some(1));
    assert_eq!(pack_policy.active_at(pop_offset), None);
    let base = WarningPolicy::default();
    assert_eq!(warning_policy.resolve(&base, &warning(before_offset, "conversion")), None);
    assert_eq!(warning_policy.resolve(&base, &warning(warning_offset, "conversion")),
        Some(DiagnosticSeverity::Error));
    assert_eq!(warning_policy.resolve(&base, &warning(pop_offset, "conversion")), None);

    reset_directive_walk_stats();
    let warning_separate = SourceWarningPolicy::from_preprocessed(real);
    let pack_separate = SourcePackPolicy::from_preprocessed(real);
    assert_eq!(directive_walk_stats().0, 2,
        "separate legacy constructors retain independent single-policy scans");
    assert_eq!(pack_separate.active_at(struct_offset), Some(1));
    assert_eq!(warning_separate.resolve(&base, &warning(warning_offset, "conversion")),
        Some(DiagnosticSeverity::Error));
}

#[test]
fn combined_policy_discovery_preserves_lexical_error_prefix_and_offsets() {
    use crate::lexer::{directive_walk_stats, reset_directive_walk_stats};
    let source = "#pragma pack(1)\n\"unterminated\n";
    reset_directive_walk_stats();
    let (warning_policy, pack_policy) = SourcePolicies::from_preprocessed(source).into_parts();
    assert_eq!(directive_walk_stats(), (1, 0, 1),
        "directive before the lexical error is visited once; scanner stops at the error");
    let directive_end = source.find('\n').unwrap();
    assert_eq!(pack_policy.active_at(directive_end), Some(1));
    assert!(warning_policy.changes.is_empty());
}
