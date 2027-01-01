//! For-initializer declarations use ordinary declaration-start and
//! comma-declarator grammar while staying in the for statement scope.
use mini_c_syntax::{
    ast::{FloatRank, Stmt, StorageClass, TagKind, Type},
    parser::Parser,
    stream::{ExternalItem, ItemSource},
};

fn function_body(source: &str) -> Vec<Stmt> {
    let ExternalItem::Function(function) = Parser::new(source)
        .next_item().unwrap().expect("function")
    else { panic!("expected function"); };
    let Stmt::Block(statements) = function.body else { panic!("expected block"); };
    statements
}

fn for_init(statement: &Stmt) -> &Stmt {
    let Stmt::For { init: Some(init), .. } = statement else {
        panic!("expected for statement with declaration initializer");
    };
    init.as_ref()
}

#[test]
fn for_initializer_accepts_short_float_double_and_multiple_declarators() {
    let body = function_body(concat!(
        "int f(void){",
        "for (short i=0; i<2; ++i) {}",
        "for (float x=0; x<1; x+=0.5f) {}",
        "for (double d=1; d>0; d-=0.25) {}",
        "for (int i=0, j=1; i<j; ++i) {}",
        "for (register int a=0, b=2; a<b; ++a) {}",
        "for (static int s=0; s<1; ++s) {}",
        "return 0;}",
    ));
    assert!(matches!(for_init(&body[0]),
        Stmt::Decl(decl) if decl.storage == StorageClass::Default
            && matches!(&decl.ty, Type::Short)));
    assert!(matches!(for_init(&body[1]),
        Stmt::Decl(decl) if matches!(&decl.ty, Type::Floating(FloatRank::Float))));
    assert!(matches!(for_init(&body[2]),
        Stmt::Decl(decl) if matches!(&decl.ty, Type::Floating(FloatRank::Double))));
    let Stmt::DeclGroup(decls) = for_init(&body[3]) else { panic!("int group"); };
    assert_eq!(decls.iter().map(|decl| decl.name.as_str()).collect::<Vec<_>>(), ["i", "j"]);
    assert!(decls.iter().all(|decl| decl.storage == StorageClass::Default
        && matches!(&decl.ty, Type::Int)));
    let Stmt::DeclGroup(decls) = for_init(&body[4]) else { panic!("register group"); };
    assert_eq!(decls.iter().map(|decl| decl.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    assert!(decls.iter().all(|decl| decl.storage == StorageClass::Register));
    assert!(matches!(for_init(&body[5]),
        Stmt::Decl(decl) if decl.storage == StorageClass::Static));
}

#[test]
fn for_initializer_preserves_pointer_typedef_and_tag_shapes() {
    let mut parser = Parser::new(concat!(
        "typedef int T; struct S { int x; };",
        "int f(void){ struct S s={0};",
        "for (T *p=0, *q=p; p==q; ++p) {}",
        "for (struct S *a=&s, *b=a; a==b; ++a) {}",
        "return 0; }",
    ));
    assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Typedef(_))));
    let _ = parser.next_item().unwrap().expect("struct item");
    let ExternalItem::Function(function) = parser.next_item().unwrap().expect("function")
        else { panic!("function"); };
    let Stmt::Block(body) = function.body else { panic!("body"); };
    let Stmt::DeclGroup(decls) = for_init(&body[1]) else { panic!("typedef pointer group"); };
    assert_eq!(decls.iter().map(|decl| decl.name.as_str()).collect::<Vec<_>>(), ["p", "q"]);
    assert!(decls.iter().all(|decl| matches!(&decl.ty,
        Type::Pointer(inner) if matches!(inner.as_ref(), Type::Alias(name) if name == "T"))));
    let Stmt::DeclGroup(decls) = for_init(&body[2]) else { panic!("tag pointer group"); };
    assert_eq!(decls.iter().map(|decl| decl.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    assert!(decls.iter().all(|decl| matches!(&decl.ty,
        Type::Pointer(inner) if matches!(inner.as_ref(),
            Type::TagRef(TagKind::Struct, name) if name == "S"))));
}

#[test]
fn malformed_for_initializer_declarations_reject() {
    for source in [
        "int f(void){ for (int i=0, ; ;) {} return 0; }",
        "int f(void){ for (typedef int A, B; ;) {} return 0; }",
        "int f(void){ for (int i=0, j=1; i<j; ++i {} return 0; }",
    ] {
        assert!(Parser::new(source).next_item().is_err(), "{source}");
    }
}

#[test]
fn for_initializer_expression_form_remains_untouched() {
    let body = function_body("int f(void){ int i=0; for (i=0; i<2; ++i) {} return 0; }");
    let Stmt::For { init: Some(init), .. } = &body[1] else { panic!("for init"); };
    assert!(matches!(init.as_ref(), Stmt::Expr(Some(_))));
}
