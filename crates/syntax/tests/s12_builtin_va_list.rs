use mini_c_syntax::{ast::Type, parser::Parser, stream::{ExternalItem, ItemSource}};

#[test]
fn gcc_builtin_va_list_is_not_an_ordinary_typedef_name() {
    let mut parser = Parser::new(
        "typedef __builtin_va_list __gnuc_va_list; typedef __gnuc_va_list va_list; "
    );
    let Some(ExternalItem::Typedef(first)) = parser.next_item().unwrap() else {
        panic!("expected builtin va_list typedef");
    };
    assert_eq!(first.ty, Type::BuiltinVaList);
    let Some(ExternalItem::Typedef(second)) = parser.next_item().unwrap() else {
        panic!("expected va_list alias");
    };
    assert_eq!(second.ty, Type::Alias("__gnuc_va_list".into()));
    assert!(parser.next_item().unwrap().is_none());
}

#[test]
fn builtin_va_list_is_a_type_start_in_blocks_and_sizeof() {
    let source = "int f(void) { __builtin_va_list ap; return sizeof(__builtin_va_list); }";
    let mut parser = Parser::new(source);
    let Some(ExternalItem::Function(function)) = parser.next_item().unwrap() else {
        panic!("expected function");
    };
    assert_eq!(function.params.len(), 0);
    assert!(parser.next_item().unwrap().is_none());
}

#[test]
fn builtin_va_arg_parses_type_name_with_located_wrapper() {
    use mini_c_syntax::ast::{Expr, FloatRank, Stmt};
    let source = "int f(__builtin_va_list ap) { return __builtin_va_arg(ap, long double); }";
    let mut parser = Parser::new_with_spans(source);
    let Some(ExternalItem::Function(function)) = parser.next_item().unwrap() else {
        panic!("expected function definition");
    };
    let Stmt::Block(statements) = function.body else {
        panic!("expected function body");
    };
    let Stmt::Return(Some(expr)) = &statements[0] else {
        panic!("expected return expression");
    };
    assert!(matches!(expr, Expr::Located(..)));
    let Expr::BuiltinVaArg { list, ty } = expr.without_location() else {
        panic!("expected __builtin_va_arg AST node");
    };
    assert!(matches!(list.as_ref().without_location(), Expr::Name(name) if name == "ap"));
    assert_eq!(*ty, Type::Floating(FloatRank::LongDouble));
    let span = expr.location().unwrap();
    assert_eq!(&source[span.lo..span.hi], "__builtin_va_arg(ap, long double)");
    assert!(parser.next_item().unwrap().is_none());
}

#[test]
fn gcc_va_list_prototype_is_parsed_without_header_stripping() {
    let mut parser = Parser::new(
        "typedef __builtin_va_list __gnuc_va_list; "
    );
    assert!(parser.next_item().unwrap().is_some());
    let declaration = "extern int vprintf(const char *restrict fmt, __gnuc_va_list ap);";
    // A standalone parse of an alias cannot use the first parser's typedef
    // scope; parse the complete declaration stream instead.
    let source = format!("typedef __builtin_va_list __gnuc_va_list; {declaration}");
    let mut parser = Parser::new(&source);
    parser.next_item().unwrap();
    let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap() else {
        panic!("expected vprintf declaration");
    };
    assert!(matches!(decl.ty, Type::Function { .. }));
}
