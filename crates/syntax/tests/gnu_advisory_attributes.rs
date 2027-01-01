//! Whitelisted, semantically conservative GNU declarator annotations.
//! Unsupported ABI-affecting attributes must never be silently skipped.
use mini_c_syntax::{
    ast::{Stmt, Type},
    diag::DiagnosticCode,
    parser::{GnuExtensions, Parser},
    stream::{ExternalItem, ItemSource},
};

#[test]
fn glibc_memcpy_and_bcmp_declaration_attributes_parse_without_rewrites() {
    let source = r#"
        typedef long unsigned int size_t;
        extern void *memcpy(void *__restrict __dest,
            const void *__restrict __src, size_t __n)
            __attribute__ ((__nothrow__ , __leaf__))
            __attribute__ ((__nonnull__ (1, 2)));
        extern int bcmp(const void *__s1, const void *__s2, size_t __n)
            __attribute__ ((__nothrow__ , __leaf__))
            __attribute__ ((__pure__))
            __attribute__ ((__nonnull__ (1, 2)));
    "#;
    let mut parser = Parser::new(source);
    assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Typedef(_))));
    let Some(ExternalItem::Declaration(copy)) = parser.next_item().unwrap() else {
        panic!("memcpy declaration missing");
    };
    assert_eq!(copy.name, "memcpy");
    let Type::Function { result, params } = copy.ty else { panic!("expected function"); };
    assert_eq!(*result, Type::Pointer(Box::new(Type::Void)));
    assert_eq!(params.len(), 3);
    let Some(ExternalItem::Declaration(compare)) = parser.next_item().unwrap() else {
        panic!("bcmp declaration missing");
    };
    assert_eq!(compare.name, "bcmp");
    assert!(parser.next_item().unwrap().is_none());
}

#[test]
fn harmless_optimization_hints_do_not_change_c_function_signature() {
    let mut parser = Parser::new(
        "int f(int x) __attribute__((__pure__, __leaf__)) __attribute__((__nothrow__));"
    );
    let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap() else {
        panic!("function declaration expected");
    };
    assert_eq!(decl.ty, Type::Function {
        result: Box::new(Type::Int),
        params: vec![Type::Int],
    });
    assert!(parser.next_item().unwrap().is_none());
}

#[test]
fn empty_gnu_attribute_slots_are_accepted_noops() {
    for source in [
        "int f(void) __attribute__(());",
        "int f(void) __attribute__(( ));",
        "int f(void) __attribute__((,));",
        "int f(void) __attribute__((,,));",
        "int f(void) __attribute__((, pure,));",
        "int f(void) __attribute__((pure,,));",
        "int f(void) __attribute__((, __nothrow__, , __leaf__,));",
        "extern int x __attribute__(());",
        "__attribute__(()) int f(void);",
        "__attribute__((, pure,)) int f(void);",
        "typedef int T __attribute__(());",
    ] {
        let mut parser = Parser::new(source);
        assert!(parser.next_item().is_ok(),
            "empty GNU attribute slot rejected: {source}");
        while parser.next_item().unwrap().is_some() {}
    }
    let mut parser = Parser::new(
        "extern void fatal(void) __attribute__((, __noreturn__, ,));"
    );
    let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap() else {
        panic!("declaration expected");
    };
    assert!(decl.symbol_attributes.noreturn);
    assert!(parser.next_item().unwrap().is_none());
    let mut parser = Parser::new(
        "extern int f(int x) __attribute__((, __pure__, ,));"
    );
    let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap() else {
        panic!("declaration expected");
    };
    assert_eq!(decl.ty, Type::Function {
        result: Box::new(Type::Int),
        params: vec![Type::Int],
    });
    assert!(parser.next_item().unwrap().is_none());

    assert!(Parser::new("int f(void) __attribute__(());")
        .with_gnu_extensions(GnuExtensions::Disabled)
        .next_item().is_err());
    for source in [
        "extern int f(void) __attribute__((, unknown_extension,));",
        "extern int f(int) __attribute__((, __nonnull__(0),));",
        "extern int f(int) __attribute__((, __nonnull__(1,,2)));",
        "extern int f(void) __attribute__((, 42));",
        "extern int f(void) __attribute__((, pure __leaf__));",
        "extern int f(void) __attribute__((, pure",
        "extern int f(void) __attribute__((, __noreturn__);",
    ] {
        assert!(Parser::new(source).next_item().is_err(),
            "invalid GNU attribute accepted: {source}");
    }
}

#[test]
fn reject_abi_affecting_or_semantically_unsafe_attributes() {
    for attribute in [
        "__returns_twice__", "__packed__", "__aligned__(16)",
        "ms_abi", "sysv_abi", "__vector_size__(16)", "mode(QI)",
        "__section__(\".fast\")", "unknown_extension",
    ] {
        let source = format!("extern int f(int x) __attribute__(({attribute}));");
        let error = Parser::new(&source).next_item().unwrap_err();
        assert_eq!(error.code, DiagnosticCode::SyntaxInvalidDeclaration,
            "attribute {attribute}: {error:?}");
        assert!(error.message.contains("unsupported GNU attribute")
                || (attribute == "mode(QI)" &&
                    error.message.contains("unsupported GNU integer mode")),
            "attribute {attribute}: {error:?}");
    }
}

#[test]
fn reject_malformed_or_misplaced_advisory_annotations() {
    for source in [
        "extern int f(int) __attribute__((__nonnull__(0)));",
        "extern int f(int) __attribute__((__nonnull__(abc)));",
        "extern int f(int) __attribute__((__nonnull__(1,,2)));",
        "extern int f(int) __attribute__((__nothrow__(1)));",
        "extern int f(int) __attribute__((__nothrow__ __leaf__));",
        "extern int f(int) __attribute__((__nothrow__);",
        "int x __attribute__((__pure__));",
    ] {
        assert!(Parser::new(source).next_item().is_err(), "{source}");
    }
}

#[test]
fn glibc_access_annotations_parse_without_erasing_pointer_types() {
    let source = r#"
        typedef long unsigned int size_t;
        extern size_t strxfrm(char *__restrict __dest,
            const char *__restrict __src, size_t __n)
            __attribute__((__nothrow__, __leaf__))
            __attribute__((__nonnull__(2)))
            __attribute__((__access__(__write_only__, 1, 3)));
        extern int inspect(const char *p, size_t n)
            __attribute__((__access__(__read_only__, 1, 2)));
        extern int no_access(void *p)
            __attribute__((__access__(__none__, 1)));
    "#;
    let mut parser = Parser::new(source);
    assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Typedef(_))));
    let Some(ExternalItem::Declaration(transform)) = parser.next_item().unwrap() else {
        panic!("strxfrm declaration missing");
    };
    assert_eq!(transform.name, "strxfrm");
    let Type::Function { params, .. } = transform.ty else { panic!("function expected"); };
    assert_eq!(params.len(), 3);
    let Some(ExternalItem::Declaration(inspect)) = parser.next_item().unwrap() else {
        panic!("inspect declaration missing");
    };
    assert_eq!(inspect.name, "inspect");
    let Some(ExternalItem::Declaration(no_access)) = parser.next_item().unwrap() else {
        panic!("no_access declaration missing");
    };
    assert_eq!(no_access.name, "no_access");
    assert!(parser.next_item().unwrap().is_none());
}

#[test]
fn malformed_access_attributes_remain_fail_closed() {
    for attribute in [
        "__access__", "__access__()", "__access__(bad, 1)",
        "__access__(__read_only__, 0)", "__access__(__write_only__, abc)",
        "__access__(__write_only__, 1, 0)",
        "__access__(__write_only__, 1, 2, 3)",
        "__access__(__read_only__, 1,)",
    ] {
        let source = format!(
            "extern int f(char *p, int n) __attribute__(({attribute}));"
        );
        let error = Parser::new(&source).next_item().unwrap_err();
        assert!(matches!(error.code,
            DiagnosticCode::SyntaxInvalidDeclaration | DiagnosticCode::SyntaxExpectedToken),
            "{attribute}: {error:?}");
    }
}

#[test]
fn only_exact_gnu_attribute_spelling_variants_are_recognized() {
    // Both forms are GNU-defined; arbitrary underscore variants are not.
    for name in ["pure", "__pure__", "access(read_only,1)",
                 "__access__(__read_only__,1)"] {
        let source = format!(
            "extern int f(const int *p) __attribute__(({name}));"
        );
        assert!(Parser::new(&source).next_item().is_ok(), "{source}");
    }

    for name in ["_pure", "pure_", "___pure___", "__pure_",
                 "_access(read_only,1)", "access(_read_only,1)",
                 "__access__(__read_only_,1)",
                 "access(read_only_,1)"] {
        let source = format!(
            "extern int f(const int *p) __attribute__(({name}));"
        );
        assert!(Parser::new(&source).next_item().is_err(), "{source}");
    }
}

#[test]
fn format_is_not_an_abi_extension_but_requires_consistent_indexes() {
    // A format annotation is an advisory diagnostic contract. On this fixed
    // signature, the nonzero first-to-check index must still be rejected.
    let src = "extern int f(int x) __attribute__((__format__(printf, 1, 2)));";
    let err = Parser::new(src).next_item().unwrap_err();
    assert_eq!(err.code, DiagnosticCode::SyntaxInvalidDeclaration);
    assert!(err.message.contains("format first-to-check"), "{err:?}");
}

#[test]
fn glibc_perror_cold_attribute_preserves_function_type() {
    for annotation in ["cold", "__cold__"] {
        let source = format!(
            "extern void perror(const char *__s) __attribute__(({annotation}));"
        );
        let mut parser = Parser::new(&source);
        let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap()
        else { panic!("expected glibc perror prototype") };
        assert_eq!(decl.name, "perror");
        assert!(matches!(decl.ty, Type::Function { .. }));
        assert!(parser.next_item().unwrap().is_none());
    }
    let mut parser = Parser::new(
        "extern int log_error(const char *fmt, ...) __attribute__((__cold__, __format__(__printf__, 1, 2)));"
    );
    let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap()
    else { panic!("expected variadic function prototype") };
    assert!(matches!(decl.ty, Type::VariadicFunction { params, .. } if params.len() == 1));
}

#[test]
fn malformed_or_misplaced_gnu_cold_remains_rejected() {
    for src in [
        "extern void perror(const char *) __attribute__((__cold__(1)));",
        "extern void perror(const char *) __attribute__((cold()));",
        "extern void perror(const char *) __attribute__((_cold));",
        "extern void perror(const char *) __attribute__((cold_));",
        "extern int flag __attribute__((__cold__));",
        "extern void perror(const char *) __attribute__((__cold__, __ms_abi__));",
    ] {
        assert!(Parser::new(src).next_item().is_err(), "{src}");
    }
}

/// bingordo/compiler#10623: GCC attaches a prefix attribute list to the
/// declaration that follows, so unchanged GCC and host headers place bare
/// advisory function attributes before the declarator they annotate. The
/// parser defers those entries until the declarator completes and accepts
/// them exactly when it is a function.
#[test]
fn prefix_advisory_attributes_attach_to_the_completed_function_declarator() {
    // The glibc __USE_EXTERN_INLINES shape: the attribute list sits between
    // the return type and the declarator of an extern-inline definition.
    let source = r#"
        extern __inline int
        __attribute__ ((__nothrow__ , __leaf__)) atoi (const char *__nptr)
        {
            return (int)__nptr;
        }
    "#;
    let mut parser = Parser::new(source);
    let Some(ExternalItem::Function(function)) = parser.next_item().unwrap() else {
        panic!("extern-inline definition missing");
    };
    assert_eq!(function.name, "atoi");
    assert!(parser.next_item().unwrap().is_none());

    // Every prefix position around the declaration specifiers attaches the
    // same way, with either GNU spelling of each attribute.
    for source in [
        "__attribute__((nothrow)) int f(void);",
        "__attribute__((__nothrow__)) extern int f(void);",
        "extern __attribute__((leaf)) int f(void);",
        "int __attribute__((__leaf__)) f(void);",
        "static __attribute__((pure, __const__)) int f(void);",
        "__attribute__((cold)) __attribute__((warn_unused_result)) int f(void);",
        "__attribute__((unused, deprecated, returns_nonnull)) int f(void);",
        "__attribute__((noclone, __artificial__)) int f(void);",
        "__attribute__((__noclone__)) int f(void) { return 0; }",
    ] {
        let mut parser = Parser::new(source);
        assert!(parser.next_item().is_ok(), "{source}");
        assert!(parser.next_item().unwrap().is_none(), "{source}");
    }
}

#[test]
fn prefix_advisory_attributes_on_non_function_declarators_stay_rejected() {
    // Placement validity is decided by the completed declarator, and the
    // diagnostic keeps the message and attribute span the prefix position
    // used to raise before deferral existed.
    for source in [
        "__attribute__((nothrow)) int x;",
        "int __attribute__((__leaf__)) x;",
        "__attribute__((pure)) struct S { int x; };",
        "__attribute__((noclone)) int x, y;",
        "__attribute__((artificial)) typedef int F(void);",
        "__attribute__((nothrow))",
    ] {
        let error = Parser::new(source).next_item().unwrap_err();
        assert_eq!(error.code, DiagnosticCode::SyntaxInvalidDeclaration, "{source}");
        assert!(error.message.contains("GNU function attribute requires a function declarator"),
            "{source}: {error:?}");
    }

    // A comma group checks every declarator: the function declarator is
    // delivered, then the object declarator fails with the same diagnostic.
    let mut parser = Parser::new("__attribute__((nothrow)) int f(void), x;");
    assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Declaration(_))));
    let error = parser.next_item().unwrap_err();
    assert!(error.message.contains("GNU function attribute requires a function declarator"),
        "{error:?}");

    // A typedef-name base leaves no checked metadata behind, so it stays
    // fail-closed even when the typedef names a function type.
    let mut parser = Parser::new("typedef int F(void); __attribute__((nothrow)) F f;");
    assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Typedef(_))));
    let error = parser.next_item().unwrap_err();
    assert!(error.message.contains("GNU function attribute requires a function declarator"),
        "{error:?}");
}

#[test]
fn prefix_argument_bearing_attributes_remain_fail_closed() {
    // Operand validation needs the function signature, which a prefix
    // position cannot know yet, so these keep their immediate diagnostics.
    for source in [
        "__attribute__((nonnull(1))) int f(char *p);",
        "__attribute__((format(printf, 1, 2))) int f(const char *fmt, ...);",
        "__attribute__((alloc_size(1))) void *f(int n);",
        "__attribute__((access(read_only, 1))) int f(const char *p);",
        "__attribute__((malloc)) void *f(void);",
        "__attribute__((unused(1))) int f(void);",
        "__attribute__((noclone(1))) int f(void);",
        "__attribute__((artificial(1))) int f(void);",
    ] {
        assert!(Parser::new(source).next_item().is_err(), "{source}");
    }
}

#[test]
fn noclone_and_artificial_follow_the_advisory_attribute_rules() {
    // Postfix function position accepts both spellings and ignores them.
    for name in ["noclone", "__noclone__", "artificial", "__artificial__"] {
        let source = format!("extern int f(int x) __attribute__(({name}));");
        let mut parser = Parser::new(&source);
        let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap() else {
            panic!("function declaration expected for {name}");
        };
        assert!(matches!(decl.ty, Type::Function { .. }));
        assert!(parser.next_item().unwrap().is_none());
    }

    // Objects, arguments and non-GNU spellings stay fail-closed.
    for source in [
        "extern int f(int x) __attribute__((noclone(1)));",
        "extern int f(int x) __attribute__((artificial(1)));",
        "int x __attribute__((noclone));",
        "int x __attribute__((__artificial__));",
        "extern int f(int x) __attribute__((_noclone));",
        "extern int f(int x) __attribute__((noclone_));",
        "extern int f(int x) __attribute__((___artificial___));",
        "extern int f(int x) __attribute__((__artificial_));",
    ] {
        assert!(Parser::new(source).next_item().is_err(), "{source}");
    }
}

#[test]
fn unused_attribute_is_preserved_on_objects_and_parameters() {
    for source in [
        "static int x __attribute__((unused));",
        "static int __attribute__((unused)) x;",
        "__attribute__((unused)) static int x;",
        "int x __attribute__((__unused__));",
        "int f(void) __attribute__((unused));",
    ] {
        let Some(ExternalItem::Declaration(decl)) = Parser::new(source).next_item().unwrap() else {
            panic!("declaration expected for {source}");
        };
        assert!(decl.symbol_attributes.unused, "{source}");
    }
    let Some(ExternalItem::Typedef(typedef_decl)) =
        Parser::new("typedef int T __attribute__((unused));").next_item().unwrap()
    else {
        panic!("typedef expected");
    };
    assert!(typedef_decl.symbol_attributes.unused);
    let source = r#"
        int f(int p __attribute__((unused)),
              int __attribute__((unused)) q,
              __attribute__((unused)) int r) {
            int a __attribute__((unused));
            int __attribute__((unused)) b;
            __attribute__((unused)) int c;
            int d __attribute__((unused)), plain;
            return p + q + r + a + b + c + d + plain;
        }
    "#;
    let Some(ExternalItem::Function(function)) = Parser::new(source).next_item().unwrap() else {
        panic!("function expected");
    };
    assert_eq!(function.params.len(), 3);
    assert!(function.params.iter().all(|param| param.symbol_attributes.unused));
    let Stmt::Block(stmts) = function.body else { panic!("block expected") };
    let declaration_attributes = |index: usize| {
        let Stmt::Decl(decl) = &stmts[index] else { panic!("declaration expected at {index}") };
        decl.symbol_attributes.unused
    };
    for index in 0..3 {
        assert!(declaration_attributes(index), "local ignored attribute at {index}");
    }
    assert!(declaration_attributes(3), "attributed declarator in comma group");
    assert!(!declaration_attributes(4), "plain declarator in comma group");

    for source in [
        "int f(void) { int y __attribute__((pure)); return 1; }",
        "int f(void) { int __attribute__((pure)) y; return 1; }",
        "int f(int p __attribute__((pure))) { return p; }",
        "int f(void) { int y __attribute__((noreturn)); return 1; }",
        "int f(void) { int y __attribute__((weak)); return 1; }",
        "int f(void) { int y __attribute__((unused(1))); return 1; }",
        "int f(void) { int y __attribute__((unknown_extension)); return 1; }",
    ] {
        assert!(Parser::new(source).next_item().is_err(), "invalid local attribute: {source}");
    }
    assert!(Parser::new("int f(void) { int y __attribute__((unused)); return 1; }")
        .with_gnu_extensions(GnuExtensions::Disabled)
        .next_item().is_err(), "strict mode must reject GNU attribute");
}
