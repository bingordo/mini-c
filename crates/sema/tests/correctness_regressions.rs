//! Regression coverage for qualifier preservation, temporary aggregate
//! members, immediate floating casts and semantic recursion bounds.
use mini_c_sema::{CheckedItem, Checker, Target};
use mini_c_syntax::{parser::Parser, stream::ItemSource};

fn check(source: &str) -> Result<Vec<CheckedItem>, String> {
    let mut parser = Parser::new(source);
    let mut checker = Checker::new(Target::default()).map_err(|e| e.message)?;
    let mut items = Vec::new();
    while let Some(item) = parser.next_item().map_err(|e| e.message)? {
        items.push(checker.check_item(item).map_err(|e| e.message)?);
    }
    checker.finish_translation_unit().map_err(|e| e.message)?;
    Ok(items)
}

#[test]
fn conditional_pointer_preserves_atomic_pointee() {
    check(concat!(
        "_Atomic int *a; int *b; ",
        "int f(int choose) { _Atomic int *p = choose ? a : b; return p != 0; }"
    )).unwrap();
}

#[test]
fn aggregate_temporary_members_are_addressable_values() {
    check(concat!(
        "struct S { int x; struct { int y; } nested; }; ",
        "struct S make(void); ",
        "int f(int choose, struct S a, struct S b) { ",
        "  return (choose ? a : b).x + (0, make()).nested.y; }"
    )).unwrap();
}

#[test]
fn immediate_float_casts_are_integer_constant_expressions() {
    check("enum E { A = (int)1.5, B = (unsigned)3.9 }; int array[(int)2.5];").unwrap();
}

#[test]
fn long_left_associative_expressions_hit_a_diagnostic_not_a_stack_overflow() {
    let mut expression = String::from("1");
    for _ in 0..1200 { expression.push_str("+1"); }
    let error = check(&format!("int value = {expression};")).unwrap_err();
    assert!(error.contains("recursion limit"), "{error}");
}

#[test]
fn medium_left_associative_expression_is_checked_without_stack_overflow() {
    let mut expression = String::from("1");
    for _ in 0..255 { expression.push_str("+1"); }
    check(&format!("int f(void) {{ return {expression}; }}")).unwrap();
}
