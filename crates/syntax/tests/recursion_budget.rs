//! Hostile nesting must produce a diagnostic rather than a stack overflow.
use mini_c_syntax::{parser::Parser, stream::ItemSource};

#[test]
fn deeply_nested_parentheses_report_a_recursion_limit() {
    let source = format!("int value = {}1{};",
        "(".repeat(300), ")".repeat(300));
    let mut parser = Parser::new(&source);
    let error = parser.next_item().unwrap_err();
    assert!(error.message.contains("recursion limit"), "{error:?}");
}

#[test]
fn deeply_nested_statements_report_a_recursion_limit() {
    let mut source = String::from("int f(void) {");
    source.push_str(&"if (1) {".repeat(300));
    source.push_str("return 0;");
    source.push_str(&"}".repeat(300));
    source.push('}');
    let mut parser = Parser::new(&source);
    let error = parser.next_item().unwrap_err();
    assert!(error.message.contains("recursion limit"), "{error:?}");
}
