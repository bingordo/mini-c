use mini_c_syntax::{ast::SymbolVisibility, parser::Parser, stream::ItemSource};
use mini_c_sema::{Checker, CheckedItem, Target};

#[test]
fn symbol_attributes_follow_declarators_and_redeclarations() {
    let mut parser = Parser::new("__attribute__((weak)) int first, second; int third __attribute__((visibility(\"hidden\"))); int fourth; int f(void) __attribute__((compiler_comdat)); int f(void) { return 1; }");
    let mut checker = Checker::new(Target::default()).unwrap();
    while let Some(item) = parser.next_item().unwrap() {
        let item = checker.check_item(item).unwrap();
        if let CheckedItem::Function(f) = item { assert!(f.symbol_attributes.comdat); }
    }
    assert!(checker.symbol_attributes("first").weak);
    assert!(checker.symbol_attributes("second").weak);
    assert_eq!(checker.symbol_attributes("third").visibility, Some(SymbolVisibility::Hidden));
    assert!(!checker.symbol_attributes("fourth").weak);
}

#[test]
fn reject_invalid_symbol_attributes() {
    for source in [
        "typedef int T __attribute__((weak));",
        "int x __attribute__((compiler_comdat));",
        "int x __attribute__((visibility(\"default\"))); int x __attribute__((visibility(\"hidden\")));",
        "int f(void) { int x __attribute__((weak)); return 0; }",
    ] {
        let mut parser = Parser::new(source);
        let mut checker = Checker::new(Target::default()).unwrap();
        let result = loop {
            match parser.next_item() {
                Err(_) => break false,
                Ok(None) => break true,
                Ok(Some(item)) => if checker.check_item(item).is_err() { break false; }
            }
        };
        assert!(!result, "{source}");
    }
}

#[test]
fn noreturn_metadata_merges_and_only_applies_to_resolved_direct_designators() {
    use mini_c_sema::{CheckedExprKind, CheckedStmt};

    let mut parser = Parser::new(concat!(
        "extern void fatal(void);",
        "extern _Noreturn void fatal(void);",
        "extern void fatal(void);",
        "extern void ordinary(void);",
        "void f(void) { fatal(); ordinary(); }",
        "void g(void (*fatal)(void)) { fatal(); }",
        "void (*pointer)(void);",
        "void h(void) { pointer(); }",
        "void doomed(void) __attribute__((__noreturn__));",
        "void doomed(void) { for (;;) {} }",
        "_Noreturn void first(void), second(void);",
        "void plain(void), last(void) __attribute__((noreturn));",
    ));
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut functions = Vec::new();
    while let Some(item) = parser.next_item().unwrap() {
        if let CheckedItem::Function(f) = checker.check_item(item).unwrap() {
            functions.push(f);
        }
    }
    let direct_calls = |name: &str| {
        let function = functions.iter().find(|f| f.name == name).unwrap();
        let CheckedStmt::Block(stmts) = &function.body else { panic!("expected block") };
        stmts.iter().map(|stmt| {
            let CheckedStmt::Expr(Some(expr)) = stmt else { panic!("expected call statement") };
            let CheckedExprKind::Call(callee, _) = &expr.kind else { panic!("expected call") };
            checker.direct_callee_noreturn(callee)
        }).collect::<Vec<_>>()
    };
    assert_eq!(direct_calls("f"), vec![true, false]);
    assert_eq!(direct_calls("g"), vec![false]);
    assert_eq!(direct_calls("h"), vec![false]);
    assert!(functions.iter().find(|f| f.name == "doomed").unwrap().symbol_attributes.noreturn);
    for name in ["fatal", "doomed", "first", "second", "last"] {
        assert!(checker.symbol_attributes(name).noreturn, "{name}");
    }
    for name in ["ordinary", "plain", "pointer"] {
        assert!(!checker.symbol_attributes(name).noreturn, "{name}");
    }
}

#[test]
fn noreturn_rejects_object_typedef_alias() {
    let mut parser = Parser::new("typedef int T; _Noreturn T object;");
    let mut checker = Checker::new(Target::default()).unwrap();
    checker.check_item(parser.next_item().unwrap().unwrap()).unwrap();
    assert!(checker.check_item(parser.next_item().unwrap().unwrap()).is_err());
}
