//! Focused tests for GCC-style warning policy and diagnostic severity.
use super::*;

    #[test]
    fn shadow_warning_is_opt_in_and_promotable() {
        let mut options = WarningPolicy::default();
        let sample = ReportedDiagnostic::warning(
            Diagnostic::semantic(Span { lo: 0, hi: 0 }, "shadowed binding"),
            "shadow",
        );
        assert_eq!(options.resolve(&sample), None);
        options.apply_flag("-Wall").unwrap();
        options.apply_flag("-Wextra").unwrap();
        assert_eq!(options.resolve(&sample), None);
        assert!(options.enabled("unused-variable"));
        assert!(options.enabled("unused-parameter"));
        options.apply_flag("-Wshadow").unwrap();
        assert_eq!(options.resolve(&sample), Some(DiagnosticSeverity::Warning));
        options.apply_flag("-Werror").unwrap();
        assert_eq!(options.resolve(&sample), Some(DiagnosticSeverity::Error));
        options.apply_flag("-Wno-shadow").unwrap();
        assert_eq!(options.resolve(&sample), None);
        options.apply_flag("-Wshadow").unwrap();
        assert_eq!(options.resolve(&sample), Some(DiagnosticSeverity::Error));
    }

    #[test]
    fn unknown_group_is_not_accepted_as_implemented() {
        let mut options = WarningPolicy::default();
        assert!(options.apply_flag("-Wformat").is_err());
        assert!(options.apply_flag("-Wunused-variable").is_ok());
        assert!(options.apply_flag("-Wno-format").is_err());
        assert!(options.apply_flag("-Wextra").is_ok());
        assert!(!options.enabled("conversion"));
        assert!(options.apply_flag("-Wno-unused-parameter").is_ok());
    }

    #[test]
    fn errors_cannot_be_suppressed_by_warning_options() {
        let report = ReportedDiagnostic::error(
            Diagnostic::semantic(Span { lo: 0, hi: 0 }, "bad type"),
        );
        assert_eq!(WarningPolicy::default().resolve(&report), Some(DiagnosticSeverity::Error));
    }

#[test]
fn per_group_werror_enables_and_promotes_only_selected_warning() {
    let mut policy = WarningPolicy::default();
    let shadow = ReportedDiagnostic::warning(
        Diagnostic::semantic(Span { lo: 1, hi: 2 }, "shadow"), "shadow");
    let unused = ReportedDiagnostic::warning(
        Diagnostic::semantic(Span { lo: 3, hi: 4 }, "unused"), "unused-variable");

    policy.apply_flag("-Werror=shadow").unwrap();
    assert_eq!(policy.resolve(&shadow), Some(DiagnosticSeverity::Error));
    assert_eq!(policy.resolve(&unused), None);

    policy.apply_flag("-Wall").unwrap();
    assert_eq!(policy.resolve(&unused), Some(DiagnosticSeverity::Warning));

    policy.apply_flag("-Werror").unwrap();
    assert_eq!(policy.resolve(&unused), Some(DiagnosticSeverity::Error));
    policy.apply_flag("-Wno-error=unused-variable").unwrap();
    assert_eq!(policy.resolve(&unused), Some(DiagnosticSeverity::Warning));
    assert_eq!(policy.resolve(&shadow), Some(DiagnosticSeverity::Error));
}

#[test]
fn per_group_warning_error_controls_do_not_claim_unsupported_groups() {
    let mut policy = WarningPolicy::default();
    for flag in ["-Werror=format", "-Wno-error=format",
                 "-Werror=", "-Wno-error="] {
        assert!(policy.apply_flag(flag).is_err(), "{flag}");
    }
    policy.apply_flag("-Werror=unused-parameter").unwrap();
    assert!(policy.enabled("unused-parameter"));
    policy.apply_flag("-Wno-error=unused-parameter").unwrap();
    let param = ReportedDiagnostic::warning(
        Diagnostic::semantic(Span { lo: 0, hi: 0 }, "unused parameter"),
        "unused-parameter");
    assert_eq!(policy.resolve(&param), Some(DiagnosticSeverity::Warning));
}

#[test]
fn sign_conversion_can_be_promoted_without_enabling_conversion() {
    let mut policy = WarningPolicy::default();
    policy.apply_flag("-Werror=sign-conversion").unwrap();
    assert!(policy.enabled("sign-conversion"));
    assert!(!policy.enabled("conversion"));
    let report = ReportedDiagnostic::warning(
        Diagnostic::semantic(Span { lo: 1, hi: 2 }, "signedness"),
        "sign-conversion");
    assert_eq!(policy.resolve(&report), Some(DiagnosticSeverity::Error));
    policy.apply_flag("-Wno-error=sign-conversion").unwrap();
    assert_eq!(policy.resolve(&report), Some(DiagnosticSeverity::Warning));
}

#[test]
fn float_conversion_is_implied_by_conversion_but_overridable() {
    let mut policy = WarningPolicy::default();
    assert!(!policy.enabled("float-conversion"));
    policy.apply_flag("-Wconversion").unwrap();
    assert!(policy.enabled("float-conversion"));
    policy.apply_flag("-Wno-float-conversion").unwrap();
    assert!(!policy.enabled("float-conversion"));
    policy.apply_flag("-Wfloat-conversion").unwrap();
    assert!(policy.enabled("float-conversion"));
    policy.apply_flag("-Werror=float-conversion").unwrap();
    let report = ReportedDiagnostic::warning(
        Diagnostic::semantic(Span { lo: 0, hi: 1 }, "float narrowing"),
        "float-conversion");
    assert_eq!(policy.resolve(&report), Some(DiagnosticSeverity::Error));
}

#[test]
fn c_umbrella_defaults_and_leaf_overrides_match_gcc() {
    let policy = |flags: &[&str]| {
        let mut policy = WarningPolicy::default();
        for flag in flags { policy.apply_flag(flag).unwrap(); }
        policy
    };
    let defaults = policy(&[]);
    assert!(!defaults.enabled("sign-compare"));
    assert!(!defaults.enabled("unused-parameter"));
    assert!(!defaults.enabled("sign-conversion"));
    assert!(!defaults.enabled("float-conversion"));
    let wall = policy(&["-Wall"]);
    assert!(wall.enabled("unused-variable"));
    assert!(wall.enabled("unused-but-set-variable"));
    assert!(!wall.enabled("sign-compare"));
    assert!(!wall.enabled("unused-parameter"));
    let extra = policy(&["-Wextra"]);
    assert!(extra.enabled("sign-compare"));
    assert!(!extra.enabled("unused-parameter"));
    let both = policy(&["-Wall", "-Wextra"]);
    assert!(both.enabled("sign-compare"));
    assert!(both.enabled("unused-parameter"));
    let explicit_unused = policy(&["-Wextra", "-Wunused"]);
    assert!(explicit_unused.enabled("unused-parameter"));
    assert!(!policy(&["-Wextra", "-Wno-unused"]).enabled("unused-parameter"));
    assert!(!policy(&["-Wno-unused", "-Wall", "-Wextra"]).enabled("unused-parameter"));
    assert!(!policy(&["-Wall", "-Wextra", "-Wno-unused"]).enabled("unused-parameter"));
    assert!(policy(&["-Wsign-compare"]).enabled("sign-compare"));
    assert!(!policy(&["-Wextra", "-Wno-sign-compare"]).enabled("sign-compare"));
    assert!(!policy(&["-Wno-sign-compare", "-Wextra"]).enabled("sign-compare"));
    assert!(policy(&["-Wno-extra", "-Wextra"]).enabled("sign-compare"));
    assert!(policy(&["-Wsign-compare", "-Wno-extra"]).enabled("sign-compare"));
    assert!(policy(&["-Wno-extra", "-Wsign-compare"]).enabled("sign-compare"));
    assert!(policy(&["-Wunused-parameter"]).enabled("unused-parameter"));
    assert!(!policy(&["-Wall", "-Wextra", "-Wno-unused-parameter"]).enabled("unused-parameter"));
    assert!(!policy(&["-Wno-unused-parameter", "-Wall", "-Wextra"]).enabled("unused-parameter"));
    let conversion = policy(&["-Wconversion"]);
    assert!(conversion.enabled("conversion"));
    assert!(conversion.enabled("float-conversion"));
    assert!(conversion.enabled("sign-conversion"));
    assert!(!policy(&["-Wconversion", "-Wno-sign-conversion"]).enabled("sign-conversion"));
    assert!(!policy(&["-Wno-sign-conversion", "-Wconversion"]).enabled("sign-conversion"));
    let leaf = policy(&["-Wno-conversion", "-Wsign-conversion"]);
    assert!(leaf.enabled("sign-conversion"));
    assert!(!leaf.enabled("conversion"));
    assert!(!leaf.enabled("float-conversion"));
    assert!(policy(&["-Wsign-conversion", "-Wno-conversion"]).enabled("sign-conversion"));
    assert!(!policy(&["-Wconversion", "-Wno-float-conversion"]).enabled("float-conversion"));
    assert!(policy(&["-Wconversion", "-Wno-float-conversion"]).enabled("sign-conversion"));
    assert!(policy(&["-Wextra", "-Wno-extra", "-Wextra"]).enabled("sign-compare"));
    assert!(!policy(&["-Wextra", "-Wno-extra"]).enabled("sign-compare"));
}

#[test]
fn c_umbrella_severity_promotion_matches_gcc() {
    let report = |group| ReportedDiagnostic::warning(
        Diagnostic::semantic(Span { lo: 0, hi: 1 }, "example"), group);
    let policy = |flags: &[&str]| {
        let mut policy = WarningPolicy::default();
        for flag in flags { policy.apply_flag(flag).unwrap(); }
        policy
    };
    assert_eq!(policy(&["-Wall", "-Werror"]).resolve(&report("sign-compare")), None);
    assert_eq!(policy(&["-Wall", "-Werror"]).resolve(&report("unused-parameter")), None);
    assert_eq!(policy(&["-Wextra", "-Werror"]).resolve(&report("sign-compare")),
        Some(DiagnosticSeverity::Error));
    assert_eq!(policy(&["-Wextra", "-Werror"]).resolve(&report("unused-parameter")), None);
    assert_eq!(policy(&["-Wall", "-Wextra", "-Werror"]).resolve(&report("unused-parameter")),
        Some(DiagnosticSeverity::Error));
    assert_eq!(policy(&["-Werror=unused-parameter"]).resolve(&report("unused-parameter")),
        Some(DiagnosticSeverity::Error));
    assert_eq!(policy(&["-Wextra", "-Werror=unused-parameter"])
        .resolve(&report("sign-compare")), Some(DiagnosticSeverity::Warning));
    let conversion_error = policy(&["-Werror=conversion"]);
    for group in ["conversion", "float-conversion", "sign-conversion"] {
        assert_eq!(conversion_error.resolve(&report(group)), Some(DiagnosticSeverity::Error),
            "{group}");
    }
    assert_eq!(policy(&["-Wconversion", "-Werror=conversion", "-Wno-error=sign-conversion"])
        .resolve(&report("sign-conversion")), Some(DiagnosticSeverity::Warning));
    assert_eq!(policy(&["-Wconversion", "-Werror=conversion", "-Wno-error=sign-conversion"])
        .resolve(&report("float-conversion")), Some(DiagnosticSeverity::Error));
    assert_eq!(policy(&["-Wconversion", "-Wno-error=sign-conversion", "-Werror=conversion"])
        .resolve(&report("sign-conversion")), Some(DiagnosticSeverity::Error));
    assert_eq!(policy(&["-Werror=conversion", "-Wno-error=conversion"])
        .resolve(&report("sign-conversion")), Some(DiagnosticSeverity::Error));
    assert_eq!(policy(&["-Werror=conversion", "-Wno-error=conversion"])
        .resolve(&report("conversion")), Some(DiagnosticSeverity::Warning));
    assert_eq!(policy(&["-Wconversion", "-Werror", "-Wno-error=sign-conversion"])
        .resolve(&report("sign-conversion")), Some(DiagnosticSeverity::Warning));
    assert_eq!(policy(&["-Wconversion", "-Werror", "-Wno-error=sign-conversion"])
        .resolve(&report("float-conversion")), Some(DiagnosticSeverity::Error));
    assert_eq!(policy(&["-Werror=unused", "-Wextra"])
        .resolve(&report("unused-parameter")), Some(DiagnosticSeverity::Error));
    assert_eq!(policy(&["-Werror=unused", "-Wextra"])
        .resolve(&report("unused-variable")), Some(DiagnosticSeverity::Error));
    assert_eq!(policy(&["-Werror=unused", "-Wextra"])
        .resolve(&report("sign-compare")), Some(DiagnosticSeverity::Warning));
}

#[test]
fn global_warning_suppression_overrides_groups_and_promotion() {
    for flags in [
        ["-w", "-Wall", "-Werror=shadow"],
        ["-Wall", "-Werror=shadow", "-w"],
    ] {
        let mut policy = WarningPolicy::default();
        for flag in flags { policy.apply_flag(flag).unwrap(); }
        assert!(!policy.any_enabled());
        let diagnostic = Diagnostic::semantic(Span { lo: 0, hi: 1 }, "example");
        for group in WarningPolicy::GROUPS {
            assert!(!policy.enabled(group), "{group}");
            assert_eq!(policy.resolve(&ReportedDiagnostic::warning(diagnostic.clone(), group)), None);
        }
        assert_eq!(policy.resolve(&ReportedDiagnostic::error(diagnostic)), Some(DiagnosticSeverity::Error));
    }
}

#[test]
fn any_enabled_reflects_effective_groups_not_raw_flags() {
    let mut policy = WarningPolicy::default();
    assert!(!policy.any_enabled());
    policy.apply_flag("-Wall").unwrap();
    assert!(policy.any_enabled());
    for flag in ["-Wno-unused-variable", "-Wno-unused-but-set-variable", "-Wno-sign-compare", "-Wno-return-type"] {
        policy.apply_flag(flag).unwrap();
    }
    assert!(!policy.any_enabled());
    policy.apply_flag("-Wconversion").unwrap();
    assert!(policy.any_enabled());
}

#[test]
fn everything_level_enables_all_implemented_groups_and_respects_order() {
    let mut policy = WarningPolicy::default();
    assert!(!policy.any_enabled());
    policy.apply_flag("-Weverything").unwrap();
    for group in WarningPolicy::GROUPS {
        assert!(policy.enabled(group), "{group}");
    }
    policy.apply_flag("-Wno-shadow").unwrap();
    assert!(!policy.enabled("shadow"));
    assert!(policy.enabled("conversion"));
    policy.apply_flag("-Wno-everything").unwrap();
    assert!(!policy.any_enabled());
    policy.apply_flag("-Wall").unwrap();
    // Explicit -Wno-everything is a later per-group override.
    assert!(!policy.any_enabled());
    policy.apply_flag("-Wunused-variable").unwrap();
    assert!(policy.enabled("unused-variable"));
    policy.apply_flag("-Weverything").unwrap();
    assert!(policy.any_enabled());
    policy.apply_flag("-w").unwrap();
    assert!(!policy.any_enabled());
}

#[test]
fn unimplemented_pedantic_level_is_not_silently_accepted() {
    assert!(WarningPolicy::default().apply_flag("-Wpedantic").is_err());
}

#[test]
fn return_type_warning_uses_normal_group_policy() {
    // The compiler driver's CFG lowering produces this report after reachability.
    let report = ReportedDiagnostic::warning(
        Diagnostic::semantic(Span { lo: 1, hi: 2 }, "control reaches end of non-void function"),
        "return-type",
    );
    let mut policy = WarningPolicy::default();
    assert_eq!(policy.resolve(&report), None);
    policy.apply_flag("-Wall").unwrap();
    assert_eq!(policy.resolve(&report), Some(DiagnosticSeverity::Warning));
    policy.apply_flag("-Werror=return-type").unwrap();
    assert_eq!(policy.resolve(&report), Some(DiagnosticSeverity::Error));
    policy.apply_flag("-Wno-error=return-type").unwrap();
    assert_eq!(policy.resolve(&report), Some(DiagnosticSeverity::Warning));
    policy.apply_flag("-Wno-return-type").unwrap();
    assert_eq!(policy.resolve(&report), None);
}

#[test]
fn implicit_int_group_is_known_opt_in_and_promotable() {
    // bingordo/compiler#10663: -Wimplicit-int diagnoses legacy declarations
    // whose omitted type specifier the GNU dialect defaulted to int.
    let mut policy = WarningPolicy::default();
    assert!(WarningPolicy::known_group("implicit-int"));
    assert!(!policy.enabled("implicit-int"));
    assert!(policy.apply_flag("-Wimplicit-int").is_ok());
    assert!(policy.enabled("implicit-int"));
    let report = ReportedDiagnostic::warning(
        Diagnostic::semantic(Span { lo: 0, hi: 1 }, "return type defaults to 'int'"),
        "implicit-int");
    assert_eq!(policy.resolve(&report), Some(DiagnosticSeverity::Warning));
    let mut promoted = WarningPolicy::default();
    promoted.apply_flag("-Werror=implicit-int").unwrap();
    assert_eq!(promoted.resolve(&report), Some(DiagnosticSeverity::Error));
    assert!(WarningPolicy::default().apply_flag("-Wno-implicit-int").is_ok());
}
