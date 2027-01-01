//! Regression coverage for bingordo/mini-c#455: named enum casts and
//! parenthesized atomic type-names must resolve through the same type-name
//! lookup as typedef spellings instead of rejecting valid C11 casts.
use mini_c_sema::{CheckedExprKind, CheckedItem, CheckedStmt, Checker, CType, IntRank, Target};
use mini_c_syntax::parser::Parser;
use mini_c_syntax::stream::ItemSource;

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

fn function(items: &[CheckedItem], index: usize) -> &mini_c_sema::CheckedFunction {
    let CheckedItem::Function(function) = &items[index] else {
        panic!("expected function at item {index}");
    };
    function
}

fn returned_expression(function: &mini_c_sema::CheckedFunction) -> &mini_c_sema::CheckedExpr {
    let CheckedStmt::Block(statements) = &function.body else {
        panic!("expected function body");
    };
    let CheckedStmt::Return(Some(expression)) = &statements[0] else {
        panic!("expected return expression");
    };
    expression
}

#[test]
fn enum_tag_cast_matches_typedef_and_preserves_underlying_type() {
    let items = check(concat!(
        "enum E { A = 0, B = 1 }; typedef enum E E;",
        "enum E via_tag(int i) { return (enum E)i; }",
        "enum E via_alias(int i) { return (E)i; }",
        "unsigned long bits_tag(int i) { return (enum E)i; }",
        "unsigned long bits_alias(int i) { return (E)i; }",
        "enum W { LO = -1099511627775LL, HI = 1099511627775LL };",
        "typedef enum W W;",
        "long long wide_tag(int i) { return (enum W)i; }",
        "long long wide_alias(int i) { return (W)i; }"
    ))
    .unwrap();

    let uint = CType::Integer { rank: IntRank::Int, unsigned: true };
    let tag = function(&items, 2);
    let alias = function(&items, 3);
    assert_eq!(tag.signature, alias.signature);
    assert_eq!(tag.signature, CType::Function {
        result: Box::new(uint.clone()),
        params: vec![CType::int()],
    });

    // The cast expression itself has the enum's unsigned underlying type,
    // not the signed type of the int operand.
    for index in [4usize, 5] {
        let expression = returned_expression(function(&items, index));
        assert_eq!(expression.ty, CType::Integer {
            rank: IntRank::Long, unsigned: true,
        });
        let CheckedExprKind::Convert(inner) = &expression.kind else {
            panic!("expected return conversion at item {index}");
        };
        assert_eq!(inner.ty, uint, "enum cast result type at item {index}");
    }

    let long = CType::Integer { rank: IntRank::Long, unsigned: false };
    let wide_tag = function(&items, 8);
    let wide_alias = function(&items, 9);
    assert_eq!(wide_tag.signature, wide_alias.signature);
    for index in [8usize, 9] {
        let expression = returned_expression(function(&items, index));
        let CheckedExprKind::Convert(inner) = &expression.kind else {
            panic!("expected return conversion at item {index}");
        };
        assert_eq!(inner.ty, long, "wide enum cast result type at item {index}");
    }
}

#[test]
fn parenthesized_atomic_cast_matches_qualifier_and_typedef_spellings() {
    let items = check(concat!(
        "typedef _Atomic int AI;",
        "typedef _Atomic long AL;",
        "int paren_int(int n) { return (_Atomic(int))n; }",
        "int spaced_int(int n) { return (_Atomic int)n; }",
        "int alias_int(int n) { return (AI)n; }",
        "long paren_long(int n) { return (_Atomic(long))n; }",
        "long alias_long(int n) { return (AL)n; }"
    ))
    .unwrap();

    let paren = function(&items, 2);
    let spaced = function(&items, 3);
    let alias = function(&items, 4);
    assert_eq!(paren.signature, alias.signature);
    assert_eq!(spaced.signature, alias.signature);
    assert_eq!(returned_expression(paren).ty, CType::int());

    let long = CType::Integer { rank: IntRank::Long, unsigned: false };
    let paren_long = function(&items, 5);
    let alias_long = function(&items, 6);
    assert_eq!(paren_long.signature, alias_long.signature);
    for index in [5usize, 6] {
        let expression = returned_expression(function(&items, index));
        assert_eq!(expression.ty, long, "atomic cast result type at item {index}");
        let CheckedExprKind::Convert(inner) = &expression.kind else {
            panic!("expected conversion at item {index}");
        };
        assert_eq!(inner.ty, CType::int(), "atomic cast operand at item {index}");
    }
}

#[test]
fn invalid_enum_and_record_cast_type_names_stay_rejected() {
    for (source, expected) in [
        ("int f(int i) { return (enum Missing)i; }", "unknown aggregate tag"),
        ("enum F; int f(int i) { return (enum F)i; }",
         "incomplete struct, union or enum tag"),
        ("enum F; typedef enum F F; int f(int i) { return (F)i; }",
         "incomplete struct, union or enum tag"),
        ("struct S { int x; }; int f(int i) { return (struct S)i; }",
         "unsupported cast type-name"),
        ("struct S; int f(int i) { return (struct S)i; }",
         "incomplete struct, union or enum tag"),
        ("int f(int i) { return (_Atomic(float))i; }", "C11 _Atomic"),
    ] {
        let error = check(source).expect_err(source);
        assert!(error.contains(expected), "{source}: {error}");
        if expected != "unsupported cast type-name" {
            assert!(!error.contains("unsupported cast type-name"), "{source}: {error}");
        }
    }
}
