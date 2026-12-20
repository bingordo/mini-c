use mini_c_syntax::{ast::Type, parser::Parser, stream::{ExternalItem, ItemSource}};

#[test]
fn printf_variadic_prototype_is_not_fixed_arity() {
    let source = "extern int printf(const char *restrict fmt, ...);";
    let Some(ExternalItem::Declaration(decl)) = Parser::new(source).next_item().unwrap()
    else { panic!("expected prototype"); };
    let Type::VariadicFunction { result, params } = decl.ty
    else { panic!("ellipsis must be retained in the function type"); };
    assert_eq!(*result, Type::Int);
    assert_eq!(params.len(), 1);
    assert_ne!(Type::VariadicFunction { result: Box::new(Type::Int), params: vec![Type::Int] },
               Type::Function { result: Box::new(Type::Int), params: vec![Type::Int] });
}

#[test]
fn function_pointer_variadic_type_retains_ellipsis() {
    let source = "int (*fp)(const char *, ...);";
    let Some(ExternalItem::Declaration(decl)) = Parser::new(source).next_item().unwrap()
    else { panic!("expected pointer declaration"); };
    assert!(matches!(decl.ty, Type::Pointer(inner)
        if matches!(*inner, Type::VariadicFunction { .. })));
}

#[test]
fn variadic_function_definitions_retain_named_parameters() {
    let source = "int sum(int count, ...) { return count; }";
    let mut parser = Parser::new(source);
    let Some(ExternalItem::Function(function)) = parser.next_item().unwrap() else {
        panic!("expected variadic function definition");
    };
    assert!(function.variadic);
    assert!(!function.old_style);
    assert_eq!(function.name, "sum");
    assert_eq!(function.result, Type::Int);
    assert_eq!(function.params.len(), 1);
    assert_eq!(function.params[0].name, "count");
    assert_eq!(function.params[0].ty, Type::Int);
    assert!(parser.next_item().unwrap().is_none());
}

#[test]
fn ordinary_and_old_style_definitions_are_not_variadic() {
    let source = "int plain(int x) { return x; } int old(a) int a; { return a; }";
    let mut parser = Parser::new(source);
    let Some(ExternalItem::Function(plain)) = parser.next_item().unwrap() else {
        panic!("expected plain function definition");
    };
    assert!(!plain.variadic);
    assert!(!plain.old_style);
    let Some(ExternalItem::Function(old)) = parser.next_item().unwrap() else {
        panic!("expected old-style function definition");
    };
    assert!(!old.variadic);
    assert!(old.old_style);
    assert!(parser.next_item().unwrap().is_none());
}

#[test]
fn malformed_variadic_prototypes_are_rejected() {
    for source in [
        "int printf(...);",
        "int printf(int, ..., int);",
        "int printf(int, ... , ...);",
        "int printf(int, ... int);",
        "int printf(int,);",
    ] {
        assert!(Parser::new(source).next_item().is_err(), "{source}");
    }
}
