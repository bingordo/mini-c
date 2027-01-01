//! Regression coverage for qualifier preservation, temporary aggregate
//! members, immediate floating casts, qualified void-pointer null constants
//! and semantic recursion bounds.
use mini_c_sema::{CheckedExprKind, CheckedItem, CheckedStmt, Checker, CType, Target};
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
fn qualified_void_pointer_zero_is_not_a_null_pointer_constant() {
    // C99 6.3.2.3p3: (void *)0 is a null pointer constant; pointers to
    // qualified void are ordinary void pointers and obey pointee rules.
    check(concat!(
        "int (*function_pointer)(int) = (void *)0; ",
        "void (*top_qualified)(void) = (void * const)0; ",
        "int *identity(int b, int *p) { return b ? (void *)0 : p; } ",
        "int write_positive(int b, int *p) { *(b ? (void *)0 : p) = 7; return 1; }"
    )).unwrap();

    let items = check(concat!(
        "const void *qualified_void(int b, int *p) { ",
        "  return b ? (const void *)0 : p; } ",
        "volatile void *volatile_void(int b, int *p) { ",
        "  return b ? (volatile void *)0 : p; }"
    )).unwrap();
    for (index, is_const, is_volatile) in [(0usize, true, false), (1, false, true)] {
        let CheckedItem::Function(function) = &items[index] else {
            panic!("expected function at item {index}");
        };
        let CheckedStmt::Block(statements) = &function.body else {
            panic!("expected function body");
        };
        let CheckedStmt::Return(Some(returned)) = &statements[0] else {
            panic!("expected return expression");
        };
        let mut expression = returned;
        while let CheckedExprKind::Convert(inner) = &expression.kind {
            expression = inner.as_ref();
        }
        assert!(matches!(expression.kind, CheckedExprKind::Conditional(..)),
            "item {index}: {:?}", expression.kind);
        let CType::Pointer(pointee) = &expression.ty else {
            panic!("conditional result must remain a pointer at item {index}");
        };
        assert_eq!(pointee.unqualified(), &CType::Void, "item {index}");
        assert_eq!(pointee.is_const(), is_const, "item {index}");
        assert_eq!(pointee.is_volatile(), is_volatile, "item {index}");
    }

    for (source, expected) in [
        ("void (*p)(void) = (const void *)0;", "incompatible assignment"),
        ("void (*p)(void) = (volatile void *)0;", "incompatible assignment"),
        ("void (*p)(void) = (const volatile void *)0;", "incompatible assignment"),
        ("void (*p)(void) = (const void * const)0;", "incompatible assignment"),
        ("int *p = (const void *)0;", "incompatible assignment"),
        ("int *p = (volatile void *)0;", "incompatible assignment"),
        ("void *p = (const void *)0;", "incompatible assignment"),
        ("int *f(int b, int *p) { return b ? (const void *)0 : p; }",
         "incompatible assignment"),
        ("int *f(int b, int *p) { return b ? (volatile void *)0 : p; }",
         "incompatible assignment"),
        ("int f(int b, int *p) { *(b ? (const void *)0 : p) = 7; return 1; }",
         "cannot dereference void pointer"),
        ("int f(int b, int *p) { *(b ? (volatile void *)0 : p) = 7; return 1; }",
         "cannot dereference void pointer"),
        ("int f(int b, int (*fn)(int)) { return (b ? (const void *)0 : fn) != 0; }",
         "conditional operands require compatible types"),
        ("int f(void) { void *v = (void *)0; int (*p)(int) = v; return p == 0; }",
         "incompatible assignment"),
        ("int f(void) { int (*p)(int) = (void *)1; return p == 0; }",
         "incompatible assignment"),
    ] {
        let error = check(source).expect_err(source);
        assert!(error.contains(expected), "{source}: {error}");
    }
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
