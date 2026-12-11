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

fn assert_expression_recursion_limit(expression: String) {
    let source = format!("int f(void) {{ int x; return {expression}; }}");
    let error = Parser::new(&source).next_item().unwrap_err();
    assert!(error.message.contains("recursion limit"), "{error:?}");
}

#[test]
fn long_assignment_chain_reports_recursion_limit() {
    assert_expression_recursion_limit(format!("{}1", "x=".repeat(1000)));
}

#[test]
fn long_conditional_chain_reports_recursion_limit() {
    assert_expression_recursion_limit(format!("{}1", "1?1:".repeat(1000)));
}

#[test]
fn long_unary_chain_reports_recursion_limit() {
    assert_expression_recursion_limit(format!("{}1", "!".repeat(1000)));
}

#[test]
fn long_cast_chain_reports_recursion_limit() {
    assert_expression_recursion_limit(format!("{}1", "(int)".repeat(1000)));
}

#[test]
fn ordinary_grouping_and_associativity_still_parse() {
    let source = format!("int f(void) {{ int x; int y; x=y=1; return {}x?y:0{}; }}",
        "(".repeat(20), ")".repeat(20));
    assert!(Parser::new(&source).next_item().unwrap().is_some());
}

#[test]
fn nested_control_flow_reports_recursion_limit() {
    for (prefix, suffix) in [("while (1) ", ""), ("for (;;) ", ""), ("{", "}"), ("do ", " while (0);")] {
        let source = format!("int f(void) {{ {}return 0;{} }}", prefix.repeat(300), suffix.repeat(300));
        let error = Parser::new(&source).next_item().unwrap_err();
        assert!(error.message.contains("recursion limit"), "{error:?}");
    }
}

#[test]
fn moderate_statement_nesting_is_accepted() {
    let source = format!("int f(void) {{ {}return 0;{} }}", "if (1) {".repeat(10), "}".repeat(10));
    assert!(Parser::new(&source).next_item().unwrap().is_some());
}
