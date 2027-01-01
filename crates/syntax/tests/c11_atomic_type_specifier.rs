//! Stage 1: retain the C11 atomic type specifier without lowering it.
use mini_c_syntax::{
    ast::{Qualifiers, Type},
    parser::Parser,
    stream::{ExternalItem, ItemSource},
};

fn parsed_type(source: &str) -> Type {
    let mut parser = Parser::new(source);
    let item = parser.next_item().expect("valid atomic type syntax")
        .expect("expected declaration");
    let ExternalItem::Declaration(decl) = item else {
        panic!("expected declaration for {source}");
    };
    decl.ty
}

#[test]
fn parenthesized_atomic_types_remain_distinct_from_ordinary_types() {
    let atomic = Type::Atomic(Box::new(Type::Int));
    assert_eq!(parsed_type("_Atomic(int) counter;"), atomic);
    assert_eq!(parsed_type("_Atomic(int) *p;"),
        Type::Pointer(Box::new(atomic.clone())));
    assert_eq!(parsed_type("_Atomic(int *) p;"),
        Type::Atomic(Box::new(Type::Pointer(Box::new(Type::Int)))));
    assert_eq!(parsed_type("const _Atomic(int) counter;"),
        Type::Qualified(Box::new(atomic.clone()),
            Qualifiers { is_const: true, is_volatile: false, is_restrict: false, is_atomic: false }));
    assert_eq!(parsed_type("_Atomic(int) const counter;"),
        Type::Qualified(Box::new(atomic),
            Qualifiers { is_const: true, is_volatile: false, is_restrict: false, is_atomic: false }));
}

#[test]
fn atomic_and_volatile_qualifiers_remain_independent() {
    let inner = Type::Atomic(Box::new(Type::Int));
    for (spelling, is_const, is_volatile) in [
        ("_Atomic(int) x;", false, false),
        ("const _Atomic(int) x;", true, false),
        ("volatile _Atomic(int) x;", false, true),
        ("const volatile _Atomic(int) x;", true, true),
    ] {
        let expected = if is_const || is_volatile {
            Type::Qualified(Box::new(inner.clone()), Qualifiers {
                is_const, is_volatile, is_restrict: false, is_atomic: false,
            })
        } else {
            inner.clone()
        };
        assert_eq!(parsed_type(spelling), expected, "{spelling}");
    }
}

#[test]
fn parenthesized_atomic_type_is_valid_syntax_but_bad_forms_reject() {
    let mut parser = Parser::new("typedef _Atomic(int) Counter; Counter x;");
    assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Typedef(_))));
    assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Declaration(_))));
    assert!(parser.next_item().unwrap().is_none());
    for source in ["_Atomic() x;", "_Atomic(42) x;", "_Atomic(int x) y;"] {
        assert!(Parser::new(source).next_item().is_err(), "{source}");
    }
}

#[test]
fn atomic_qualifier_is_not_lost_in_declaration_or_pointer_binding() {
    let atomic = Qualifiers { is_const: false, is_volatile: false, is_restrict: false, is_atomic: true };
    let const_atomic = Qualifiers { is_const: true, is_volatile: false, is_restrict: false, is_atomic: true };
    assert_eq!(parsed_type("_Atomic int counter;"),
        Type::Qualified(Box::new(Type::Int), atomic));
    assert_eq!(parsed_type("int _Atomic counter;"),
        Type::Qualified(Box::new(Type::Int), atomic));
    assert_eq!(parsed_type("const _Atomic int counter;"),
        Type::Qualified(Box::new(Type::Int), const_atomic));
    assert_eq!(parsed_type("int * _Atomic pointer;"),
        Type::Qualified(Box::new(Type::Pointer(Box::new(Type::Int))), atomic));
    assert_eq!(parsed_type("_Atomic int *pointer;"),
        Type::Pointer(Box::new(Type::Qualified(Box::new(Type::Int), atomic))));
    assert_eq!(parsed_type("int * const _Atomic pointer;"),
        Type::Qualified(Box::new(Type::Pointer(Box::new(Type::Int))), const_atomic));
    assert!(Parser::new("_Atomic _Atomic int counter;").next_item().is_err());
}


#[test]
fn qualified_and_typedef_atomic_operands_remain_in_operand_position() {
    let const_q = Qualifiers {
        is_const: true, is_volatile: false, is_restrict: false, is_atomic: false,
    };
    let volatile_q = Qualifiers {
        is_const: false, is_volatile: true, is_restrict: false, is_atomic: false,
    };
    assert_eq!(
        parsed_type("_Atomic(const int) x;"),
        Type::Atomic(Box::new(Type::Qualified(Box::new(Type::Int), const_q))),
    );
    assert_eq!(
        parsed_type("_Atomic(volatile int) x;"),
        Type::Atomic(Box::new(Type::Qualified(Box::new(Type::Int), volatile_q))),
    );
    assert_eq!(
        parsed_type("_Atomic(const int *) p;"),
        Type::Atomic(Box::new(Type::Pointer(Box::new(Type::Qualified(
            Box::new(Type::Int),
            const_q,
        ))))),
    );
    let mut parser = Parser::new("typedef const int CI; _Atomic(CI) bad;");
    assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Typedef(_))));
    let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap() else {
        panic!("expected declaration");
    };
    assert_eq!(decl.ty, Type::Atomic(Box::new(Type::Alias("CI".into()))));
    assert!(parser.next_item().unwrap().is_none());
    assert_eq!(
        parsed_type("const _Atomic(int) x;"),
        Type::Qualified(Box::new(Type::Atomic(Box::new(Type::Int))), const_q),
    );
}

/// C11 _Atomic participates in type-name lookahead for sizeof and casts,
/// not just declaration specifiers. The semantic cast gate remains separate.
#[test]
fn c11_atomic_typenames_in_sizeof_and_cast_syntax() {
    for source in [
        "int f(void){return sizeof(_Atomic int);}",
        "int f(void){return sizeof(_Atomic(int));}",
        "int f(void){return sizeof(const _Atomic(long long));}",
        "int f(void){return (_Atomic int)7;}",
    ] {
        let mut parser=Parser::new(source);
        assert!(matches!(parser.next_item(),Ok(Some(ExternalItem::Function(_)))),
            "failed C11 atomic type-name parse: {source}");
        assert!(parser.next_item().unwrap().is_none());
    }
}
