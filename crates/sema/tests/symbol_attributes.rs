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
