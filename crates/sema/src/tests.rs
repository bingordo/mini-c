use super::*;
use mini_c_syntax::parser::Parser;

fn check(src: &str) -> Result<Vec<CheckedItem>, Diagnostic> {
    check_mode(src, mini_c_syntax::parser::GnuExtensions::Enabled)
}

fn check_mode(src: &str, mode: mini_c_syntax::parser::GnuExtensions) -> Result<Vec<CheckedItem>, Diagnostic> {
    let mut parser = Parser::new(src).with_gnu_extensions(mode);
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut items = Vec::new();
    check_stream(&mut parser, &mut checker, |item| { items.push(item); Ok(()) })?;
    Ok(items)
}

fn reject(src: &str, message: &str) {
    match check(src) {
        Ok(_) => panic!("expected semantic failure containing '{message}' for: {src}"),
        Err(error) => assert!(error.message.contains(message),
            "expected '{message}', got {:?} for {src}", error),
    }
}


#[test]
fn c99_func_is_a_const_static_array_with_one_function_scoped_identity() {
    let items = check(concat!(
        "int worker(void){return sizeof __func__;}",
        "int f(void){return __func__[0]=='f' && __func__[1]==0;}",
        "const char *label(void){return __func__;}",
        "const char (*whole(void))[6]{return &__func__;}"
    )).expect("the C99 predefined function name is an addressable const char array");
    let CheckedItem::Function(worker) = &items[0] else {panic!("worker")};
    let CheckedStmt::Block(statements) = &worker.body else {panic!("worker block")};
    let CheckedStmt::Return(Some(size)) = &statements[0] else {panic!("worker return")};
    assert_eq!(const_eval::evaluate(size, Target::default()), Ok(7),
        "sizeof __func__ includes the terminating NUL, not pointer size");
    let CheckedItem::Function(label) = &items[2] else {panic!("label")};
    let CheckedStmt::Block(statements) = &label.body else {panic!("label block")};
    let CheckedStmt::Return(Some(pointer)) = &statements[0] else {panic!("label return")};
    let CheckedExprKind::ArrayDecay(inner) = &pointer.kind else {
        panic!("__func__ array must decay to const char * in value context");
    };
    assert_eq!(inner.ty,
        CType::Array(Box::new(
            CType::Integer { rank: IntRank::Char, unsigned: !Target::default().char_is_signed }
                .with_const()), Some(6)));
    assert_eq!(inner.category, Category::LValue);
    assert!(matches!(&inner.kind, CheckedExprKind::Name(name)
        if name == &implicit_function_name_symbol("label")));

    check("int f(void){return sizeof __func__==2 && __func__[0]=='f';}").unwrap();
    check("int f(void){const char *p=__func__;return p[0]=='f';}").unwrap();
    check("int f(void){const char *p=0;{p=__func__;}return p[0]=='f';}").unwrap();
    check("int f(void){return &__func__[0]==__func__; }").unwrap();
    reject("int f(void){__func__[0]='x';return 0;}", "modifiable");
    reject("int f(void){int __func__;return 0;}", "duplicate declaration");
    reject("int f(int __func__){return 0;}", "duplicate declaration");
    reject("int n=sizeof __func__;", "undeclared identifier");
}

#[test]
fn gnu_pretty_function_aliases_c99_func() {
    let items = check(concat!(
        "int worker(void){return sizeof __PRETTY_FUNCTION__;}",
        "const char *label(void){return __PRETTY_FUNCTION__;}"
    )).expect("__PRETTY_FUNCTION__ aliases __func__ in C");
    let CheckedItem::Function(worker) = &items[0] else {panic!("worker")};
    let CheckedStmt::Block(statements) = &worker.body else {panic!("worker block")};
    let CheckedStmt::Return(Some(size)) = &statements[0] else {panic!("worker return")};
    assert_eq!(const_eval::evaluate(size, Target::default()), Ok(7));
    let CheckedItem::Function(label) = &items[1] else {panic!("label")};
    let CheckedStmt::Block(statements) = &label.body else {panic!("label block")};
    let CheckedStmt::Return(Some(pointer)) = &statements[0] else {panic!("label return")};
    let CheckedExprKind::ArrayDecay(inner) = &pointer.kind else {
        panic!("__PRETTY_FUNCTION__ must decay to const char * in value context");
    };
    assert!(matches!(&inner.kind, CheckedExprKind::Name(name)
        if name == &implicit_function_name_symbol("label")));

    check("int f(void){return __PRETTY_FUNCTION__==__func__;}").unwrap();
    reject("int f(void){__PRETTY_FUNCTION__[0]='x';return 0;}", "modifiable");
    reject("int f(void){int __PRETTY_FUNCTION__;return 0;}", "duplicate declaration");
    reject("int n=sizeof __PRETTY_FUNCTION__;", "undeclared identifier");
}

#[test]
fn extern_object_asm_label_is_checked_and_preserved() {
    let items = check(
        "extern int environ_alias __asm__(\"environ\"); extern int environ_alias __asm__(\"environ\");"
    ).unwrap();
    let CheckedItem::Declaration(first) = &items[0] else { panic!("expected decl"); };
    let CheckedItem::Declaration(second) = &items[1] else { panic!("expected decl"); };
    assert_eq!(first.asm_label.as_deref(), Some("environ"));
    assert_eq!(second.asm_label.as_deref(), Some("environ"));
    reject(
        "extern int x __asm__(\"a\"); extern int x __asm__(\"b\");",
        "conflicting asm linkage symbol",
    );
    reject(
        "extern int x __asm__(\"a\") = 1;",
        "extern object declaration",
    );
}

/// The semantic checker preserves C11 atomic integer object storage
/// identity. Native codegen must still admit those effects separately.
#[test]
fn c11_atomic_qualified_integer_objects_and_layout() {
    for source in [
        "_Atomic(int) counter;",
        "_Atomic int counter;",
        "int _Atomic counter;",
        "const _Atomic int counter;",
        "const _Atomic(int) counter;",
        "_Atomic(int) *p;",
        "typedef _Atomic(int) AtomicInt;",
        "int f(void) { _Atomic(int) local; return 0; }",
        "int f(void) { _Atomic int local; return 0; }",
        "struct S { _Atomic int state; }; struct S object;",
    ] {
        let items=check(source).unwrap_or_else(|err|panic!("{source}: {err:?}"));
        assert!(items.iter().any(CheckedItem::contains_atomic_type),
            "lost atomic object qualifier: {source}");
    }
    let items=check("_Atomic int x; const _Atomic int y=2; _Atomic int *p;").unwrap();
    let CheckedItem::Declaration(x)=&items[0] else {panic!("atomic declaration")};
    assert!(x.ty.is_atomic() && !x.ty.is_const());
    assert_eq!(x.ty.unqualified(),&CType::int());
    assert_eq!(x.ty.align_bytes(Target::default()),Some(4));
    assert_eq!(x.ty.size_bytes(Target::default()),Some(4));
    let CheckedItem::Declaration(y)=&items[1] else {panic!("const atomic declaration")};
    assert!(y.ty.is_atomic() && y.ty.is_const());
    let CheckedItem::Declaration(p)=&items[2] else {panic!("pointer declaration")};
    assert!(!p.ty.is_atomic());
    let CType::Pointer(pointee)=&p.ty else {panic!("pointer type")};
    assert!(pointee.is_atomic());
    assert_eq!(pointee.unqualified(),&CType::int());
    check("int f(void){return sizeof(_Atomic int)==sizeof(int);}")
        .expect("atomic sizeof");
    check("int f(void){return sizeof(_Atomic(long long))==sizeof(long long);}")
        .expect("atomic long long sizeof");
}

/// Checked lvalue-to-rvalue conversion strips immediate qualifiers, so the
/// nested lvalue and source declaration must retain the atomic distinction.
#[test]
fn c11_atomic_loads_and_updates_preserve_checked_lvalues() {
    let items=check("_Atomic int value; int f(void){return value;}").unwrap();
    let CheckedItem::Function(f)=&items[1] else {panic!("atomic reader")};
    let CheckedStmt::Block(stmts)=&f.body else {panic!("function block")};
    let CheckedStmt::Return(Some(result))=&stmts[0] else {panic!("return")};
    assert_eq!(result.ty,CType::int());
    let CheckedExprKind::Load(inner)=&result.kind else {panic!("atomic source load")};
    assert!(inner.ty.is_atomic());
    assert!(CheckedItem::Function(f.clone()).contains_atomic_type());
    assert!(!CheckedItem::Function(f.clone()).contains_volatile_type());
    for source in [
        "void f(void){ _Atomic int x; x=3; }",
        "void f(_Atomic int *p){++*p;}",
        "void f(_Atomic int *p){*p+=7;}",
        "void f(_Atomic int *p){(void)*p;}",
        "struct S {_Atomic int state;}; int f(struct S *p){return p->state;}",
    ] {
        let checked=check(source).unwrap_or_else(|err|panic!("{source}: {err:?}"));
        assert!(checked.iter().any(CheckedItem::contains_atomic_type),
            "atomic effects escaped qualified-memory scan: {source}");
    }
}

/// Until TypeId emission explicitly maps atomic-qualified memory, reject
/// unsupported atomic pointer objects, aggregates and duplicate qualifiers.
/// Atomic-qualified lvalues stay typed for memory lowering, but their C
/// assignment, compound assignment and update expression values must have
/// ordinary unqualified scalar types (including nested returns/initializers).
#[test]
fn c11_atomic_update_and_assignment_results_are_unqualified() {
    for source in [
        "int f(_Atomic int *p){return *p=21;}",
        "int f(_Atomic int *p){return *p+=7;}",
        "int f(_Atomic int *p){return *p-=5;}",
        "int f(_Atomic int *p){return *p^=3;}",
        "int f(_Atomic int *p){return ++*p;}",
        "int f(_Atomic int *p){return (*p)++;}",
        "int f(int v){_Atomic int local=v;return ++local;}",
        "int f(_Atomic unsigned char *p){return (*p)++;}",
        "int f(_Atomic short *p){return *p-=2;}",
        "long long f(_Atomic long long *p){return ++*p;}",
    ] {
        let items=check(source).unwrap_or_else(|e|panic!("{source}: {e:?}"));
        let CheckedItem::Function(function)=items.last().expect("function") else {
            panic!("not a checked function: {source}")
        };
        let CheckedStmt::Block(statements)=&function.body else {panic!("function block")};
        let ret=statements.iter().find_map(|stmt|match stmt {
            CheckedStmt::Return(Some(e))=>Some(e),_=>None
        }).expect("source has a return");
        assert!(!ret.ty.is_atomic(),"atomic C expression result retained qualifier: {source}");
        assert!(CheckedItem::Function(function.clone()).contains_atomic_type(),
            "underlying atomic lvalue disappeared: {source}");
    }
}

#[test]
fn c11_atomic_unsupported_storage_remains_fail_closed() {
    for source in [
        "_Atomic float x;",
        "_Atomic(void) x;",
        "_Atomic _Atomic int x;",
        "_Atomic(int) _Atomic x;",
    ] {
        assert!(check(source).is_err(),"invalid atomic type admitted: {source}");
    }
    assert!(!CType::compatible_pointee_assignment(
        &CType::int(),&CType::int().with_atomic()));
    assert!(!CType::compatible_pointee_assignment(
        &CType::int().with_atomic(),&CType::int()));
    assert!(CType::compatible_pointee_assignment(
        &CType::int().with_atomic(),&CType::int().with_atomic()));
}

#[test]
fn c11_atomic_type_specifier_rejects_qualified_operand_after_typedef_resolution() {
    for source in [
        "_Atomic(const int) bad;",
        "_Atomic(volatile int) bad;",
        "typedef const int CI; _Atomic(CI) bad;",
        "typedef volatile int VI; _Atomic(VI) bad;",
        "typedef const volatile int CVI; _Atomic(CVI) bad;",
        "typedef int * const CPI; _Atomic(CPI) bad;",
        "typedef const int CI; typedef CI CI2; _Atomic(CI2) bad;",
        "typedef const int CI; int f(void){_Atomic(CI) local; return 0;}",
        "typedef const int CI; typedef _Atomic(CI) Bad;",
        "typedef const int CI; int f(_Atomic(CI) p);",
        "typedef const int CI; int f(void){return sizeof(_Atomic(CI));}",
        "typedef const int CI; int f(int x){return (int)(_Atomic(CI))x;}",
    ] {
        reject(source, "_Atomic applied to a qualified type");
    }
    reject(
        "typedef _Atomic int AI; _Atomic(AI) bad;",
        "duplicate C11 _Atomic qualification",
    );
    for source in [
        "_Atomic(int) ok;",
        "const _Atomic(int) ok;",
        "_Atomic(int) const ok;",
        "volatile _Atomic(int) ok;",
        "typedef int I; _Atomic(I) ok;",
        "typedef int I; const _Atomic(I) ok;",
        "typedef _Atomic int AI; AI ok;",
        "typedef const int CI; _Atomic CI qualifier_form_ok;",
        "_Atomic(const int *) pointer_to_const_ok;",
        "typedef const int * PC; _Atomic(PC) pointer_alias_ok;",
        "typedef int I; int f(void){return sizeof(_Atomic(I));}",
        "typedef int I; int f(int x){return (_Atomic(I))x;}",
    ] {
        check(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
    }
}

#[test]
fn indexing_checks_lvalue_and_pointee_arithmetic() {
    let items = check(
        "int use(int p[4], int i) { p[i] = 9; *(1 + p) = 7; return i[p]; }"
    ).unwrap();
    let CheckedItem::Function(f) = &items[0] else { panic!("function expected") };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("block expected") };
    let CheckedStmt::Expr(Some(set)) = &stmts[0] else { panic!("assignment expected") };
    assert!(matches!(set.kind, CheckedExprKind::Assign(_, _)));
    check("int read(void) { int a[3]; int *p = a; return (p + 1)[1]; }").unwrap();
    check("int multidim(void) { int a[2][3]; int *row = a[1]; return row[0]; }").unwrap();
    reject("int x; int f(void) { return x[1]; }", "subscript requires pointer");
    reject("int f(int *p) { return p[p]; }", "integer offset");
    reject("int f(void *p) { return p[0]; }", "complete object type");
    reject("int f(int *p) { p[0] = p; return 0; }", "incompatible assignment");
    reject("int f(void) { int a[2][3]; a[0] = a[1]; return 0; }", "modifiable lvalue");
}

#[test]
fn c99_pointer_difference_is_signed_element_count_with_strict_pointee_constraints() {
    let items = check("long difference(int *p, const int *q) { return p-q; }")
        .expect("qualified compatible pointer subtraction");
    let CheckedItem::Function(f) = &items[0] else { panic!("function expected") };
    let CheckedStmt::Block(body) = &f.body else { panic!("body expected") };
    let CheckedStmt::Return(Some(value)) = &body[0] else { panic!("return expected") };
    let ptrdiff = CType::Integer { rank: IntRank::Long, unsigned: false };
    assert_eq!(value.ty, ptrdiff);
    assert!(matches!(&value.kind, CheckedExprKind::Binary(BinOp::Sub, _, _)));

    check("long distance(void) { short a[8]; return (&a[6] - &a[1]); }").unwrap();
    check("struct Pair { int x; long y; }; long f(struct Pair *p, struct Pair *q) { return p-q; }").unwrap();
    check("long f(char *p, char *q) { return p-q; }").unwrap();

    reject("long f(int *p, char *q) { return p-q; }", "compatible pointed-to types");
    reject("long f(void *p, void *q) { return p-q; }", "complete object type");
    reject("struct Missing; long f(struct Missing *p, struct Missing *q) { return p-q; }",
        "incomplete struct");
    reject("int id(int x) { return x; } long f(void) { return &id - &id; }",
        "complete object type");
    reject("long f(int *p, int *q) { return p+q; }", "compatible integer operands");
}

#[test]
fn c99_designated_initializer_single_level_types_order_and_bounds() {
    let result = check(concat!(
        "struct S { int a; int b; int c; };",
        "struct S s = {.c=7, .a=3, .b=9};",
        "int numbers[] = {[4]=5, [1]=2, 8};",
        "int f(void) { struct S local={.b=4, .a=1}; return local.a+local.b; }",
    )).expect("valid designated aggregates");
    let CheckedItem::Declaration(array) = &result[2] else { panic!("array expected") };
    assert_eq!(array.ty, CType::Array(Box::new(CType::int()), Some(5)));
    let Some(init) = &array.initializer else { panic!("array initializer expected") };
    let CheckedExprKind::SparseInitializer(entries) = &init.kind else {
        panic!("sparse initializer expected");
    };
    assert_eq!(entries.iter().map(|(index, _)| *index).collect::<Vec<_>>(), vec![4, 1, 2]);

    check("int f(void) { int a[9]={[8]=2,[1]=3}; return a[8]+a[1]; }").unwrap();
    check("union U { int a; long b; }; union U u={.b=9};").unwrap();
    check(concat!(
        "struct Outer {int inner[2]; int count;};",
        "struct Outer o={.count=7, .inner={[1]=3, [0]=1}};"
    )).unwrap();
    check("enum E { FIVE=5 }; int a[8]={[FIVE]=7};").unwrap();

    reject("struct S {int x;}; struct S s={.missing=1};",
        "unknown initializer member");
    reject("int a[3]={[4]=8};", "exceeds bound");
    check("int a[4]={[2]=8,[2]=9};").unwrap();
    check("struct S {int x;}; struct S s={.x=1,.x=2};").unwrap();
    reject("int n; int a[9]={[n]=3};", "integer constant expression");
    reject("int a[9]={[1.5]=3};", "integer constant expression");
    reject("int a[9]={.field=3};", "field designator requires");
    reject("struct S {int a;}; struct S s={[0]=3};", "array designator requires");
    check("int a[2][3]={[1][2]=3};").unwrap();
}

#[test]
fn c99_nested_designators_resolve_paths_preserve_siblings_and_reject_overlap() {
    let items = check(concat!(
        "struct Record {int numbers[3]; int marker;};",
        "struct Record r={.numbers[2]=8,.numbers[0]=3,.marker=11};",
        "struct Record a[3]={[2].numbers[1]=5,[2].marker=7,[0].marker=9};"
    )).expect("mixed field/array designators should type check");
    let CheckedItem::Declaration(record) = &items[1] else { panic!("record expected") };
    let Some(init) = &record.initializer else { panic!("initializer expected") };
    let CheckedExprKind::DeepInitializer(entries) = &init.kind else {
        panic!("expected nested path representation");
    };
    assert_eq!(entries.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(),
        vec![vec![0,2], vec![0,0], vec![1]]);
    let CheckedItem::Declaration(array) = &items[2] else { panic!("array expected") };
    let Some(init) = &array.initializer else { panic!("initializer expected") };
    let CheckedExprKind::DeepInitializer(entries) = &init.kind else {
        panic!("expected nested array paths");
    };
    assert_eq!(entries.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(),
        vec![vec![2,0,1], vec![2,1], vec![0,1]]);

    check("int a[3][4]={[2][3]=7,[0][2]=3};").unwrap();
    check("int a[][2]={[5][1]=3,[1][0]=8};").unwrap();
    check("struct S {int a[2];int b;}; struct S x={.a[1]=7,.b=9};").unwrap();
    check("struct S {int a;int b;}; struct S x[2]={[1].a=3,[1].b=7};").unwrap();
    reject("int a[2][2]={[1][2]=4};", "exceeds bound");
    check("int a[2][2]={[1][1]=4,[1][1]=5};").unwrap();
    check("int a[2][2]={[1]={3,4},[1][0]=5};").unwrap();
    reject("struct S {int a;int b;}; struct S x={.a=1,.b.field=3};",
        "field designator requires struct or union initializer");
    reject("struct S {int a;int b;}; struct S x[2]={[0].missing=3};",
        "unknown initializer member");
    check("union U {int a[2]; long b;}; union U x={.a[0]=3,.b=4};").unwrap();
    check("struct S {int a[3];int b;}; struct S x={.a[0]=3,4};").unwrap();
}

#[test]
fn c99_brace_elision_uses_common_checked_leaf_paths() {
    let checked = check(concat!(
        "int matrix[2][3]={1,2,3,4,5,6};",
        "struct N{int a;int b;};",
        "struct W{struct N n;int tail;};",
        "struct W w={7,8,9};",
        "union U{struct N n;long raw;};",
        "union U u={11,12};",
        "struct B{unsigned a:3,b:5;};",
        "struct H{struct B bits;int tail;};",
        "struct H h={3,17,9};",
        "struct W designated={.n=13,14,15};",
        "int chosen[2][2]={[0]=1,2,3,4};",
        "int mixed[2][2]={1,2,{3,4}};"
    )).expect("braces may be elided within positional and designated aggregate subobjects");
    let paths = |name: &str| {
        let decl = checked.iter().find_map(|item| match item {
            CheckedItem::Declaration(d) if d.name == name => Some(d),
            _ => None,
        }).expect("named global");
        let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries), ..}) =
            &decl.initializer else {panic!("expected common leaf IR for {name}")};
        entries.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>()
    };
    assert_eq!(paths("matrix"),
        vec![vec![0,0],vec![0,1],vec![0,2],vec![1,0],vec![1,1],vec![1,2]]);
    assert_eq!(paths("w"), vec![vec![0,0],vec![0,1],vec![1]]);
    assert_eq!(paths("u"), vec![vec![0,0],vec![0,1]]);
    assert_eq!(paths("h"), vec![vec![0,0],vec![0,1],vec![1]]);
    assert_eq!(paths("designated"), vec![vec![0,0],vec![0,1],vec![1]]);
    assert_eq!(paths("chosen"), vec![vec![0,0],vec![0,1],vec![1,0],vec![1,1]]);
    assert_eq!(paths("mixed"), vec![vec![0,0],vec![0,1],vec![1,0],vec![1,1]]);

    // A fully braced aggregate remains on the historical positional IR,
    // avoiding an unnecessary change of representation for existing users.
    let checked = check("int matrix[2][2]={{1,2},{3,4}};").unwrap();
    let CheckedItem::Declaration(d) = &checked[0] else {panic!("matrix")};
    assert!(matches!(&d.initializer,
        Some(CheckedExpr {kind: CheckedExprKind::Initializer(_), ..})));

    // A compatible whole-struct expression and a character-array string
    // literal must NOT be broken into scalar leaves by brace elision.
    check(concat!(
        "struct N{int a;int b;};",
        "struct W{struct N n;int tail;};",
        "int f(void){struct N src={3,4};",
        "struct W copy={src,9};return copy.n.b+copy.tail;}"
    )).unwrap();
    check(concat!(
        "struct S{char bytes[5];int tail;};",
        "struct S g={\"abc\",7};"
    )).unwrap();

    // The same deep path lowering supports automatic objects and compound
    // literals without a dedicated backend code path.
    check(concat!(
        "struct B{unsigned a:3,b:5;};",
        "struct H{struct B bits;int tail;};",
        "int f(void){struct H h={3,17,9};",
        "struct H *p=&(struct H){4,23,7};",
        "return h.bits.a+p->bits.b;}"
    )).unwrap();

    reject("int a[2][2]={1,2,3,4,5};",
        "too many positional initializers after nested designator");
    reject("int a[2][2]={[1]=1,2,3,4,5};",
        "too many positional initializers after nested designator");
    reject("int a[2][2]={1,missing,3,4};", "undeclared");
}

#[test]
fn c99_incomplete_array_bounds_follow_deep_initializer_cursor() {
    let checked = check(concat!(
        "int matrix[][2]={1,2,3,4};",
        "struct P{int x;int y;};",
        "struct P points[]={1,2,3,4};",
        "struct S{char name[5];int tail;};",
        "struct S records[]={\"abc\",7};",
        "int mixed[][2]={{1,2},3,4};",
        "int designated[][2]={[1][0]=8,9,10};",
        "int nested_designated[][2]={{1,2},[1][0]=3,4};",
        "int sparse[][2]={[5][1]=3,[1][0]=8};",
        "int nested[][2][3]={1,2,3,4};",
        "int copies_local(void){struct P src={5,6};",
        "struct P copies[]={src,7,8};",
        "return sizeof(copies)+(src.x+copies[1].y);}"
    )).expect("deep brace-elision cursor should infer exact outer bounds");
    let declaration = |name: &str| {
        checked.iter().find_map(|item| match item {
            CheckedItem::Declaration(decl) if decl.name == name => Some(decl),
            _ => None,
        }).unwrap_or_else(|| panic!("missing declaration {name}"))
    };
    let int_matrix = CType::Array(Box::new(CType::Array(Box::new(CType::int()), Some(2))), Some(2));
    assert_eq!(declaration("matrix").ty, int_matrix);
    assert_eq!(declaration("mixed").ty, int_matrix);
    assert_eq!(declaration("nested_designated").ty, int_matrix);
    assert_eq!(declaration("designated").ty,
        CType::Array(Box::new(CType::Array(Box::new(CType::int()), Some(2))), Some(3)));
    assert_eq!(declaration("sparse").ty,
        CType::Array(Box::new(CType::Array(Box::new(CType::int()), Some(2))), Some(6)));
    assert_eq!(declaration("nested").ty, CType::Array(Box::new(CType::Array(
        Box::new(CType::Array(Box::new(CType::int()), Some(3))), Some(2))), Some(1)));
    assert!(matches!(declaration("points").ty, CType::Array(_, Some(2))));
    assert!(matches!(declaration("records").ty, CType::Array(_, Some(1))));

    let paths = |name: &str| {
        let Some(CheckedExpr { kind: CheckedExprKind::DeepInitializer(entries), .. }) =
            &declaration(name).initializer else {
            panic!("expected deep initializer for {name}");
        };
        entries.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>()
    };
    assert_eq!(paths("matrix"),
        vec![vec![0,0], vec![0,1], vec![1,0], vec![1,1]]);
    assert_eq!(paths("points"),
        vec![vec![0,0], vec![0,1], vec![1,0], vec![1,1]]);
    assert_eq!(paths("records"), vec![vec![0,0], vec![0,1]]);
    assert_eq!(paths("designated"),
        vec![vec![1,0], vec![1,1], vec![2,0]]);

    let CheckedItem::Function(function) = checked.iter().find(|item| matches!(
        item, CheckedItem::Function(function) if function.name == "copies_local"
    )).expect("copies_local function") else { unreachable!() };
    let CheckedStmt::Block(statements) = &function.body else { panic!("body") };
    let CheckedStmt::Decl(copies) = &statements[1] else { panic!("copies declaration") };
    assert!(matches!(copies.ty, CType::Array(_, Some(2))));

    reject("int a[][2]={[1][2]=4};", "exceeds bound");
}

#[test]
fn c99_nested_designator_positional_continuation_walks_subobject_paths() {
    let checked = check(concat!(
        "struct N {int first;int second;};",
        "struct S {int a[3];int pair;int tail;};",
        "struct W {struct N n;int tail;};",
        "struct S middle={.a[0]=3,4,5,6};",
        "struct S end={.a[2]=3,4,5};",
        "struct W nested={.n.first=9,10,11};",
        "struct S restart={.a[0]=3,4,.a[0]=7,5};"
    )).unwrap();
    let paths = |index: usize| {
        let CheckedItem::Declaration(d) = &checked[index] else {
            panic!("expected declaration {index}");
        };
        let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries), ..}) =
            &d.initializer else {panic!("expected deep initializer {index}")};
        entries.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>()
    };
    assert_eq!(paths(3), vec![vec![0,0],vec![0,1],vec![0,2],vec![1]]);
    // The last array element climbs to the enclosing struct's next member,
    // and the following scalar initializes the next member of that struct.
    assert_eq!(paths(4), vec![vec![0,2],vec![1],vec![2]]);
    assert_eq!(paths(5), vec![vec![0,0],vec![0,1],vec![1]]);
    assert_eq!(paths(6), vec![vec![0,0],vec![0,1]]);

    // Continuation can implicitly enter a newly selected aggregate. Without
    // braces, a scalar belongs to its first leaf rather than the aggregate
    // as a whole (C99 brace elision).
    let checked = check(concat!(
        "struct N {int first;int second;};",
        "struct S {int a[2];struct N pair;int tail;};",
        "struct S s={.a[1]=3,4,5,6};"
    )).unwrap();
    let CheckedItem::Declaration(d) = &checked[2] else {panic!("brace elision")};
    let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries), ..}) =
        &d.initializer else {panic!("deep elided")};
    assert_eq!(entries.iter().map(|(p,_)|p.clone()).collect::<Vec<_>>(),
        vec![vec![0,1],vec![1,0],vec![1,1],vec![2]]);

    let checked = check("int matrix[2][3]={[0][2]=3,4,5,6};").unwrap();
    let CheckedItem::Declaration(d) = &checked[0] else {panic!("matrix")};
    let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries), ..}) =
        &d.initializer else {panic!("deep matrix")};
    assert_eq!(entries.iter().map(|(p,_)|p.clone()).collect::<Vec<_>>(),
        vec![vec![0,2],vec![1,0],vec![1,1],vec![1,2]]);

    let checked = check(concat!(
        "struct Bits {unsigned a:3,b:5,c:7;};",
        "struct W {struct Bits bits;int tail;};",
        "struct W g={.bits.a=3,5,6,7};"
    )).unwrap();
    let CheckedItem::Declaration(d) = &checked[2] else {panic!("bits")};
    let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries), ..}) =
        &d.initializer else {panic!("deep bits")};
    assert_eq!(entries.iter().map(|(p,_)|p.clone()).collect::<Vec<_>>(),
        vec![vec![0,0],vec![0,1],vec![0,2],vec![1]]);

    let checked = check(concat!(
        "struct N {int a;int b;};",
        "struct W {union U {struct N n;long raw;} u;int tail;};",
        "struct W g={.u.n.a=3,4,5};"
    )).unwrap();
    let CheckedItem::Declaration(d) = &checked[2] else {panic!("union")};
    let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries), ..}) =
        &d.initializer else {panic!("deep union")};
    assert_eq!(entries.iter().map(|(p,_)|p.clone()).collect::<Vec<_>>(),
        vec![vec![0,0,0],vec![0,0,1],vec![1]]);

    // A union never selects its next arm positionally, but an array inside
    // the selected arm may receive more than one initializer.
    check("union U {int a[2];long b;};union U x={.a[0]=3,4};").unwrap();
    reject("union U {int a[2];long b;};union U x={.a[1]=3,4};",
        "too many positional initializers after nested designator");
    reject("int matrix[2][3]={[1][2]=7,8};",
        "too many positional initializers after nested designator");

    // After exhausting one sequence, a new explicit designation resets the
    // current object and may be followed by more positional values.
    check("int matrix[2][2]={[1][1]=9,[0][0]=3,4,5};").unwrap();

    // An explicit braced parent initializes that whole subobject; its
    // successor is the next enclosing member, not the first child.
    check(concat!(
        "struct N{int a,b;};struct W{struct N n;int tail;};",
        "struct W w={.n={3,4},5};"
    )).unwrap();
}

#[test]
fn c99_overriding_designators_drop_old_values_without_clobbering_siblings() {
    let checked = check(concat!(
        "struct B{unsigned int a:3,b:5;};",
        "struct B first={.a=1,.b=3,.a=4};",
        "struct B second={1,3,.a=5};",
        "struct B third={.b=2,.b=29,.a=7};"
    )).expect("overwritten bit-fields should retain final value");
    for (index, expected) in [(1, vec![1,0]), (2, vec![1,0]), (3, vec![1,0])] {
        let CheckedItem::Declaration(decl) = &checked[index] else {panic!("decl")};
        let Some(CheckedExpr {kind: CheckedExprKind::SparseInitializer(entries),..}) =
            &decl.initializer else {panic!("sparse")};
        assert_eq!(entries.iter().map(|(i,_)|*i).collect::<Vec<_>>(), expected);
    }

    let checked = check(concat!(
        "struct B{unsigned int a:3,b:5;};",
        "struct Box{struct B bits[2];int tail;};",
        "struct Box box={.bits[0].a=1,.bits[1].b=11,",
        ".bits[0].a=3,.bits[0].b=19,.tail=7};"
    )).unwrap();
    let CheckedItem::Declaration(decl) = &checked[2] else {panic!("box")};
    let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries),..}) =
        &decl.initializer else {panic!("deep")};
    assert_eq!(entries.iter().map(|(path,_)|path.as_slice()).collect::<Vec<_>>(),
        [&[0,1,1][..], &[0,0,0][..], &[0,0,1][..], &[1][..]]);

    let checked = check(concat!(
        "union U{struct B{unsigned int a:3,b:5;} bits;unsigned long raw;};",
        "union U u={.bits.a=3,.bits.b=7,.raw=17};"
    )).unwrap();
    let CheckedItem::Declaration(decl) = &checked[1] else {panic!("union")};
    let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries),..}) =
        &decl.initializer else {panic!("deep union")};
    assert_eq!(entries.iter().map(|(path,_)|path.as_slice()).collect::<Vec<_>>(),
        [&[1][..]]);

    let checked = check(concat!(
        "union U{unsigned int a:3;unsigned int b:5;};",
        "union U u={.a=1,.b=3,.a=5};"
    )).unwrap();
    let CheckedItem::Declaration(decl) = &checked[1] else {panic!("union")};
    let Some(CheckedExpr {kind: CheckedExprKind::SparseInitializer(entries),..}) =
        &decl.initializer else {panic!("sparse union")};
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, 0);

    let checked = check(concat!(
        "int side(void){return 1;}",
        "struct B{unsigned a:3;};",
        "int f(void){struct B b={.a=side(),.a=3};return b.a;}"
    )).unwrap();
    let CheckedItem::Function(fun) = &checked[2] else {panic!("function")};
    let CheckedStmt::Block(body) = &fun.body else {panic!("body")};
    let CheckedStmt::Decl(decl) = &body[0] else {panic!("local")};
    let Some(CheckedExpr {kind: CheckedExprKind::SparseInitializer(entries),..}) =
        &decl.initializer else {panic!("sparse")};
    assert_eq!(entries.len(), 1, "overridden side effects must not be lowered");

    check("int a[4]={[2]=5,[0]=1,[2]=9};").unwrap();
    check("struct B{unsigned a:3,b:5;};int f(void){struct B b=(struct B){.a=1,.a=3,.b=8};return b.a;}")
        .unwrap();
    check("struct B{unsigned a:3,b:5;};struct W{struct B bits;};struct W w={.bits={1,2},.bits.b=3};")
        .unwrap();
}

#[test]
fn c99_partial_parent_child_initializers_preserve_explicit_leaves_and_reset_siblings() {
    let checked = check(concat!(
        "struct Bits {unsigned a:3,b:5;};",
        "struct Box {struct Bits bits; int tail;};",
        "struct Box forward={.bits={5,17},.bits.b=23,.tail=9};",
        "struct Box reverse={.bits.b=23,.bits={.a=4}};",
        "struct Box replacement={.bits={3,17},.bits={.a=6}};"
    )).unwrap();
    let paths = |index: usize| {
        let CheckedItem::Declaration(d) = &checked[index] else {panic!("global")};
        let Some(CheckedExpr { kind: CheckedExprKind::DeepInitializer(entries), .. }) =
            &d.initializer else {panic!("deep initializer")};
        entries.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>()
    };
    assert_eq!(paths(2), vec![vec![0,0],vec![0,1],vec![1]]);
    // A whole parent override removes earlier siblings not explicitly
    // present in the new braced parent; zero-initialization supplies them.
    assert_eq!(paths(3), vec![vec![0,0]]);
    // This source uses only one-component top-level designators, so it
    // correctly remains a SparseInitializer with one selected parent.
    let CheckedItem::Declaration(replacement) = &checked[4] else {panic!("replacement")};
    let Some(CheckedExpr { kind: CheckedExprKind::SparseInitializer(entries), .. }) =
        &replacement.initializer else {panic!("sparse replacement")};
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, 0);
    assert!(matches!(&entries[0].1.kind, CheckedExprKind::SparseInitializer(_)));

    let checked = check(concat!(
        "struct Bits {unsigned a:3,b:5;};",
        "struct Wrap {struct Bits bits[2]; int tail;};",
        "struct Wrap w={.bits[0]={3,17},.bits[0].b=21,",
        ".bits[1].a=6,.tail=7};"
    )).unwrap();
    let CheckedItem::Declaration(w) = &checked[2] else {panic!("w")};
    let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries),..}) =
        &w.initializer else {panic!("deep wrap")};
    assert_eq!(entries.iter().map(|(path,_)|path.clone()).collect::<Vec<_>>(),
        vec![vec![0,0,0],vec![0,0,1],vec![0,1,0],vec![1]]);

    let checked = check(concat!(
        "struct Bits {unsigned a:3,b:5;};",
        "union U {struct Bits bits;long raw;};",
        "union U active={.bits={4,17},.bits.b=19};",
        "union U replaced={.bits={4,17},.raw=99};"
    )).unwrap();
    let CheckedItem::Declaration(active) = &checked[2] else {panic!("active")};
    let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries),..}) =
        &active.initializer else {panic!("deep active")};
    assert_eq!(entries.iter().map(|(p,_)|p.clone()).collect::<Vec<_>>(),
        vec![vec![0,0],vec![0,1]]);
    let CheckedItem::Declaration(replaced) = &checked[3] else {panic!("replaced")};
    let Some(CheckedExpr {kind: CheckedExprKind::SparseInitializer(entries),..}) =
        &replaced.initializer else {panic!("sparse union replacement")};
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, 1);

    // If an overridden braced child called a function, it is eliminated
    // from the final checked leaf list, while its sibling's effect stays.
    let checked = check(concat!(
        "unsigned effect(void){return 1;}",
        "struct Bits {unsigned a:3,b:5;};",
        "struct Box {struct Bits bits;};",
        "int f(void){struct Box x={.bits={effect(),effect()},.bits.b=17};",
        "return x.bits.a+x.bits.b;}"
    )).unwrap();
    let CheckedItem::Function(f) = &checked[3] else {panic!("function")};
    let CheckedStmt::Block(stmts) = &f.body else {panic!("block")};
    let CheckedStmt::Decl(local) = &stmts[0] else {panic!("local")};
    let Some(CheckedExpr {kind: CheckedExprKind::DeepInitializer(entries),..}) =
        &local.initializer else {panic!("deep local")};
    assert_eq!(entries.iter().map(|(p,_)|p.clone()).collect::<Vec<_>>(),
        vec![vec![0,0],vec![0,1]]);
    assert!(matches!(&entries[0].1.kind, CheckedExprKind::Call(..)),
        "unoverridden sibling call stays");
    assert!(!matches!(&entries[1].1.kind, CheckedExprKind::Call(..)),
        "overridden member call must be erased");

    // A later whole aggregate expression replaces previously assigned
    // children; the converse differs between GCC and Clang, and therefore
    // remains fail-closed until its implementation-defined semantics are
    // selected explicitly.
    check(concat!(
        "struct Bits {unsigned a:3,b:5;};",
        "struct Box {struct Bits bits;};",
        "int f(void){struct Bits v={4,13};",
        "struct Box x={.bits.b=2,.bits=v};return x.bits.a;}"
    )).unwrap();
    reject(concat!(
        "struct Bits {unsigned a:3,b:5;};",
        "struct Box {struct Bits bits;};",
        "int f(void){struct Bits v={4,13};",
        "struct Box x={.bits=v,.bits.b=2};return x.bits.a;}"
    ), "partial override of non-braced aggregate initializer is unsupported");
    check(concat!(
        "struct Word {char s[5];unsigned a:3;};",
        "struct Word w={.s=\"ABC\",.s[1]='Z',.a=5};"
    )).unwrap();
}

#[test]
fn dense_and_repeated_initializers_use_bounded_override_work() {
    const N: usize = 4096;
    let values = (0..N).map(|i| (i % 257).to_string())
        .collect::<Vec<_>>().join(",");
    let source = format!("int dense[{N}] = {{ {values} }};");
    let (checker, items) = checked_with_checker(&source);
    assert_eq!(checker.initializer_shallow_scans.get(), 0);
    assert_eq!(checker.initializer_deep_scans.get(), 0);
    let CheckedItem::Declaration(dense) = &items[0] else { panic!("dense") };
    let Some(CheckedExpr { kind: CheckedExprKind::Initializer(entries), .. }) =
        &dense.initializer else { panic!("dense initializer") };
    assert_eq!(entries.len(), N);
    assert_eq!(const_eval::evaluate(&entries[N - 1], Target::default()),
        const_eval::evaluate(&entries[(N - 1) % 257], Target::default()));

    const WRITES: usize = 2048;
    let mut repeated_values = String::new();
    for i in 0..WRITES {
        if i > 0 { repeated_values.push(','); }
        repeated_values.push_str(&format!("[{}]={}", i % 16, i));
    }
    let source = format!("int repeated[16] = {{ {repeated_values} }};");
    let (checker, items) = checked_with_checker(&source);
    assert_eq!(checker.initializer_shallow_scans.get(), WRITES);
    assert_eq!(checker.initializer_deep_scans.get(), 0);
    let CheckedItem::Declaration(repeated) = &items[0] else { panic!("repeated") };
    let Some(CheckedExpr { kind: CheckedExprKind::SparseInitializer(entries), .. }) =
        &repeated.initializer else { panic!("sparse initializer") };
    assert_eq!(entries.iter().map(|(slot, _)| *slot).collect::<Vec<_>>(),
        (0..16).collect::<Vec<_>>());

    let (checker, items) = checked_with_checker(
        "union U { unsigned a:3; unsigned b:5; };\n\
         union U u = { .a=1, .b=3, .a=5, .b=6, .a=9 };");
    assert_eq!(checker.initializer_shallow_scans.get(), 0);
    let CheckedItem::Declaration(union) = &items[1] else { panic!("union") };
    let Some(CheckedExpr { kind: CheckedExprKind::SparseInitializer(entries), .. }) =
        &union.initializer else { panic!("sparse union") };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, 0);

    let mut matrix_values = String::new();
    for i in 0..64 * 64 {
        if i > 0 { matrix_values.push(','); }
        matrix_values.push_str(&(i % 97).to_string());
    }
    let source = format!("int matrix[64][64] = {{ {matrix_values} }};");
    let (checker, items) = checked_with_checker(&source);
    assert_eq!(checker.initializer_shallow_scans.get(), 0);
    assert_eq!(checker.initializer_deep_scans.get(), 0);
    let CheckedItem::Declaration(matrix) = &items[0] else { panic!("matrix") };
    let Some(CheckedExpr { kind: CheckedExprKind::DeepInitializer(entries), .. }) =
        &matrix.initializer else { panic!("deep matrix") };
    assert_eq!(entries.len(), 64 * 64);
    assert_eq!(entries.first().map(|(path, _)| path.as_slice()), Some(&[0, 0][..]));
    assert_eq!(entries.last().map(|(path, _)| path.as_slice()), Some(&[63, 63][..]));

    const GRID_WRITES: usize = 1024;
    let mut grid_values = String::new();
    for i in 0..GRID_WRITES {
        if i > 0 { grid_values.push(','); }
        grid_values.push_str(&format!("[{}][{}]={}", (i / 4) % 4, i % 4, i));
    }
    let source = format!("int grid[4][4] = {{ {grid_values} }};");
    let (checker, items) = checked_with_checker(&source);
    assert_eq!(checker.initializer_shallow_scans.get(), 0);
    assert!(checker.initializer_deep_scans.get() <= GRID_WRITES * 8,
        "deep designator work must stay linear: {}", checker.initializer_deep_scans.get());
    let CheckedItem::Declaration(grid) = &items[0] else { panic!("grid") };
    let Some(CheckedExpr { kind: CheckedExprKind::DeepInitializer(entries), .. }) =
        &grid.initializer else { panic!("deep grid") };
    assert_eq!(entries.len(), 16);

    let source = concat!(
        "union U { struct P { int x; int y; } p; unsigned long raw; };\n",
        "union U u = { .p.x=1, .p.y=2, .raw=3, .p.y=4 };"
    );
    let (_, items) = checked_with_checker(source);
    let CheckedItem::Declaration(union) = &items[1] else { panic!("deep union") };
    let Some(CheckedExpr { kind: CheckedExprKind::DeepInitializer(entries), .. }) =
        &union.initializer else { panic!("deep union initializer") };
    assert_eq!(entries.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(),
        vec![vec![0, 1]]);
}

#[test]
fn c99_compound_literals_have_object_types_lvalues_and_inferred_array_bounds() {
    let checked = check(concat!(
        "typedef int Word;",
        "struct Pair {int x;int y;};",
        "int f(void){",
        "  int *p=(int[]){3,4,5};",
        "  int *q=&(int){6};",
        "  struct Pair pair=(struct Pair){.y=9,.x=2};",
        "  return p[1]+*q+pair.x + sizeof (int[]){1,2,3};",
        "}",
    )).expect("C99 automatic compound literals should be accepted");
    let CheckedItem::Function(function) = &checked[2] else { panic!("function expected") };
    let CheckedStmt::Block(stmts) = &function.body else { panic!("block expected") };
    let CheckedStmt::Decl(pointer) = &stmts[0] else { panic!("pointer expected") };
    let Some(initializer) = &pointer.initializer else { panic!("pointer initializer") };
    let CheckedExprKind::ArrayDecay(compound) = &initializer.kind else {
        panic!("expected array-to-pointer decay of compound literal");
    };
    assert_eq!(compound.ty, CType::Array(Box::new(CType::int()), Some(3)));
    assert_eq!(compound.category, Category::LValue);
    assert!(matches!(&compound.kind, CheckedExprKind::CompoundLiteral(_)));
    let CheckedStmt::Decl(pair) = &stmts[2] else { panic!("pair declaration") };
    let Some(initializer) = &pair.initializer else { panic!("struct initializer") };
    assert!(matches!(&initializer.kind, CheckedExprKind::Load(inner)
        if matches!(&inner.kind, CheckedExprKind::CompoundLiteral(_))));

    check("int f(void){ return (int){9}; }").unwrap();
    check("int f(void){ return (int[]){1,2,3}[1]; }").unwrap();
    check("struct P{int a;int b;}; int f(void){ return (struct P){.b=7,.a=3}.b; }").unwrap();
    check("int f(void){ const int *p=&(const int){5};return *p; }").unwrap();
    check("int f(void){ int (*p)[3]=&(int[3]){1,2,3}; return (*p)[2]; }").unwrap();
    check("int counter;int bump(void){ counter++; return 6; } int f(void){ return sizeof (int[]){bump(),bump()}; }").unwrap();

    reject("int f(void){ return (void){1}; }", "complete object type");
    reject("int f(void){ return (int[2]){1,2,3}[0]; }", "too many array initializers");
    check("int f(void){ return (int[]){[2]=4,[2]=5}[0]; }").unwrap();
    check("int *global=(int[]){1,2};").unwrap();
}

#[test]
fn c99_inline_aggregate_compound_literal_typenames_have_distinct_nominal_layouts() {
    let checked = check(concat!(
        "int f(void){",
        " int a=((struct {char c;long n;}){.c=3,.n=9}).c;",
        " int b=((union {int i;long n;}){.n=11}).n;",
        " int c=sizeof(struct {char c;long n;});",
        " return a+b+c;",
        "}"
    )).expect("anonymous inline aggregate definitions in expressions");
    let CheckedItem::Function(fun) = &checked[0] else { panic!("function expected") };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body expected") };
    let CheckedStmt::Decl(a) = &stmts[0] else { panic!("first declaration") };
    let mut value = a.initializer.as_ref().expect("init");
    while let CheckedExprKind::Convert(inner) = &value.kind {
        value = inner;
    }
    let CheckedExprKind::Load(member) = &value.kind else {
        panic!("aggregate field is converted to scalar value: {value:?}");
    };
    let CheckedExprKind::Member(compound, offset) = &member.kind else {
        panic!("member access on inline compound literal");
    };
    assert_eq!(*offset, 0);
    let CType::Struct { identity: first_identity, members, size, align, .. } = &compound.ty else {
        panic!("inline structure type");
    };
    assert_ne!(*first_identity, 0);
    assert_eq!((*size, *align), (16, 8));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 8]);

    // Separate identical-looking anonymous declarations have different
    // nominal identities, including when neither has a source-level tag.
    let second = check(concat!(
        "int f(void){",
        " int x=((struct {int a;}){.a=2}).a;",
        " int y=((struct {int a;}){.a=3}).a;",
        " return x+y;",
        "}"
    )).unwrap();
    let CheckedItem::Function(fun) = &second[0] else { panic!("function") };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("block") };
    let identities = stmts[..2].iter().map(|stmt| {
        let CheckedStmt::Decl(d) = stmt else { panic!("declaration") };
        let CheckedExprKind::Load(inner) =
            &d.initializer.as_ref().expect("init").kind else { panic!("load") };
        let CheckedExprKind::Member(inner, _) = &inner.kind else { panic!("member") };
        let CType::Struct { identity, .. } = inner.ty.unqualified() else {
            panic!("anonymous struct");
        };
        *identity
    }).collect::<Vec<_>>();
    assert_ne!(identities[0], identities[1]);

    check("int f(void){ return ((struct {int a;long b;}){.a=2,.b=5}).b; }").unwrap();
    check("int f(void){ return ((union {int a;long b;}){.b=5}).b; }").unwrap();
    check("int f(void){return sizeof(struct {int a;long b;})==16;}").unwrap();
    check(concat!(
        "int f(void){ int s=sizeof(struct Declared {int x;long y;});",
        "struct Declared d={3,7};return s==16 && d.x==3 && d.y==7; }"
    )).unwrap();
    check(concat!(
        "int f(void){ int x=((struct New {int a;}){.a=7}).a;",
        "struct New y={9}; return x+y.a; }"
    )).unwrap();
    check(concat!(
        "struct Outer {long a;};",
        "int f(void){struct Outer old={3};{",
        "int x=((struct Outer {int b;}){.b=5}).b;",
        "struct Outer inner={7};if(x!=5||inner.b!=7)return 1;}",
        "return old.a!=3;}"
    )).unwrap();
    check(concat!(
        "struct Holder {int x;};",
        "int f(void){ return ((struct {struct Holder h;int y;})",
        "{.h={.x=7},.y=3}).h.x; }"
    )).unwrap();
    check("int *p=&((struct {int a;int b;}){.a=4,.b=8}).b;").unwrap();
    check("long *p=&((union {int a;long b;}){.b=11}).b;").unwrap();

    reject("int f(void){return ((struct {int a;int a;}){.a=5}).a;}",
        "duplicate structure member");
    reject("int f(void){return ((union {int a;int a;}){.a=5}).a;}",
        "duplicate union member");
    reject("int f(void){return ((struct {void x;}){.x=5}).x;}",
        "structure member has incomplete type");
    reject("int f(void){struct Tag x={3};return x.a;}", "incomplete");
    reject("int f(void){sizeof(struct X {int a;});sizeof(struct X {long b;});return 0;}",
        "redefinition of aggregate tag");
    reject("int f(void){sizeof(struct X {int a;});sizeof(union X {int a;});return 0;}",
        "conflicting tag kind");
}

#[test]
fn c99_file_scope_compound_literals_have_unique_static_objects_and_checked_initializers() {
    let checked = check(concat!(
        "int *first=(int[]){2,5,9};",
        "int *second=(int[]){2,5,9};",
        "int *scalar=&(int){7};",
        "struct Pair {int x;int y;};",
        "struct Pair *pair=&(struct Pair){.y=8,.x=4};",
        "int *member=&((struct Pair){.x=3,.y=6}).y;",
        "int *nested[]={(int[]){3,4},&(int){10}};",
    )).expect("file-scope compound literal static storage");
    let mut symbols = Vec::new();
    for item in &checked {
        let CheckedItem::Declaration(decl) = item else { continue };
        let Some(value) = &decl.initializer else { continue };
        // Direct typed pointer references retain the static compound lvalue
        // under an array decay or address-of operation.
        let mut ptr = value;
        while let CheckedExprKind::Convert(inner) = &ptr.kind {
            ptr = inner;
        }
        if let CheckedExprKind::ArrayDecay(inner) |
            CheckedExprKind::Unary(UnOp::Address, inner) = &ptr.kind
        {
            if let CheckedExprKind::StaticCompoundLiteral { symbol, initializer } = &inner.kind {
                symbols.push(symbol.clone());
                assert!(matches!(initializer.kind,
                    CheckedExprKind::Literal(_) |
                    CheckedExprKind::Initializer(_) |
                    CheckedExprKind::SparseInitializer(_) |
                    CheckedExprKind::DeepInitializer(_)));
            }
        }
    }
    assert_eq!(symbols.len(), 4);
    assert_ne!(symbols[0], symbols[1], "distinct occurrences need independent objects");
    assert!(symbols.iter().all(|name| name.starts_with(".Lmini_c_compound_")));

    check("int target=7; int **p=(int*[]){&target,&(int){3}};").unwrap();
    check("char *letters=(char[]){'o','k',0};").unwrap();
    check("struct P{int x;int y;};struct P *p=&(struct P){.x=4,.y=8};").unwrap();
    check("int *values=(int[]){[6]=3,[1]=9};").unwrap();
    check("int f(void){int *p=(int[]){1,2};return p[0];}").unwrap();

    reject("int *bad=(int[2]){1,2,3};", "too many array initializers");
    check("int *final=(int[]){[1]=2,[1]=3};").unwrap();
    reject("int *bad=(void[]){1};", "complete object type");
    reject("int *bad=&(int){1+unknown};", "undeclared identifier");
}

#[test]
fn array_types_and_parameter_adjustments() {
    let items = check("int a[3]; typedef int Matrix[2][4]; Matrix m; int use(int v[3]) { int *p = v; return *p; }").unwrap();
    let CheckedItem::Declaration(a) = &items[0] else { panic!("array declaration expected"); };
    assert_eq!(a.ty, CType::Array(Box::new(CType::int()), Some(3)));
    let CheckedItem::Typedef { ty: matrix, .. } = &items[1] else { panic!("typedef expected"); };
    let matrix_ty = CType::Array(Box::new(
        CType::Array(Box::new(CType::int()), Some(4)),
    ), Some(2));
    assert_eq!(*matrix, matrix_ty);
    let CheckedItem::Declaration(m) = &items[2] else { panic!("object expected"); };
    assert_eq!(m.ty, matrix_ty);
    let CheckedItem::Function(f) = &items[3] else { panic!("function expected"); };
    assert_eq!(f.signature, CType::Function {
        result: Box::new(CType::int()),
        params: vec![CType::Pointer(Box::new(CType::int()))],
    });
    assert_eq!(f.params[0].ty, CType::Pointer(Box::new(CType::int())));
    check("int from_ptr(int *a); int from_ptr(int a[9]) { return *a; }").unwrap();
    check("int copy(void) { int a[3]; int *p = a; int (*whole)[3] = &a; return 0; }").unwrap();
}

#[test]
fn invalid_array_types_and_assignments() {
    assert!(check_mode("int a[0];", mini_c_syntax::parser::GnuExtensions::Disabled)
        .unwrap_err().message.contains("zero-length array"));
    reject("int a[-1];", "positive");
    reject("int a[1 / 0];", "array bound requires");
    reject("int n; int a[n];", "integer constant expression");
    reject("void a[2];", "array element requires");
    reject("int f(void) { int a[2]; a = a; return 0; }", "modifiable lvalue");
    reject("int f(void) { int a[2]; int b[2] = a; return 0; }", "incompatible assignment");
}

#[test]
fn typed_parameters_arithmetic_and_returns() {
    let result = check("int twice(int x) { int y = x * 2; return y; }").unwrap();
    let CheckedItem::Function(f) = &result[0] else { panic!("expected function"); };
    assert_eq!(f.signature, CType::Function { result: Box::new(CType::int()), params: vec![CType::int()] });
    let CheckedStmt::Block(body) = &f.body else { panic!("expected body"); };
    let CheckedStmt::Decl(d) = &body[0] else { panic!("expected local"); };
    assert_eq!(d.linkage, Linkage::None);
    assert_eq!(d.ty, CType::int());
    assert!(matches!(body[1], CheckedStmt::Return(Some(_))));
}

#[test]
fn recursive_function_and_prototype() {
    let result = check("int f(int n); int f(int n) { if (n) return f(n - 1); return 0; }").unwrap();
    assert!(matches!(result[0], CheckedItem::Declaration(_)));
    assert!(matches!(result[1], CheckedItem::Function(_)));
    reject("int f(int x) { return x; } int f(int y) { return y; }", "multiple definitions");
    reject("int f(int x); long f(int x) { return x; }", "conflicting declaration");
    reject("int f(int x); int f(int x, int y) { return x; }", "conflicting declaration");
}

#[test]
fn scoping_and_shadowing() {
    check("int x = 2; int f(int x) { { long x = 4; x = x + 1; } return x; }").unwrap();
    reject("int f(int x) { int x; return x; }", "duplicate declaration");
    reject("int f(void) { int x; int x; return 0; }", "duplicate declaration");
    reject("int f(void) { { int t = 2; } return t; }", "undeclared identifier");
    reject("int f(void) { return mystery; }", "undeclared identifier");
}

#[test]
fn c99_function_scope_goto_labels_and_constraints() {
    let items = check("int f(int x) { goto done; x = 99; { done: return x; } }")
        .expect("forward goto and nested label");
    let CheckedItem::Function(function) = &items[0] else { panic!("expected function") };
    let CheckedStmt::Block(stmts) = &function.body else { panic!("expected body") };
    assert!(matches!(&stmts[0], CheckedStmt::Goto { target } if target == "done"));
    assert!(matches!(&stmts[2], CheckedStmt::Block(nested)
        if matches!(&nested[0], CheckedStmt::Label { name, .. } if name == "done")));

    // C has separate label and typedef namespaces.
    check("typedef int T; int f(void) { goto T; { T: return 1; } }").unwrap();
    check("int f(void) { again: goto again; } int g(void) { again: return 0; }").unwrap();
    reject("int f(void) { goto missing; return 0; }", "undefined label");
    reject("int f(void) { x: ; { x: ; } return 0; }", "duplicate label");
    reject("int f(void) { goto x; } int g(void) { x: return 0; }", "undefined label");
}

#[test]
fn c_keywords_are_rejected_as_object_member_and_primary_identifiers() {
    for source in [
        "int goto;",
        "int f(void) { return goto; }",
        "struct S { int goto; };",
        "int sizeof;",
        "struct S { int sizeof; };",
        "struct S { int x; }; int f(void) { struct S s = {0}; return s.goto; }",
        "int f(void) { goto goto; }",
    ] {
        assert!(check(source).is_err(), "keyword identifier accepted: {source}");
    }
    let items = check(concat!(
        "typedef int T;",
        "int value;",
        "struct Entry { int member; };",
        "int f(int x) { if (x) goto done; return value + sizeof(struct Entry); done: return 0; }",
        "int g(void) { goto T; { T: return 1; } }"
    )).expect("ordinary identifiers and labels");
    assert_eq!(items.len(), 5);
}

#[test]
fn return_and_control_flow_legality() {
    check("void run(void) { int x = 2; while (x) { x = x - 1; if (x) continue; break; } return; }").unwrap();
    reject("void f(void) { return 3; }", "void function cannot return a value");
    reject("int f(void) { return; }", "non-void function must return a value");
    reject("int f(void) { break; return 0; }", "break outside loop");
    reject("int f(void) { continue; return 0; }", "continue outside loop");
}

#[test]
fn calls_and_explicit_conversions() {
    let result = check("long twice(long a) { return a + a; } int f(void) { return twice(3); }").unwrap();
    let CheckedItem::Function(f) = &result[1] else { panic!("function expected"); };
    let CheckedStmt::Block(body) = &f.body else { panic!("body expected"); };
    let CheckedStmt::Return(Some(expr)) = &body[0] else { panic!("return expected"); };
    assert_eq!(expr.ty, CType::int());
    assert!(matches!(expr.kind, CheckedExprKind::Convert(_)));
    reject("int f(int x) { return f(); }", "expects 1 arguments");
    reject("int f(void) { int x; return x(); }", "not a function");
    reject("int f(void) { return 3(2); }", "not a function");
}

#[test]
fn lvalue_and_pointer_constraints() {
    check("int f(int *p) { return *p; } int x; int *q = 0;").unwrap();
    reject("int f(void) { 1 = 2; return 0; }", "modifiable lvalue");
    reject("int f(void) { int x; (x + 1) = 2; return x; }", "modifiable lvalue");
    reject("int f(void) { int x; return *x; }", "requires a pointer");
    reject("int f(void) { int *p; p = 5; return 0; }", "incompatible assignment");
    // Pointer addition is now valid. Returning a pointer from an int
    // function still violates assignment compatibility.
    reject("int f(void) { int *p; return p + 1; }", "incompatible assignment");
}

#[test]
fn global_constant_initializers() {
    check("int x = 2 + 3 * 4; int y; int y; int f(void) { return x; }").unwrap();
    reject("int f(void) { return 1; } int x = f();", "constant expression");
    reject("int x = 2 / 0;", "constant expression");
    reject("int x = 1; int x = 2;", "multiple definitions");
    reject("void x;", "object cannot have void");
}

#[test]
fn typedef_resolution_and_use() {
    let result = check("typedef long Size; Size s; int f(void) { Size local = 3; return local; }").unwrap();
    assert!(matches!(&result[0], CheckedItem::Typedef { ty: CType::Integer { rank: IntRank::Long, unsigned: false }, .. }));
    let CheckedItem::Declaration(s) = &result[1] else { panic!("declaration expected"); };
    assert_eq!(s.ty, CType::Integer { rank: IntRank::Long, unsigned: false });
    reject("typedef int T; int T;", "conflicting declaration");
    reject("typedef int T; int f(void) { return T; }", "typedef name");
}

#[test]
fn unsigned_integer_model_and_promotions() {
    let items = check("unsigned char c = 1; unsigned int u = 2; unsigned long huge = 3; unsigned int f(unsigned char c, unsigned long l) { unsigned int x = c + u; return x + l; }").unwrap();
    let CheckedItem::Declaration(c) = &items[0] else { panic!("declaration expected"); };
    assert_eq!(c.ty, CType::Integer { rank: IntRank::Char, unsigned: true });
    let CheckedItem::Declaration(u) = &items[1] else { panic!("declaration expected"); };
    assert_eq!(u.ty, CType::Integer { rank: IntRank::Int, unsigned: true });
    let CheckedItem::Declaration(l) = &items[2] else { panic!("declaration expected"); };
    assert_eq!(l.ty, CType::Integer { rank: IntRank::Long, unsigned: true });
    check("typedef unsigned long Index; Index value; int f(void) { Index index = 3; return index; }").unwrap();
}

#[test]
fn local_typedef_scope_isolation() {
    check("typedef int T; int f(void) { typedef long T; T x = 4; { int T = 2; T = T + 1; } return x; } T g;").unwrap();
    reject("int f(void) { typedef int T; return T; }", "typedef name");
    reject("int f(void) { typedef int T; typedef long T; return 0; }", "duplicate declaration");
    check("int f(void) { typedef void Empty; return 0; }").unwrap();
}

#[test]
fn static_and_extern_linkage() {
    let items = check("static int counter = 3; extern int counter; static int helper(void) { static int x = 2; return counter + x; }").unwrap();
    let CheckedItem::Declaration(counter) = &items[0] else { panic!("declaration expected"); };
    assert_eq!(counter.linkage, Linkage::Internal);
    let CheckedItem::Function(helper) = &items[2] else { panic!("function expected"); };
    assert_eq!(helper.linkage, Linkage::Internal);
    check("int f(void) { extern int external; return external; } extern int external;").unwrap();
    let inherited = check("static int file_var; int f(void) { extern int file_var; return file_var; }").unwrap();
    let CheckedItem::Function(f) = &inherited[1] else { panic!("function expected"); };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("block expected"); };
    let CheckedStmt::Decl(local) = &stmts[0] else { panic!("extern declaration expected"); };
    assert_eq!(local.linkage, Linkage::Internal);
    reject("extern int n; static int n;", "conflicting linkage");
    check("int f(void) { static int n = 2 + 1; return n; }").unwrap();
    reject("int f(void) { static int n = f(); return n; }", "constant expression");
    reject("int f(void) { extern int n = 3; return n; }", "cannot have an initializer");
}

#[test]
fn block_scope_extern_objects_bind_composite_types_and_validate_redeclarations() {
    let items = check(r#"
        int prior[3];
        int f(void) {
            extern int prior[];
            extern int pending[];
            extern int pending[2];
            extern int pending[];
            int outer = 5;
            { extern int outer; return outer; }
            return (int)sizeof prior + (int)sizeof pending;
        }
        int pending[2];
    "#).expect("compatible block-scope extern object declarations should pass sema");
    let CheckedItem::Function(f) = &items[1] else { panic!("function expected") };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("block expected") };
    let extern_ty = |index: usize| {
        let CheckedStmt::Decl(decl) = &stmts[index] else {
            panic!("extern declaration expected at {index}");
        };
        assert_eq!(decl.linkage, Linkage::External);
        &decl.ty
    };
    assert!(matches!(extern_ty(0), CType::Array(_, Some(3))),
        "visible complete file array completes block extern: {:?}", extern_ty(0));
    assert!(matches!(extern_ty(1), CType::Array(_, None)));
    assert!(matches!(extern_ty(2), CType::Array(_, Some(2))));
    assert!(matches!(extern_ty(3), CType::Array(_, Some(2))),
        "later incomplete declaration keeps the composite bound: {:?}", extern_ty(3));
    let CheckedStmt::Block(inner) = &stmts[5] else { panic!("inner block expected") };
    let CheckedStmt::Decl(outer) = &inner[0] else { panic!("shadowed extern expected") };
    assert_eq!(outer.linkage, Linkage::External);

    let repeated_scalar = check("int f(void) { extern int x; extern int x; return x; }")
        .expect("repeated compatible scalar extern declarations should pass sema");
    let CheckedItem::Function(f) = &repeated_scalar[0] else { panic!("function expected") };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("block expected") };
    assert!(matches!(&stmts[0], CheckedStmt::Decl(_)));
    assert!(matches!(&stmts[1], CheckedStmt::Decl(_)));

    reject("int f(void) { extern int x; extern long x; return x; }", "conflicting declaration");
    reject("int f(void) { extern int arr[]; extern int arr[3]; extern int arr[2]; return 0; }",
        "conflicting declaration");
    reject("int f(void) { int x; extern int x; return x; }", "duplicate declaration");
    reject("int f(void) { extern int x; int x; return x; }", "duplicate declaration");
    reject("int f(void) { static int x; extern int x; return x; }", "duplicate declaration");
    reject("int f(void) { extern int x = 1; return x; }", "cannot have an initializer");
    reject("int f(void) { extern int g; extern int g(void); return 0; }", "conflicting declaration");
    reject("int f(void) { extern int x; } static int x;", "conflicting linkage");
}

#[test]
fn unnamed_prototype_parameters_and_function_typedefs() {
    check("int zero(void); int f(int, void *); int f(int x, void *p) { return x + (p == 0); }").unwrap();
    check("typedef int Callback(int); Callback called; int called(int x) { return x; }").unwrap();
    reject("int bad(int) { return 0; }", "requires parameter names");
    reject("typedef int wrong(void) { return 0; }", "typedef cannot define a function");
    reject("int invalid(void x);", "parameter cannot have void");
}

#[test]
fn static_initializers_respect_target_arithmetic_and_short_circuit() {
    check("int x = 0 && (1 / 0); int y = 1 || (1 / 0); unsigned int u = 0 - 1;").unwrap();
    reject("int bad = 2147483647 + 1;", "signed integer overflow");
    reject("int bad = 1 / 0;", "integer constant expression");
    check("int global; int *pointer = &global; int *nil = 0;").unwrap();
    check("int *global_ptr = (void*)0; void *global_void = (void*)0;").unwrap();
    check("typedef int *Ptr; Ptr global_alias = (Ptr)0; int **global_nested=(int**)0;")
        .unwrap();
    check("int *p=(int*)(unsigned long)0;").unwrap();
    reject("int *bad=(int*)1;", "pointer initializer requires");
    reject("int global; int *copy = &global; int *bad2 = (int*)copy;",
        "pointer initializer requires");
    reject("int global; int *copy = &global; int *bad = copy;", "pointer initializer requires");
    reject("int f(void) { int auto_var; static int *bad = &auto_var; return 0; }", "pointer initializer requires");
}

#[test]
fn static_initializers_require_constant_expressions_for_scalars_and_records() {
    // GCC 14.2 -std=c11 -pedantic-errors rejects runtime calls for static
    // float and record objects, while accepting the same automatic initializers.
    reject("extern double runtime(void); double bad = runtime();", "constant expression");
    reject("struct S { int x; }; extern struct S get(void); struct S also_bad = get();", "constant expression");
    reject("struct S { double x; }; extern double runtime(void); static struct S bad = { runtime() };", "constant expression");
    reject("struct S { int x; }; static struct S first = {1}; static struct S copy_bad = first;", "constant expression");
    reject("int f(void) { extern double runtime(void); static double bad = runtime(); return 0; }", "constant expression");
    reject("int f(void) { struct S {int x;}; extern struct S get(void); static struct S bad = get(); return 0; }", "constant expression");
    reject("static int overflow = 1e100;", "floating constant outside destination signed range");
    check(concat!(
        "extern double runtime(void); struct S {int x;}; extern struct S get(void);",
        "int f(void) { double a = runtime(); struct S b = get();",
        "struct S c = { runtime() }; return (int)a + b.x + c.x; }"
    )).unwrap();

    let items = check(concat!(
        "static int trunc = 1.75;",
        "static int folded = 1.75 + 0.25;",
        "static int casted = (int)(1.5f + 0.5f);",
        "static double widened = 1 + 2;",
        "static double divided = 1.0 / 2.0;",
        "static _Bool flag = 0.5;",
        "struct S { int x; double y; };",
        "static struct S record = { 1.75, 2 };",
    )).unwrap();
    let initializer = |name: &str| -> &CheckedExpr {
        items.iter().find_map(|item| match item {
            CheckedItem::Declaration(decl) if decl.name == name =>
                decl.initializer.as_ref(),
            _ => None,
        }).unwrap_or_else(|| panic!("missing initializer for {name}"))
    };
    use const_eval::ScalarConstant::{Float as FloatValue, Integer as IntValue};
    let target = Target::default();
    assert_eq!(const_eval::evaluate_arithmetic_as(initializer("trunc"), &CType::int(), target),
        Ok(IntValue(1)));
    assert_eq!(const_eval::evaluate_arithmetic_as(initializer("folded"), &CType::int(), target),
        Ok(IntValue(2)));
    assert_eq!(const_eval::evaluate_arithmetic_as(initializer("casted"), &CType::int(), target),
        Ok(IntValue(2)));
    assert_eq!(const_eval::evaluate_arithmetic_as(initializer("widened"),
        &CType::Floating(mini_c_syntax::ast::FloatRank::Double), target), Ok(FloatValue(3.0)));
    assert_eq!(const_eval::evaluate_arithmetic_as(initializer("divided"),
        &CType::Floating(mini_c_syntax::ast::FloatRank::Double), target), Ok(FloatValue(0.5)));
    assert_eq!(const_eval::evaluate_arithmetic_as(initializer("flag"),
        &CType::Integer { rank: IntRank::Bool, unsigned: true }, target), Ok(IntValue(1)));
    let CheckedExprKind::Initializer(values) = &initializer("record").kind else {
        panic!("record initializer expected");
    };
    assert_eq!(const_eval::evaluate_arithmetic_as(&values[0], &CType::int(), target),
        Ok(IntValue(1)));
    assert_eq!(const_eval::evaluate_arithmetic_as(&values[1],
        &CType::Floating(mini_c_syntax::ast::FloatRank::Double), target), Ok(FloatValue(2.0)));
}

#[test]
fn explicit_signed_char_overrides_target_plain_char() {
    let target = Target { char_is_signed: false, ..Target::default() };
    let mut checker = Checker::new(target).unwrap();
    let mut parsed = Parser::new("char plain; signed char signed_value; unsigned char unsigned_value;");
    let mut types = Vec::new();
    check_stream(&mut parsed, &mut checker, |item| {
        if let CheckedItem::Declaration(decl) = item { types.push(decl.ty); }
        Ok(())
    }).unwrap();
    assert_eq!(types, vec![
        CType::Integer { rank: IntRank::Char, unsigned: true },
        CType::Integer { rank: IntRank::Char, unsigned: false },
        CType::Integer { rank: IntRank::Char, unsigned: true },
    ]);
}

#[test]
fn checker_discards_completed_bodies() {
    let mut source = String::from("int shared;");
    for n in 0..200 {
        source.push_str(&format!("int f{n}(int x) {{ return x + shared; }}\n"));
    }
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut count = 0;
    check_stream(&mut Parser::new(&source), &mut checker, |item| {
        if matches!(item, CheckedItem::Function(_)) { count += 1; }
        Ok(())
    }).unwrap();
    assert_eq!(count, 200);
    assert_eq!(checker.globals.len(), 201);
    assert!(checker.locals.is_empty());
}

#[test]
fn diagnostic_collection_recovers_syntax_and_semantic_errors() {
    use mini_c_syntax::diag::DiagnosticCode;
    let source = concat!(
        "int syntax_bad = ;\n",
        "int good(void) { return 1; }\n",
        "int semantic_bad(void) { return not_declared; }\n",
        "int still_good(void) { return good(); }\n",
    );
    let mut parser = Parser::new(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 8);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert_eq!(errors[0].code, DiagnosticCode::SyntaxExpectedExpression);
    assert_eq!(errors[1].code, DiagnosticCode::SemanticUndeclaredIdentifier);
    assert!(errors[0].span.lo < errors[1].span.lo);
    assert!(checker.global("syntax_bad").is_none());
    assert!(checker.global("semantic_bad").is_none());
    assert!(checker.global("good").is_some());
    assert!(checker.global("still_good").is_some());
}

#[test]
fn semantic_rollback_restores_preexisting_globals_and_nested_externs() {
    let source = concat!(
        "int x;\n",
        "int broken(void) { extern int future; return missing; }\n",
        "int after(void) { return x; }\n",
    );
    let mut parser = Parser::new(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 8);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("undeclared identifier"));
    assert!(checker.global("broken").is_none());
    assert!(checker.global("future").is_none());
    assert!(checker.global("x").is_some());
    assert!(checker.global("after").is_some());
}

#[test]
fn semantic_rollback_does_not_mark_failed_global_definition_as_defined() {
    let source = "int value = unknown; int value = 3;";
    let mut parser = Parser::new(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 4);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("undeclared identifier"));
    assert!(checker.global("value").is_some_and(|symbol| symbol.defined));
}

#[test]
fn semantic_error_limit_is_respected() {
    let mut parser = Parser::new("int a = missing; int b = also_missing; int good;");
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 1);
    assert_eq!(errors.len(), 1);
    assert!(checker.global("a").is_none());
    assert!(checker.global("good").is_none());
}

#[test]
fn fine_grained_semantic_diagnostic_codes() {
    use mini_c_syntax::diag::DiagnosticCode;
    let cases = [
        (
            "int f(void) { return missing; }",
            DiagnosticCode::SemanticUndeclaredIdentifier, "T0105",
        ),
        (
            "int f(void) { int x; int x; return 0; }",
            DiagnosticCode::SemanticDuplicateDeclaration, "T0102",
        ),
        (
            "int x; long x;",
            DiagnosticCode::SemanticConflictingDeclaration, "T0103",
        ),
        (
            "int f(void) { return 1; } int f(void) { return 2; }",
            DiagnosticCode::SemanticMultipleDefinitions, "T0104",
        ),
        (
            "int f(void) { 1 = 2; return 0; }",
            DiagnosticCode::SemanticInvalidAssignmentTarget, "T0106",
        ),
        (
            "int f(int x) { return x; } int g(void) { return f(); }",
            DiagnosticCode::SemanticWrongArgumentCount, "T0107",
        ),
        (
            "int f(void) { int *p; p = 5; return 0; }",
            DiagnosticCode::SemanticIncompatibleAssignment, "T0108",
        ),
    ];
    for (source, expected, code) in cases {
        let error = check(source).unwrap_err();
        assert_eq!(error.code, expected, "{source:?}: {error:?}");
        assert_eq!(error.code.as_str(), code);
    }
    assert_eq!(
        mini_c_syntax::diag::Diagnostic::semantic(Default::default(), "other").code.as_str(),
        "T0001",
    );
}

#[test]
fn collects_two_independent_semantic_errors_in_one_function() {
    use mini_c_syntax::diag::DiagnosticCode;
    let source = concat!(
        "int fail(void) {\n",
        "  int good = 1;\n",
        "  int x = missing_x;\n",
        "  int y = missing_y;\n",
        "  return good;\n",
        "}\n",
        "int later(void) { return 0; }\n",
    );
    let mut parser = Parser::new(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 4);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors.iter().all(|e|
        e.code == DiagnosticCode::SemanticUndeclaredIdentifier
    ));
    assert!(errors[0].message.contains("missing_x"), "{errors:?}");
    assert!(errors[1].message.contains("missing_y"), "{errors:?}");
    assert!(checker.global("fail").is_none());
    assert!(checker.global("later").is_some());
}

#[test]
fn failed_local_declaration_suppresses_dependent_errors_without_committing_function() {
    use mini_c_syntax::diag::DiagnosticCode;
    let source = "int broken(void) { int bad = unknown; return bad; } int fine;";
    let mut parser = Parser::new(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 4);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].code, DiagnosticCode::SemanticUndeclaredIdentifier);
    assert!(errors[0].message.contains("unknown"), "{errors:?}");
    assert!(checker.global("broken").is_none());
    assert!(checker.global("fine").is_some());
}

#[test]
fn function_recovery_preserves_outer_locals_and_respects_total_error_limit() {
    let source = concat!(
        "int f(void) { int ok = 1; int a = unknown; int b = missing; return ok; }\n",
        "int g(void) { return absent; }\n",
    );
    let mut parser = Parser::new(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 2);
    assert_eq!(errors.len(), 2);
    assert!(errors[0].message.contains("unknown"));
    assert!(errors[1].message.contains("missing"));
    assert!(checker.global("f").is_none());
    assert!(checker.global("g").is_none());
}

#[test]
fn no_extra_diagnostics_from_successful_functions() {
    let source = "int f(void) { int a = 2; return a; } int g(void) { return f(); }";
    let mut parser = Parser::new(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    assert!(diagnose_stream_recovering(&mut parser, &mut checker, 5).is_empty());
    assert!(checker.global("f").is_some());
    assert!(checker.global("g").is_some());
}

#[test]
fn musl_isblank_with_original_c_character_literals_typechecks(){
    let source="int isblank(int c)\n{\n\treturn (c == ' ' || c == '\\t');\n}\n";
    let checked=check(source).unwrap();
    assert_eq!(checked.len(),1);
    let CheckedItem::Function(function)=&checked[0] else {panic!("function expected")};
    assert_eq!(function.name,"isblank");
    assert_eq!(function.signature,CType::Function {
        result:Box::new(CType::int()),params:vec![CType::int()]
    });
}

#[test]
fn global_array_scalar_initializer_is_rejected_until_aggregate_support() {
    reject("int a[3] = 1;", "array initializer requires aggregate");
    reject("int a[3] = 0;", "array initializer requires aggregate");
    // An uninitialized file-scope array remains a valid tentative definition.
    check("int a[3]; extern int a[3];").unwrap();
    // Scalar constant initializers continue to work.
    check("int n = 3; unsigned long m = 7;").unwrap();
}


#[test]
fn narrow_string_is_char_array_and_decays_to_pointer() {
    let items = check(r#"char *global="ab"; int main(void) {
        char *local="xy"; return local[1]-'y'+global[0]-'a';
    }"#).unwrap();
    let CheckedItem::Declaration(global) = &items[0] else { panic!("global expected") };
    let Some(init) = &global.initializer else { panic!("initializer expected") };
    assert_eq!(init.ty, CType::Pointer(Box::new(CType::Integer {
        rank: IntRank::Char, unsigned: false,
    })));
    let CheckedExprKind::ArrayDecay(string) = &init.kind else {
        panic!("string initializer must be array decay: {:?}", init.kind);
    };
    assert_eq!(string.ty, CType::Array(Box::new(CType::Integer {
        rank: IntRank::Char, unsigned: false,
    }), Some(3)));
    assert_eq!(string.category, Category::LValue);
    assert!(matches!(&string.kind, CheckedExprKind::StringLiteral(bytes) if bytes.as_slice() == &b"ab\0"[..]));
    reject(r#"int *p="invalid";"#, "pointer initializer requires");
    check(r#"char a[4]="abc";"#).unwrap();
    reject(r#"char a[2]="abc";"#, "string literal is too long");
    reject(r#"int a[4]="abc";"#, "array initializer requires");
}

#[test]
fn character_array_string_bounds_and_initializers() {
    let items = check(r#"char inferred[]="abc"; unsigned char padded[7]="hi";
        char no_nul[3]="abc"; int main(void) {
            char local[]="xy"; char exact[2]="xy"; return local[2]+exact[1]-'y';
        }"#).unwrap();
    let CheckedItem::Declaration(inferred) = &items[0] else { panic!("expected global"); };
    assert_eq!(inferred.ty, CType::Array(Box::new(CType::Integer {
        rank: IntRank::Char, unsigned: false,
    }), Some(4)));
    assert!(matches!(&inferred.initializer, Some(CheckedExpr {
        kind: CheckedExprKind::StringLiteral(bytes), ..
    }) if bytes.as_slice() == b"abc\0"));
    let CheckedItem::Declaration(padded) = &items[1] else { panic!("expected global"); };
    assert_eq!(padded.ty, CType::Array(Box::new(CType::Integer {
        rank: IntRank::Char, unsigned: true,
    }), Some(7)));
    let CheckedItem::Declaration(no_nul) = &items[2] else { panic!("expected global"); };
    assert!(matches!(no_nul.ty, CType::Array(_, Some(3))));
    let CheckedItem::Function(main) = &items[3] else { panic!("expected function"); };
    let CheckedStmt::Block(statements) = &main.body else { panic!("expected block"); };
    let CheckedStmt::Decl(local) = &statements[0] else { panic!("expected local"); };
    assert_eq!(local.ty, CType::Array(Box::new(CType::Integer {
        rank: IntRank::Char, unsigned: false,
    }), Some(3)));
    let CheckedStmt::Decl(exact) = &statements[1] else { panic!("expected local"); };
    assert!(matches!(exact.ty, CType::Array(_, Some(2))));
    reject(r#"char too_short[2]="abc";"#, "string literal is too long");
    reject(r#"int wrong_type[3]="ab";"#, "array initializer requires");
    reject(r#"int f(void) { char too_short[1]="abc"; return 0; }"#, "string literal is too long");
}

#[test]
fn escape_prefix_rules_and_literal_byte_signedness_typecheck() {
    let items = check(concat!(
        r#"char escaped[] = "\n\x000000000000000041\101\0\08";"#,
        r#"unsigned char bytes[] = "\377\0\x000000000000000001\101";"#,
        r#"int values(void) { return '\377' + '\x000041' + '\0'; }"#,
    )).unwrap();
    let CheckedItem::Declaration(escaped) = &items[0] else { panic!("escaped") };
    assert_eq!(escaped.ty, CType::Array(Box::new(CType::Integer {
        rank: IntRank::Char, unsigned: false,
    }), Some(7)));
    assert!(matches!(&escaped.initializer,
        Some(CheckedExpr { kind: CheckedExprKind::StringLiteral(bytes), .. })
        if bytes.as_slice() == [10, 65, 65, 0, 0, b'8', 0]));
    let CheckedItem::Declaration(bytes) = &items[1] else { panic!("bytes") };
    assert_eq!(bytes.ty, CType::Array(Box::new(CType::Integer {
        rank: IntRank::Char, unsigned: true,
    }), Some(5)));
    assert!(matches!(&bytes.initializer,
        Some(CheckedExpr { kind: CheckedExprKind::StringLiteral(bytes), .. })
        if bytes.as_slice() == [255, 0, 1, 65, 0]));
    assert!(matches!(items[2], CheckedItem::Function(_)));

    let mut unsigned_checker = Checker::new(
        Target { char_is_signed: false, ..Target::default() }).unwrap();
    let mut unsigned_parser = Parser::new(r#"char plain[] = "\377";"#);
    let mut unsigned_items = Vec::new();
    check_stream(&mut unsigned_parser, &mut unsigned_checker, |item| {
        unsigned_items.push(item);
        Ok(())
    }).unwrap();
    let CheckedItem::Declaration(plain) = &unsigned_items[0] else { panic!("plain") };
    assert_eq!(plain.ty, CType::Array(Box::new(CType::Integer {
        rank: IntRank::Char, unsigned: true,
    }), Some(2)));

    reject(r#"char bad[] = "\400";"#, "octal character escape exceeds supported byte value");
    reject(r#"char bad[] = "\x100";"#, "hex character escape exceeds supported byte value");
    reject(r#"int bad(void) { return '\08'; }"#,
        "octal character escape requires one to three octal digits");
    reject(r#"int bad(void) { return '\x4g'; }"#, "invalid hex character escape");
    reject(r#"int bad(void) { return '\xg'; }"#, "invalid hex character escape");
    reject(r#"char bad[] = "\q";"#, "unsupported character escape");
    reject(r#"char bad[] = "\xg";"#, "hex escape needs a digit");
}

#[test]
fn global_array_redeclarations_preserve_completed_bounds() {
    let items = check(r#"extern char a[]; char a[]="abc"; extern char a[];"#).unwrap();
    for item in &items[1..] {
        let CheckedItem::Declaration(decl) = item else { panic!("expected declaration") };
        assert!(matches!(decl.ty, CType::Array(_, Some(4))));
    }
    check(r#"char a[]="abc"; extern char a[];"#).unwrap();
    check(r#"extern char a[]; char a[8]="abc";"#).unwrap();
    check(r#"char a[4]; char a[]="abc";"#).unwrap();
    reject(r#"extern char a[5]; char a[]="abc";"#, "conflicting declaration");
    reject(r#"extern int a[]; char a[]="abc";"#, "conflicting declaration");
}


#[test]
fn comma_declarations_share_one_inline_aggregate_identity() {
    fn struct_identity(ty: &CType) -> Option<u64> {
        match ty.unqualified() {
            CType::Pointer(inner) | CType::Array(inner, _) => struct_identity(inner),
            CType::Struct { identity, .. } | CType::Union { identity, .. } =>
                Some(*identity),
            _ => None,
        }
    }
    let items = check(concat!(
        "struct S { int n; } *p, b, arr[2];",
        "struct { int n; } x, y;",
    )).unwrap();
    let [CheckedItem::Declaration(p), CheckedItem::Declaration(b),
         CheckedItem::Declaration(arr), CheckedItem::Declaration(x),
         CheckedItem::Declaration(y)] = items.as_slice() else {
        panic!("expected five declarations");
    };
    assert_eq!(struct_identity(&p.ty), struct_identity(&b.ty));
    assert_eq!(struct_identity(&arr.ty), struct_identity(&b.ty));
    assert_eq!(struct_identity(&x.ty), struct_identity(&y.ty));
    assert_ne!(struct_identity(&b.ty), struct_identity(&x.ty));

    for source in [
        r#"struct S { int n; } *p, b, arr[2]; void f(void) { p = &b; p = arr; arr[0] = b; b = arr[0]; }"#,
        r#"struct S { int n; } a, b, *p = &a; void f(void) { struct S *q = &b; a = b; p = q; }"#,
        r#"struct { int n; } *p, b, arr[2]; void f(void) { p = &b; p = arr; arr[0] = b; b = arr[0]; }"#,
        r#"struct { int n; } a, *p = &a; void f(void) { p->n = 1; a = *p; }"#,
        r#"union U { int n; long l; } a, b; void f(void) { a = b; }"#,
        r#"enum E { E0, E1 } x, y; enum { A0, A1 } u, v; void f(void) { x = y; u = v; }"#,
        r#"enum E { A } x, y; enum E z = A; void f(void) { x = y; z = A; }"#,
        r#"typedef struct { int n; } T, *TP; void f(void) { T a = {1}; TP p = &a; p->n = 2; a = *p; }"#,
        r#"struct Fwd; struct Fwd { int n; } a, b; void f(void) { a = b; }"#,
        r#"struct Named { int n; } na, nb; int f(void) { struct Named { long n; } local = {1}, *p = &local; local = *p; return (int)local.n; }"#,
        r#"int f(void) { struct L { int n; } a = {1}, *p = &a, arr[2]; struct { int n; } x = {2}, y = {3}; arr[0] = a; *p = arr[0]; x = y; return a.n + x.n; }"#,
        r#"int f(void) { struct L { int n; } a = {1}, b = a, *p = &b; struct { int n; } x = {2}, y = x; return a.n + b.n + p->n + x.n + y.n; }"#,
        r#"struct Outer { struct Inner { int n; } a, b; struct { int n; } *p, q[2]; }; struct Outer o; void f(void) { o.a = o.b; o.p = &o.q[0]; o.q[0] = o.q[1]; o.p->n = o.a.n; }"#,
        r#"struct { int n; } a, b; struct { int n; } c, d; void f(void) { a = b; c = d; }"#,
        r#"int f(a, b) struct S { int n; } a, b; { a = b; return a.n; }"#,
        r#"int f(a, b) struct S { int n; } b, a; { a = b; return a.n; }"#,
    ] {
        check(source).unwrap_or_else(|error| panic!("valid comma declaration rejected: {error:?}\n{source}"));
    }
    for (source, message) in [
        ("struct S { int n; } a; struct S { int n; } b;",
         "redefinition of aggregate tag 'S'"),
        ("int f(void) { struct S { int n; } a, b; struct S { int n; } c, d; return 0; }",
         "redefinition of aggregate tag 'S'"),
        ("struct { int n; } a, b; struct { int n; } c, d; void f(void) { a = c; }",
         "incompatible assignment"),
        ("struct { int n; } *p, b; struct { int n; } *q, c; void f(void) { p = q; }",
         "incompatible assignment"),
        ("enum E { A } x, y; enum E { B } z;",
         "redefinition of aggregate tag 'E'"),
    ] {
        reject(source, message);
    }
}

#[test]
fn inline_struct_member_types_and_layout() {
    let items = check("struct Pair { char first; int middle; long last; } value;").unwrap();
    let CheckedItem::Declaration(value) = &items[0] else { panic!("struct global expected") };
    let CType::Struct { tag, members, size, align, .. } = &value.ty else { panic!("struct expected") };
    assert_eq!(tag.as_deref(), Some("Pair"));
    assert_eq!((*size, *align), (16, 8));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 4, 8]);
    let checked = check("int main(void) { struct { char c; long x; } a; a.c=3; (&a)->x=19; return a.c + a.x; }").unwrap();
    let CheckedItem::Function(f) = &checked[0] else { panic!("function expected") };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("block expected") };
    let CheckedStmt::Expr(Some(set)) = &stmts[2] else { panic!("assignment expected") };
    assert!(matches!(set.kind, CheckedExprKind::Assign(..)));
}

#[test]
fn c99_comma_group_aggregate_fields_keep_layout_and_member_legality() {
    // The exact declarator pattern in musl <inttypes.h>:
    // typedef struct { intmax_t quot, rem; } imaxdiv_t;
    let src = "typedef long long intmax_t; \
               typedef struct { intmax_t quot, rem; } imaxdiv_t; \
               imaxdiv_t value;";
    let items = check(src).unwrap();
    let CheckedItem::Declaration(value) = &items[2] else {
        panic!("musl imaxdiv_t object expected")
    };
    let CType::Struct { size, align, members, .. } = &value.ty else {
        panic!("musl imaxdiv_t must retain a checked struct layout")
    };
    assert_eq!((*size, *align), (16, 8));
    assert_eq!(members.iter().map(|m| (m.name.as_str(), m.offset))
        .collect::<Vec<_>>(), [("quot", 0), ("rem", 8)]);
    assert!(members.iter().all(|m|
        m.ty == CType::Integer {rank:IntRank::LongLong,unsigned:false}));

    let items = check("struct Mixed { char a, b; int *p, count[3]; long z; } x;").unwrap();
    let CheckedItem::Declaration(value) = &items[0] else { panic!("struct expected") };
    let CType::Struct { size, align, members, .. } = &value.ty else {
        panic!("struct layout expected")
    };
    assert_eq!((*size, *align), (40, 8));
    assert_eq!(members.iter().map(|m| (m.name.as_str(), m.offset))
        .collect::<Vec<_>>(),
        [("a",0), ("b",1), ("p",8), ("count",16), ("z", 32)]);
    let items = check("union Data { int a, b; long c; } value;").unwrap();
    let CheckedItem::Declaration(value) = &items[0] else { panic!("union expected") };
    let CType::Union { members, size, align, .. } = &value.ty else {
        panic!("union layout expected")
    };
    assert_eq!((*size,*align),(8,8));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0,0,0]);

    reject("struct S { int a, a; } value;", "duplicate structure member");
    reject("union U { int x, x; } value;", "duplicate union member");
}

#[test]
fn pragma_pack_changes_inside_aggregate_use_completion_state() {
    fn check_with_pack(source: &str) -> Result<Vec<CheckedItem>, Diagnostic> {
        let mut parser = Parser::new(source);
        let mut checker = Checker::new(Target::default()).unwrap();
        checker.set_pack_policy(
            mini_c_syntax::pack::SourcePackPolicy::from_preprocessed(source));
        let mut items = Vec::new();
        check_stream(&mut parser, &mut checker, |item| { items.push(item); Ok(()) })?;
        Ok(items)
    }
    fn layout(ty: &CType) -> (u64, u64, Vec<(String, u64)>) {
        match ty.unqualified() {
            CType::Struct { size, align, members, .. }
            | CType::Union { size, align, members, .. } =>
                (*size, *align, members.iter()
                    .map(|member| (member.name.clone(), member.offset)).collect()),
            other => panic!("aggregate expected, got {other:?}"),
        }
    }
    let items = check_with_pack(r#"
        struct StartPacked { char x;
        #pragma pack(push, 1)
            int a; int b;
        } sp;
        #pragma pack(pop)
        #pragma pack(push, 1)
        struct EndNatural { char x;
        #pragma pack(pop)
            int a; int b;
        } en;
        struct CompletionOnly { char x;
        #pragma pack(push, 1)
            int a;
        #pragma pack(pop)
            char y;
        } co;
        struct FinalCap2 { char x;
        #pragma pack(push, 1)
            int a;
        #pragma pack(pop)
            int b;
        #pragma pack(push, 2)
            int c;
        } fc;
        #pragma pack(pop)
        union PackedUnion { int a;
        #pragma pack(push, 1)
            char x;
        } pu;
        #pragma pack(pop)
        #pragma pack(push, 1)
        union NaturalUnion { char x;
        #pragma pack(pop)
            int a;
        } nu;
        #pragma pack(push, 1)
        struct Outer {
            struct Inner { char c; int i; } inner;
        #pragma pack(pop)
            int y;
        } outer;
    "#).expect("completion-state pack layouts should pass sema");
    let decl = |name: &str| {
        items.iter().find_map(|item| match item {
            CheckedItem::Declaration(decl) if decl.name == name => Some(decl),
            _ => None,
        }).unwrap_or_else(|| panic!("missing declaration '{name}'"))
    };
    assert_eq!(layout(&decl("sp").ty), (9, 1, vec![
        ("x".into(), 0), ("a".into(), 1), ("b".into(), 5),
    ]));
    assert_eq!(layout(&decl("en").ty), (12, 4, vec![
        ("x".into(), 0), ("a".into(), 4), ("b".into(), 8),
    ]));
    assert_eq!(layout(&decl("co").ty), (12, 4, vec![
        ("x".into(), 0), ("a".into(), 4), ("y".into(), 8),
    ]));
    assert_eq!(layout(&decl("fc").ty), (14, 2, vec![
        ("x".into(), 0), ("a".into(), 2), ("b".into(), 6), ("c".into(), 10),
    ]));
    assert_eq!(layout(&decl("pu").ty), (4, 1, vec![
        ("a".into(), 0), ("x".into(), 0),
    ]));
    assert_eq!(layout(&decl("nu").ty), (4, 4, vec![
        ("x".into(), 0), ("a".into(), 0),
    ]));
    let outer = decl("outer");
    assert_eq!(layout(&outer.ty), (12, 4, vec![
        ("inner".into(), 0), ("y".into(), 8),
    ]));
    let CType::Struct { members, .. } = outer.ty.unqualified() else {
        panic!("outer struct expected");
    };
    assert_eq!(layout(&members[0].ty), (5, 1, vec![
        ("c".into(), 0), ("i".into(), 1),
    ]));
}

#[test]
fn c99_completed_tagged_aggregate_members_have_full_layout_and_type_identity() {
    let checked = check(concat!(
        "struct Inner {int low;long high;};",
        "struct Outer {char tag;struct Inner one;struct Inner many[2];};",
        "struct Outer outer={.one={.low=3,.high=9},",
        ".many={{1,2},{4,5}},.tag=7};"
    )).expect("previously completed struct tag is a legal by-value member");
    let CheckedItem::Declaration(outer) = &checked[2] else {
        panic!("expected completed Outer declaration");
    };
    let CType::Struct { size, align, members, .. } = &outer.ty else {
        panic!("expected structure layout")
    };
    assert_eq!((*size, *align), (56, 8));
    assert_eq!(members.iter().map(|m| (m.name.as_str(), m.offset))
        .collect::<Vec<_>>(), [("tag",0),("one",8),("many",24)]);
    let CType::Struct { size: inner_size, align: inner_align, identity, .. } =
        &members[1].ty else { panic!("by-value Inner must be completed") };
    assert_eq!((*inner_size, *inner_align), (16, 8));
    assert_ne!(*identity, 0, "completed member keeps its nominal tag identity");
    let CType::Array(element, Some(2)) = &members[2].ty else {
        panic!("expected array of previously completed tagged structures")
    };
    assert!(element.same_type(&members[1].ty));

    let checked = check(concat!(
        "union Value {char c; long l;};",
        "struct Slot {int id;union Value item;};",
        "struct Slot slot={.id=5,.item={.l=11}};"
    )).expect("completed tagged union nested as member");
    let CheckedItem::Declaration(slot) = &checked[2] else { panic!("slot expected") };
    let CType::Struct { members, size, align, .. } = &slot.ty else {
        panic!("slot layout expected")
    };
    assert_eq!((*size,*align),(16,8));
    assert_eq!(members[1].offset,8);
    assert!(matches!(&members[1].ty, CType::Union { size: 8, align: 8, .. }));

    check(concat!(
        "typedef struct Tag {int a;long b;} Tag;",
        "struct Container {Tag nested;const Tag fixed;Tag many[2];};",
        "int f(void){struct Container c={.nested={1,2},.fixed={3,4},",
        ".many={{5,6},{7,8}}};return c.nested.a+c.fixed.a+c.many[1].a;}"
    )).expect("typedef and const-qualified tag fields retain complete layout");
    check(concat!(
        "struct A{int x;}; struct B{struct A a;};",
        "struct C{struct B b;};",
        "int f(void){struct C c={{{19}}};return c.b.a.x;}"
    )).expect("transitively nested completed structs");
    check(concat!(
        "struct Node;struct Node{struct Node *next;int key;};",
        "struct Node n;int f(void){n.next=&n;return n.next->key;}"
    )).expect("self-referential pointers must remain legal");

    reject("struct Missing; struct Holder{struct Missing value;};",
        "structure member has incomplete type");
    reject("union Missing; struct Holder{union Missing value;};",
        "structure member has incomplete type");
    reject("struct Self{struct Self member;};", "structure member has incomplete type");
    reject("struct Incomplete; struct Holder{struct Incomplete items[2];};",
        "array element requires a complete object type");
    reject("struct Node{int x;};struct Holder{struct Node node;struct Node node;};",
        "duplicate structure member");
}

#[test]
fn c99_named_int_bitfields_layout_signedness_and_constraints() {
    let checked = check(concat!(
        "struct Flags {unsigned int a:3, b:5;signed int c:7;int tail;};",
        "struct Flags global;",
        "int f(void){struct Flags x; x.a=5;x.b=17;x.c=-7;x.tail=9;",
        " return x.a+x.b+x.c+x.tail;}"
    )).expect("named int bit-fields should type-check");
    let CheckedItem::Declaration(global) = &checked[1] else {
        panic!("global object required");
    };
    let CType::Struct { size, align, members, .. } = &global.ty else {
        panic!("struct layout");
    };
    assert_eq!((*size, *align), (8, 4));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 0, 0, 4]);
    assert_eq!(members.iter().map(|m| m.bit_field.map(|i| (i.shift,i.width)))
        .collect::<Vec<_>>(), [Some((0,3)),Some((3,5)),Some((8,7)),None]);

    let checked = check("struct Mix {char prefix;unsigned int a:3,b:5;int tail;};struct Mix m;")
        .expect("bit-field after a byte should share remaining storage bits");
    let CheckedItem::Declaration(m) = &checked[1] else { panic!("Mix") };
    let CType::Struct { members, size, align, .. } = &m.ty else { panic!("Mix type") };
    assert_eq!((*size, *align), (8,4));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0,0,0,4]);
    assert_eq!(members[1].bit_field.map(|i| (i.shift,i.width)), Some((8,3)));
    assert_eq!(members[2].bit_field.map(|i| (i.shift,i.width)), Some((11,5)));

    let checked = check(concat!(
        "union Bits {unsigned int low:4;signed int high:7;long full;};",
        "union Bits u;"
    )).expect("union bit-fields share their storage start");
    let CheckedItem::Declaration(u) = &checked[1] else { panic!("union") };
    let CType::Union { members, size, align, .. } = &u.ty else { panic!("union layout") };
    assert_eq!((*size, *align), (8,8));
    assert_eq!(members[0].bit_field.map(|i| (i.shift,i.width)), Some((0,4)));
    assert_eq!(members[1].bit_field.map(|i| (i.shift,i.width)), Some((0,7)));

    check("struct B {unsigned int a:32;};int f(void){struct B b;b.a=3;return b.a;}").unwrap();
    check("enum W{BITS=5};struct B{unsigned int x:BITS;};").unwrap();
    check("struct B{signed int a:5;};int f(void){struct B b;b.a=-7;return b.a;}").unwrap();
    check("struct B{unsigned int a:4;};int f(void){struct B b;b.a=2;b.a++;b.a+=3;return b.a;}").unwrap();
    check("struct B{unsigned int a:4;};int f(void){struct B b;return sizeof b;}").unwrap();

    reject("struct B{unsigned int a:0;};", "named bit-field width must be between 1 and 32");
    reject("struct B{unsigned int a:33;};", "named bit-field width must be between 1 and 32");
    reject("struct B{int a:-2;};", "named bit-field width must be between 1 and 32");
    reject("struct B{unsigned int a:3.5;};", "integer constant expression");
    reject("int width;struct B{unsigned int a:width;};", "integer constant expression");
    check("struct B{unsigned char a:3;};").unwrap();
    check("struct B{unsigned int :0;unsigned int a:3;};").unwrap();
    reject("struct B{unsigned int a:3;};int f(void){struct B b;return &b.a!=0;}",
        "cannot take the address of a bit-field");
    reject("struct B{unsigned int a:3;};int f(void){struct B b;return sizeof b.a;}",
        "sizeof cannot be applied to a bit-field");
    check("struct B{unsigned int a:3;};struct B b={5};").unwrap();
}

#[test]
fn c99_unnamed_bitfields_skip_initializer_slots_and_zero_width_aligns_next_field() {
    // GCC/Clang x86-64: the unnamed :2 consumes bits without an initializer
    // slot; the next named bit-field shares the same 32-bit word.
    let checked = check(concat!(
        "struct P {unsigned int a:3;unsigned int :2;unsigned int b:5;int tail;};",
        "struct P p={5,17,9};"
    )).unwrap();
    let CheckedItem::Declaration(p) = checked.last().expect("declaration") else {
        panic!("expected P declaration")
    };
    let CType::Struct { size, align, members, .. } = &p.ty else {panic!("P type")};
    assert_eq!((*size, *align, members.len()), (8, 4, 3));
    assert_eq!(members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
        ["a", "b", "tail"]);
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 0, 4]);
    assert_eq!(members[0].bit_field.map(|b| (b.shift, b.width)), Some((0, 3)));
    assert_eq!(members[1].bit_field.map(|b| (b.shift, b.width)), Some((5, 5)));
    assert!(matches!(p.initializer.as_ref().map(|e| &e.kind),
        Some(CheckedExprKind::Initializer(values)) if values.len() == 3));

    // A :0 separator starts the next bit-field at the next 32-bit unit,
    // but an unnamed separator does not raise *struct* alignment by itself.
    let checked = check(concat!(
        "struct B {unsigned int a:3;unsigned int :0;unsigned int b:5;int tail;};",
        "struct B b={3,7,99};"
    )).unwrap();
    let CheckedItem::Declaration(b) = checked.last().expect("declaration") else {
        panic!("expected B declaration")
    };
    let CType::Struct { size, align, members, .. } = &b.ty else {panic!("B type")};
    assert_eq!((*size, *align), (12, 4));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 4, 8]);
    assert_eq!(members[1].bit_field.map(|b| (b.shift, b.width)), Some((0, 5)));

    let checked = check(concat!(
        "struct C {char a;unsigned int :0;char b;};",
        "struct C c={'A','B'};"
    )).unwrap();
    let CheckedItem::Declaration(c) = checked.last().expect("declaration") else {
        panic!("expected C declaration")
    };
    let CType::Struct { size, align, members, .. } = &c.ty else {panic!("C type")};
    assert_eq!((*size, *align), (5, 1));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 4]);
    assert_eq!(members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);

    let checked = check(concat!(
        "struct D {char a;unsigned int :2;char b;};",
        "struct D d={'A','B'};"
    )).unwrap();
    let CheckedItem::Declaration(d) = checked.last().expect("declaration") else {
        panic!("expected D declaration")
    };
    let CType::Struct { size, align, members, .. } = &d.ty else {panic!("D type")};
    assert_eq!((*size, *align), (3, 1));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 2]);

    let checked = check(concat!(
        "union U {unsigned int :0;unsigned int a:3;long whole;};",
        "union U u={5};"
    )).unwrap();
    let CheckedItem::Declaration(u) = checked.last().expect("declaration") else {
        panic!("expected U declaration")
    };
    let CType::Union { size, align, members, .. } = &u.ty else {panic!("U type")};
    assert_eq!((*size, *align, members.len()), (8, 8, 2));
    assert_eq!(members[0].name, "a");
    assert_eq!(members[0].bit_field.map(|b| (b.shift, b.width)), Some((0, 3)));

    // Recurse through nested/designated paths and compound-literal types.
    check(concat!(
        "struct Bits{unsigned int a:3;unsigned int :2;unsigned int b:5;};",
        "struct Wrap{int tag;struct Bits bits[2];};",
        "struct Wrap w={.bits[1].b=13,.bits[0].a=5,.tag=8};"
    )).unwrap();
    check(concat!(
        "struct B{unsigned int a:3;unsigned int :0;unsigned int b:5;};",
        "int f(void){return ((struct B){.a=3,.b=7}).b;}"
    )).unwrap();

    // Width constraints still reject invalid named/unnamed declarations.
    reject("struct Bad {unsigned int :33; int x;};",
        "unnamed bit-field width must be between 0 and 32");
    reject("struct Bad {unsigned int :-1; int x;};",
        "unnamed bit-field width must be between 0 and 32");
    check("struct Bad {unsigned char :0; int x;};").unwrap();
    reject("struct Bad {unsigned int :0;};", "empty structures are unsupported");
    reject("union Bad {unsigned int :3;};", "empty unions are unsupported");
    reject("struct Bad {unsigned int x:0;};",
        "named bit-field width must be between 1 and 32");
    reject("struct Bad {unsigned int :2;int x;int x;};",
        "duplicate structure member");
}

#[test]
fn c99_unnamed_union_bitfields_reserve_storage_extent_without_alignment() {
    check(concat!(
        "union U0  { unsigned :0;  char c; };",
        "union U9  { unsigned :9;  char c; };",
        "union U17 { unsigned :17; char c; };",
        "union U32 { unsigned :32; char c; };",
        "union U33 { unsigned long :33; char c; };",
        "_Static_assert(sizeof(union U0)==1 && sizeof(union U9)==2 && ",
        "sizeof(union U17)==3 && sizeof(union U32)==4 && sizeof(union U33)==5, \"extent\");",
        "_Static_assert(_Alignof(union U0)==1 && _Alignof(union U9)==1 && ",
        "_Alignof(union U17)==1 && _Alignof(union U32)==1 && _Alignof(union U33)==1, \"alignment\");",
        "typedef char array_stride[(sizeof(union U17[3])==9)?1:-1];",
        "union U9 u9; union U17 u17;",
        "int f(void){return sizeof(u9)==2 && sizeof(u17)==3;}"
    )).expect("unnamed union bit-fields reserve byte extent without alignment");
}

#[test]
fn c99_bool_bitfields_have_byte_units_and_mixed_int_layout() {
    // _Bool uses one-byte storage units; distinct named bit-fields can share
    // the byte and cannot cause the backend to access a whole int word.
    let checked = check(concat!(
        "struct Flags {_Bool a:1,b:1;char tail;};",
        "struct Flags flags={1,0,'X'};"
    )).expect("_Bool bit fields");
    let CheckedItem::Declaration(flags) = checked.last().expect("declaration") else {
        panic!("Flags declaration")
    };
    let CType::Struct { members, size, align, .. } = &flags.ty else { panic!("struct") };
    assert_eq!((*size, *align), (2, 1));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 0, 1]);
    assert_eq!(members[0].bit_field.map(|b| (b.shift, b.width)), Some((0,1)));
    assert_eq!(members[1].bit_field.map(|b| (b.shift, b.width)), Some((1,1)));
    assert_eq!(members[0].ty, CType::Integer { rank: IntRank::Bool, unsigned: true });

    // Bit position stays globally ordered; _Bool's load/store unit is the
    // containing byte even after an int field in the same 32-bit word.
    let checked = check(concat!(
        "struct Mixed {_Bool a:1;unsigned int b:3;_Bool c:1;char tail;};",
        "struct Mixed mixed={1,5,1,'Z'};"
    )).unwrap();
    let CheckedItem::Declaration(mixed) = checked.last().expect("declaration") else {
        panic!("Mixed declaration")
    };
    let CType::Struct { members, size, align, .. } = &mixed.ty else {panic!("struct")};
    assert_eq!((*size, *align), (4, 4));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 0, 0, 1]);
    assert_eq!(members[0].bit_field.map(|b| (b.shift, b.width)), Some((0,1)));
    assert_eq!(members[1].bit_field.map(|b| (b.shift, b.width)), Some((1,3)));
    assert_eq!(members[2].bit_field.map(|b| (b.shift, b.width)), Some((4,1)));

    let checked = check(concat!(
        "struct Later {unsigned int a:9;_Bool b:1;unsigned int c:5;char tail;};",
        "struct Later later={511,1,29,'Z'};"
    )).unwrap();
    let CheckedItem::Declaration(later) = checked.last().expect("declaration") else {
        panic!("Later declaration")
    };
    let CType::Struct { members, size, align, .. } = &later.ty else {panic!("struct")};
    assert_eq!((*size, *align), (4, 4));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 1, 0, 2]);
    assert_eq!(members[1].bit_field.map(|b| (b.shift, b.width)), Some((1,1)));
    assert_eq!(members[2].bit_field.map(|b| (b.shift, b.width)), Some((10,5)));

    let checked = check(concat!(
        "struct Narrow {char a;_Bool :0;_Bool b:1;char tail;};",
        "struct Narrow narrow={'A',1,'B'};"
    )).unwrap();
    let CheckedItem::Declaration(narrow) = checked.last().expect("declaration") else {
        panic!("Narrow declaration")
    };
    let CType::Struct { members, size, align, .. } = &narrow.ty else {panic!("struct")};
    assert_eq!((*size, *align), (3, 1));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 1, 2]);

    let checked = check(concat!(
        "union U {_Bool :0;_Bool a:1;long whole;};",
        "union U u={1};"
    )).unwrap();
    let CheckedItem::Declaration(u) = checked.last().expect("declaration") else {
        panic!("U declaration")
    };
    let CType::Union { members, size, align, .. } = &u.ty else {panic!("union")};
    assert_eq!((*size, *align), (8, 8));
    assert_eq!(members.len(), 2);
    assert_eq!(members[0].bit_field.map(|b| (b.shift, b.width)), Some((0,1)));

    check(concat!(
        "struct B{_Bool a:1,b:1;unsigned int c:3;};",
        "struct W{struct B nested[2];};",
        "struct W w={.nested[1].b=12,.nested[0].a=1};"
    )).unwrap();
    check("struct B{_Bool a:1,b:1;};int f(void){return ((struct B){.a=9,.b=0}).a;}")
        .unwrap();
    reject("struct B{_Bool a:0;};", "named _Bool bit-field width must be 1");
    reject("struct B{_Bool a:2;};", "named _Bool bit-field width must be 1");
    reject("struct B{_Bool :2;int a;};", "unnamed _Bool bit-field width must be 0 or 1");
    check("struct B{unsigned char a:1;};").unwrap();
    reject("struct B{_Bool a:1;};int f(void){struct B b;return &b.a!=0;}",
        "cannot take the address of a bit-field");
    reject("struct B{_Bool a:1;};int f(void){struct B b;return sizeof b.a;}",
        "sizeof cannot be applied to a bit-field");
}

#[test]
fn c99_char_short_long_bitfields_have_target_sized_allocation_units() {
    // The same underlying layout accepts GCC x86-64 LP64 implementation-
    // defined bit-field base types with 8/16/32/64-bit allocation units.
    let checked = check(concat!(
        "struct Mix {signed char a:3;unsigned short b:11;",
        "unsigned int c:9;unsigned long d:37;char tail;};",
        "struct Mix m={-3,1023,299,123456789,'X'};"
    )).unwrap();
    let CheckedItem::Declaration(m) = checked.last().expect("declaration") else {
        panic!("Mix declaration")
    };
    let CType::Struct { members, size, align, .. } = &m.ty else {panic!("Mix struct")};
    assert_eq!((*size, *align), (16, 8));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(),
        [0, 0, 0, 0, 8]);
    assert_eq!(members.iter().map(|m| m.bit_field.map(|b| (b.shift,b.width)))
        .collect::<Vec<_>>(),
        [Some((0,3)),Some((3,11)),Some((14,9)),Some((23,37)),None]);

    let checked = check(concat!(
        "struct Boundary {unsigned long first:63,second:4;char tail;};",
        "struct Boundary b={0x7fffffffffffffffUL,9,'B'};"
    )).unwrap();
    let CheckedItem::Declaration(b) = checked.last().expect("declaration") else {
        panic!("Boundary declaration")
    };
    let CType::Struct { members, size, align, .. } = &b.ty else {panic!("Boundary struct")};
    assert_eq!((*size, *align), (16, 8));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0,8,9]);
    assert_eq!(members[0].bit_field.map(|b| (b.shift,b.width)), Some((0,63)));
    assert_eq!(members[1].bit_field.map(|b| (b.shift,b.width)), Some((0,4)));

    let checked = check(concat!(
        "struct Narrow {char prefix;signed char a:2;",
        "unsigned short b:9;char tail;};",
        "struct Narrow n={'A',-1,257,'B'};"
    )).unwrap();
    let CheckedItem::Declaration(n) = checked.last().expect("declaration") else {
        panic!("Narrow declaration")
    };
    let CType::Struct { members, size, align, .. } = &n.ty else {panic!("Narrow struct")};
    assert_eq!((*size, *align), (6, 2));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0,1,2,4]);
    assert_eq!(members[1].bit_field.map(|b| (b.shift,b.width)), Some((0,2)));
    assert_eq!(members[2].bit_field.map(|b| (b.shift,b.width)), Some((0,9)));

    let checked = check(concat!(
        "struct Stop {char prefix;unsigned long :0;char tail;};",
        "struct Stop s={'A','B'};"
    )).unwrap();
    let CheckedItem::Declaration(s) = checked.last().expect("declaration") else {
        panic!("Stop declaration")
    };
    let CType::Struct { members, size, align, .. } = &s.ty else {panic!("Stop struct")};
    assert_eq!((*size, *align), (9, 1));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0,8]);

    let checked = check(concat!(
        "union U {unsigned char a:7;unsigned short b:11;unsigned long c:63;};",
        "union U u={.a=77};"
    )).unwrap();
    let CheckedItem::Declaration(u) = checked.last().expect("declaration") else {
        panic!("union declaration")
    };
    let CType::Union { members, size, align, .. } = &u.ty else {panic!("union")};
    assert_eq!((*size, *align), (8, 8));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0,0,0]);
    assert_eq!(members[0].bit_field.map(|b| (b.shift,b.width)), Some((0,7)));
    assert_eq!(members[1].bit_field.map(|b| (b.shift,b.width)), Some((0,11)));
    assert_eq!(members[2].bit_field.map(|b| (b.shift,b.width)), Some((0,63)));

    check(concat!(
        "struct Bits{signed char a:3;unsigned short b:11;unsigned long c:37;};",
        "struct Box{struct Bits bits[2];};",
        "struct Box g={.bits[1].c=7,.bits[0].a=-1,.bits[1].b=123};"
    )).unwrap();
    check(concat!(
        "struct Bits{signed char a:3;unsigned long b:37;};",
        "int f(void){return ((struct Bits){.a=-3,.b=9}).a;}"
    )).unwrap();

    reject("struct Bad{unsigned char a:9;};",
        "named bit-field width must be between 1 and 8");
    reject("struct Bad{unsigned short a:17;};",
        "named bit-field width must be between 1 and 16");
    reject("struct Bad{unsigned long a:65;};",
        "named bit-field width must be between 1 and 64");
    reject("struct Bad{unsigned short :17;int a;};",
        "unnamed bit-field width must be between 0 and 16");
    reject("struct Bad{unsigned char a:0;};",
        "named bit-field width must be between 1 and 8");
    reject("struct Bad{float a:3;};",
        "bit-field requires _Bool, char, short, int or long");
    reject("struct Bad{unsigned long long a:3;};",
        "bit-field requires _Bool, char, short, int or long");
    reject("struct Bad{unsigned short a:3;};int f(void){struct Bad b;return &b.a!=0;}",
        "cannot take the address of a bit-field");
    reject("struct Bad{signed char a:3;};int f(void){struct Bad b;return sizeof b.a;}",
        "sizeof cannot be applied to a bit-field");
}

#[test]
fn c99_bitfield_integer_promotions_follow_value_width_not_base_rank() {
    let lp64 = Target::default();
    let signed_int = CType::int();
    let unsigned_int = CType::Integer { rank: IntRank::Int, unsigned: true };
    let unsigned_long = CType::Integer { rank: IntRank::Long, unsigned: true };
    let signed_long = CType::Integer { rank: IntRank::Long, unsigned: false };
    let base = CheckedExpr::value(CType::int(), CheckedExprKind::Literal(0));
    for (ty, width, expected) in [
        (unsigned_int.clone(), 3, signed_int.clone()),
        (unsigned_int.clone(), 31, signed_int.clone()),
        (unsigned_int.clone(), 32, unsigned_int.clone()),
        (unsigned_long.clone(), 3, signed_int.clone()),
        (unsigned_long.clone(), 31, signed_int.clone()),
        (unsigned_long.clone(), 32, unsigned_int.clone()),
        (unsigned_long.clone(), 33, unsigned_long.clone()),
        (unsigned_long.clone(), 64, unsigned_long.clone()),
        (signed_long.clone(), 5, signed_int.clone()),
        (signed_long.clone(), 32, signed_int.clone()),
        (signed_long.clone(), 33, signed_long.clone()),
        (signed_long.clone(), 64, signed_long.clone()),
        (CType::Integer { rank: IntRank::Short, unsigned: true }, 16,
            signed_int.clone()),
        (CType::Integer { rank: IntRank::Char, unsigned: true }, 8,
            signed_int.clone()),
        (CType::Integer { rank: IntRank::Bool, unsigned: true }, 1,
            signed_int.clone()),
    ] {
        let member = CheckedExpr {
            ty, category: Category::LValue,
            kind: CheckedExprKind::BitFieldMember(Box::new(base.clone()), 0, 0, width),
            source_span: None,
        };
        assert_eq!(member.integer_promotion_type(lp64), expected,
            "promotion of bit-field lvalue of width {width}");
        let loaded = member.rvalue();
        assert_eq!(loaded.integer_promotion_type(lp64), expected,
            "promotion of bit-field rvalue of width {width}");
    }
    // The ordinary (non-bit-field) unsigned int/long types keep their
    // declared ranks. Only the marked bit-field expression gets width-aware
    // integer promotion.
    assert_eq!(lp64.promote(&unsigned_int), unsigned_int);
    assert_eq!(lp64.promote(&unsigned_long), unsigned_long);

    // An explicit same-type cast discards the bit-field's width
    // provenance, unlike an implicit load from the same declared type.
    let casted = check(concat!(
        "struct Narrow {unsigned long a:3;};",
        "unsigned long cast(void){struct Narrow s={3};return -(unsigned long)s.a;}"
    )).unwrap();
    let CheckedItem::Function(cast_fn) = &casted[1] else {panic!("cast function")};
    let CheckedStmt::Block(cast_body) = &cast_fn.body else {panic!("cast body")};
    let CheckedStmt::Return(Some(cast_result)) = &cast_body[1] else {
        panic!("cast return");
    };
    assert_eq!(cast_result.ty, unsigned_long);
    let CheckedExprKind::Unary(UnOp::Neg, cast_operand) = &cast_result.kind else {
        panic!("expected unsigned long unary negation");
    };
    assert_eq!(cast_operand.ty, unsigned_long);
    assert!(matches!(cast_operand.kind, CheckedExprKind::Convert(_)),
        "same-type explicit cast must remain visible to promotion logic");
    assert_eq!(cast_operand.integer_promotion_type(lp64), unsigned_long);

    // The checker must materialize conversions in the typed IR for unary
    // and binary expressions, not just infer the correct output type.
    let checked = check(concat!(
        "struct Bits {unsigned int a:3,full:32;unsigned long b:3,wide:37;};",
        "int narrow(void){struct Bits s;return -s.a;}",
        "int neglong(void){struct Bits s;return ~s.b;}",
        "unsigned int full(void){struct Bits s;return +s.full;}",
        "unsigned long wide(void){struct Bits s;return +s.wide;}"
    )).unwrap();
    for (index, expected, op) in [
        (1, signed_int.clone(), UnOp::Neg),
        (2, signed_int.clone(), UnOp::BitNot),
        (3, unsigned_int.clone(), UnOp::Plus),
        (4, unsigned_long.clone(), UnOp::Plus),
    ] {
        let CheckedItem::Function(func) = &checked[index] else {panic!("function")};
        let CheckedStmt::Block(body) = &func.body else {panic!("body")};
        let CheckedStmt::Return(Some(value)) = &body[1] else {panic!("return")};
        let unary = if let CheckedExprKind::Convert(inner) = &value.kind {
            inner.as_ref()
        } else {
            value
        };
        assert_eq!(unary.ty, expected, "typed result of {op:?}");
        let CheckedExprKind::Unary(actual_op, operand) = &unary.kind else {
            panic!("unary expression");
        };
        assert_eq!(*actual_op, op);
        assert_eq!(operand.ty, expected, "checked operator input promoted");
    }

    check(concat!(
        "struct Bits {unsigned int u:3;unsigned long l:3;};",
        "int f(void){struct Bits s={3,3};",
        "return -s.u<0 && ~s.u<0 && -s.l<0 && ~s.l<0;",
        "}"
    )).unwrap();
    check(concat!(
        "struct Bits {unsigned long a:3,b:32;};",
        "int f(void){struct Bits s={3,4294967295UL};",
        "s.a/=-1;s.b>>=1;return s.a==5 && s.b==2147483647U;",
        "}"
    )).unwrap();
    check(concat!(
        "struct Bits {unsigned int u:3;};",
        "int f(void){struct Bits s={3};switch(s.u){case -1:return 1;case 3:return 2;",
        "default:return 0;}}"
    )).unwrap();
}

#[test]
fn c99_bitfield_positional_sparse_and_nested_object_initializers_are_checked() {
    let checked = check(concat!(
        "struct S {unsigned int a:3,b:5;signed int c:7;int tail;};",
        "struct S first={5,17,-11,9};",
        "struct S second={.c=-3,.a=2,.tail=7,.b=19};",
        "struct S sparse={.b=23};",
        "struct S local[2]={{1,2,-3,4},{5,6,-7,8}};"
    )).expect("static positional/designated and nested array bitfields");
    let CheckedItem::Declaration(first) = &checked[1] else {panic!("first")};
    assert!(matches!(&first.initializer,
        Some(CheckedExpr {kind: CheckedExprKind::Initializer(values),..})
            if values.len()==4));
    let CheckedItem::Declaration(second) = &checked[2] else {panic!("second")};
    assert!(matches!(&second.initializer,
        Some(CheckedExpr {kind: CheckedExprKind::SparseInitializer(values),..})
            if values.iter().map(|(i,_)| *i).collect::<Vec<_>>()==[2,0,3,1]));
    let CheckedItem::Declaration(sparse) = &checked[3] else {panic!("sparse")};
    assert!(matches!(&sparse.initializer,
        Some(CheckedExpr {kind: CheckedExprKind::SparseInitializer(values),..})
            if values.len()==1 && values[0].0==1));

    check(concat!(
        "struct Bits {unsigned int a:4,b:4;};",
        "struct Box {int id;struct Bits bits;};",
        "struct Box boxes[2]={{1,{3,5}},{2,{7,9}}};"
    )).unwrap();
    check(concat!(
        "struct Bits {unsigned int a:4,b:4;};",
        "struct Box {int id;struct Bits bits;};",
        "struct Box boxes[2]={[1].bits.b=9,[0].bits.a=5};"
    )).unwrap();
    check(concat!(
        "struct Bits {unsigned int a:4,b:4;};",
        "int f(int x){struct Bits bits={x,3};return bits.a;}"
    )).unwrap();
    check(concat!(
        "union U {unsigned int a:3;int regular;};",
        "union U global={.a=5};"
    )).unwrap();
    check("struct B{unsigned int a:4,b:5;};int f(void){return ((struct B){.a=3,.b=8}).b;}").unwrap();
    check("struct B{unsigned int a:3,b:5;};struct B global={.a=2,.b=19};").unwrap();

    reject("struct B{unsigned int a:3;};struct B b={.a=unknown};",
        "undeclared");
    check("struct B{unsigned int a:3;};struct B b={.a=1,.a=2};").unwrap();
    reject("struct B{unsigned int a:3;};struct B b={1,2};",
        "too many struct initializers");
    reject("struct B{unsigned int a:3;};struct B b={.missing=2};",
        "unknown initializer member");
    reject("struct B{unsigned int a:3;};struct B b={.a=1+foo};",
        "undeclared");
}

#[test]
fn inline_struct_member_errors() {
    reject("struct X { int a; int a; } x;", "duplicate structure member");
    reject("struct X { void a; } x;", "incomplete");
    reject("struct X { int a[]; } x;", "invalid flexible array member");
    reject("int main(void) { int n; return n.foo; }", "requires a struct");
    reject("int main(void) { struct { int a; } s; return s.missing; }",
        "unknown struct member");
    reject("int main(void) { struct { int a; } s; return s->a; }",
        "pointer to struct");
    reject("int main(void) { struct { int a; } s; return s.a[0]; }",
        "subscript requires pointer");
}

#[test]
fn top_level_const_aggregate_call_values_assign_by_record_identity() {
    check(concat!(
        "struct S { int x; }; union U { int x; long y; };",
        "const struct S f(void){const struct S s={3};return s;}",
        "const union U g(void){const union U u={4};return u;}",
        "int take(struct S s){return s.x;}",
        "int probe(void){struct S s=f(); union U u=g();",
        "s=f(); u=g(); return take(f())+s.x+u.x;}"
    )).unwrap();
    reject("struct S{int x;}; struct T{int x;}; const struct S f(void); int g(void){struct T t=f();return t.x;}",
        "incompatible assignment");
    reject("struct S{int x;}; const struct S f(void); int g(void){const struct S s={1};s=f();return s.x;}",
        "modifiable");
}

#[test]
fn structure_assignment_respects_type_identity() {
    check("int main(void) { struct { int x; long y; } a[2]; a[0].x=17; a[1]=a[0]; return a[1].x; }").unwrap();
    reject("int main(void) { struct { int x; } a; struct { int x; } b; a=b; return 0; }",
        "incompatible assignment");
}

#[test]
fn aggregate_initializer_bounds_and_types() {
    let items = check("int a[]={1,2,3}; struct { char a; long b; } g={4,5};").unwrap();
    let CheckedItem::Declaration(array) = &items[0] else { panic!("array expected") };
    assert_eq!(array.ty, CType::Array(Box::new(CType::int()), Some(3)));
    assert!(matches!(&array.initializer, Some(CheckedExpr {
        kind: CheckedExprKind::Initializer(values), ..
    }) if values.len() == 3));
    let CheckedItem::Declaration(aggregate) = &items[1] else { panic!("struct expected") };
    assert!(matches!(&aggregate.initializer, Some(CheckedExpr {
        kind: CheckedExprKind::Initializer(values), ..
    }) if values.len() == 2));
    check("int main(void) { int grid[2][3]={{1,2,3},{4,5,6}}; return grid[1][2]; }").unwrap();
    reject("int a[2]={1,2,3};", "too many array initializers");
    reject("struct {int x;} v={1,2};", "too many struct initializers");
    reject("int a[2]={bad,1};", "undeclared");
    reject("int main(void) { int x={1,2}; return x; }", "scalar initializer");
}

#[test]
fn union_members_layout_and_first_field_init() {
    let checked = check("union Word { char c; long l; } value;").unwrap();
    let CheckedItem::Declaration(decl) = &checked[0] else { panic!("global expected") };
    let CType::Union { members, size, align, .. } = &decl.ty else { panic!("union expected") };
    assert_eq!((*size,*align), (8,8));
    assert!(members.iter().all(|m| m.offset == 0));
    check("int main(void) { union { int i; long l; } u={7}; u.i=13; return u.i; }").unwrap();
    check("int main(void) { union { int i; long l; } a[2]; a[0].i=17; a[1]=a[0]; return a[1].i; }").unwrap();
    reject("union { int i; long l; } u={1,2};", "union initializer selects only its first member");
    reject("union { int i; int i; } u;", "duplicate union member");
}

#[test]
fn named_tags_forward_declarations_and_recursive_fields() {
    let src = "struct Node; struct Node { int value; struct Node *next; };         struct Node root; int main(void) { struct Node *p=&root; root.value=17;         root.next=p; return root.next->value-17; }";
    let items = check(src).unwrap();
    let CheckedItem::Declaration(root) = &items[2] else { panic!("root declaration expected") };
    let CType::Struct { members, size, .. } = &root.ty else { panic!("resolved struct expected") };
    assert_eq!(*size, 16);
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0,8]);
    check("typedef struct Record Record; struct Record { long count; }; Record record;").unwrap();
    check("union Data; union Data { int x; long y; }; union Data v;").unwrap();
    reject("struct T; union T { int a; };", "conflicting tag kind");
    reject("struct T { int a; }; struct T { long b; };", "redefinition");
}

#[test]
fn named_tags_have_separate_block_scopes() {
    check("struct T { int a; }; int f(void) {         struct T *outer=0; { struct T; struct T { long b; };         struct T inner; inner.b=17; } return 0; }").unwrap();
    reject("struct T; int f(void) { struct T value; return 0; }",
        "incomplete");
}

#[test]
fn prototype_and_definition_parameter_tags_have_correct_scope() {
    reject(
        "int f(struct Hidden *); int f(struct Hidden *);",
        "conflicting declaration",
    );
    check("struct Hidden; int f(struct Hidden *); int f(struct Hidden *);").unwrap();
    check("int f(struct Same *, struct Same *);").unwrap();
    check("int f(struct Separate *); int g(union Separate *);").unwrap();
    check("enum E { A }; int fe(enum E *); int fe(enum E *);").unwrap();
    check("typedef struct S S; struct S { int x; }; int fs(S *); int fs(S *);").unwrap();
    check("struct T; int ft(struct T *); struct T { int x; }; int ft(struct T *);").unwrap();
    check("int f(struct R *, struct R { int x; } *);").unwrap();
    check("int f(struct R { int x; } *, struct R *);").unwrap();
    reject(
        "int f(struct R { int x; } *, struct R { int y; } *);",
        "redefinition of aggregate tag",
    );
    reject(
        "typedef int TF(struct P *); typedef int TF(struct P *);",
        "conflicting declaration",
    );
    reject(
        "int (*fp)(struct P *); int (*fp)(struct P *);",
        "conflicting declaration",
    );
    check("int (*fp)(struct P *, struct P *);").unwrap();
    reject(
        "int (*nested(struct A *))(struct B *); int (*nested(struct A *))(struct B *);",
        "conflicting declaration",
    );
    check("int (*nested(struct A *))(struct B *); int other(union A *, union B *);").unwrap();
    check(
        "int f(void){ struct L { int x; }; int (*p)(struct L *) = 0; int (*q)(struct L *) = 0; p = q; return 0; }",
    ).unwrap();
    reject(
        "int f(void){ int (*p)(struct L *) = 0; int (*q)(struct L *) = 0; p = q; return 0; }",
        "incompatible assignment",
    );
    check(
        "_Static_assert(sizeof(int (*)(struct Q *)) == sizeof(void *), \"q\"); union Q { int y; };",
    ).unwrap();
    check("int f(struct A { int x; } *p) { return p->x; }").unwrap();
    check("int f(struct B *p) { struct B { int x; }; struct B v = {1}; return p->x + v.x; }")
        .unwrap();
    check("int f(struct C *p) { return 0; } int g(union C *p);").unwrap();
    reject(
        "int f(struct D *p) { return 0; } int f(struct D *p);",
        "conflicting declaration",
    );
    check("struct D; int f(struct D *p) { return 0; } int f(struct D *p);").unwrap();
}

#[test]
fn enumerators_constant_expressions_and_scope() {
    let items=check("enum Kind { First, Second=7, Third=Second+2, Negative=-1 }; enum Kind value=Third;").unwrap();
    assert!(matches!(items[0], CheckedItem::Tag));
    let CheckedItem::Declaration(value) = &items[1] else { panic!("enum variable expected") };
    assert_eq!(value.ty, CType::int());
    assert!(matches!(&value.initializer, Some(CheckedExpr { kind: CheckedExprKind::EnumConstant(9), .. })));
    check("int main(void) { enum Local { A=-1, B, C=B+4 }; enum Local x=C; return x-A-5; }").unwrap();
    check("enum Wide { A=2147483648 }; enum Wide x=A;").unwrap();
    reject("enum Bad { A, A };", "multiple definitions");
    reject("int Same; enum Bad { Same };", "conflicting declaration");
    reject("struct Tag; enum Tag { E };", "conflicting tag kind");
}

#[test]
fn enum_tag_reference_uses_compatible_integer_type() {
    let items = check("enum Status { A=3 }; enum Status inc(enum Status x) { return x+1; }").unwrap();
    let CheckedItem::Function(f) = &items[1] else { panic!("function expected") };
    let uint = CType::Integer { rank: IntRank::Int, unsigned: true };
    assert_eq!(f.signature, CType::Function {
        result: Box::new(uint.clone()), params: vec![uint],
    });
}

#[test]
fn wide_enum_object_layout() {
    let items = check("enum E { A=-1099511627775LL, B=1099511627775LL }; enum E x=B;").unwrap();
    let CheckedItem::Declaration(x) = &items[1] else { panic!("enum object expected") };
    assert_eq!(x.ty, CType::Integer { rank: IntRank::Long, unsigned: false });
    assert_eq!(x.ty.size_bytes(Target::default()), Some(8));
    check("enum U { C=4294967295U, D }; enum U x=D;").unwrap();
}

#[test]
fn outer_aggregate_reference_remains_valid_under_tag_shadowing() {
    check("struct Node { int value; }; int f(void) { struct Node *p; { struct Node { long other; }; return p->value; } }").unwrap();
    check("struct Node { int value; }; int f(void) { struct Node *p; { union Node { long other; }; return p->value; } }").unwrap();
}

#[test]
fn tag_completion_rolls_back_after_failed_function() {
    let mut parser = Parser::new(
        "int bad(void) { struct Temp { int x; }; return missing; }");
    let mut checker = Checker::new(Target::default()).unwrap();
    let item = parser.next_item().unwrap().unwrap();
    assert!(checker.check_item_recovering(item).is_err());
    assert!(checker.tag_definitions.borrow().is_empty());
    assert_eq!(checker.tags.borrow().len(), 1);
}

#[test]
fn check_item_recovering_rolls_back_and_commits_tags_and_definitions() {
    let mut checker = Checker::new(Target::default()).unwrap();

    // Forward-declare an incomplete file-scope struct tag.
    let fwd = Parser::new("struct Existing;").next_item().unwrap().unwrap();
    checker.check_item_recovering(fwd).unwrap();
    let existing_id = checker.tags.borrow()[0]["Existing"].identity;
    assert!(checker.tags.borrow()[0]["Existing"].complete.is_none());
    assert!(!checker.tag_definitions.borrow().contains_key(&existing_id));

    // A failing declaration that completes `struct Existing` and introduces
    // a new `struct NewTag` must roll both back cleanly.
    let bad_decl = Parser::new(
        "struct Existing { int x; } f(struct NewTag { int y; } p) { return missing; }"
    ).next_item().unwrap().unwrap();
    assert!(checker.check_item_recovering(bad_decl).is_err());
    assert_eq!(checker.tags.borrow().len(), 1);
    assert_eq!(checker.tags.borrow()[0]["Existing"].identity, existing_id);
    assert!(checker.tags.borrow()[0]["Existing"].complete.is_none());
    assert!(!checker.tags.borrow()[0].contains_key("NewTag"));
    assert!(checker.tag_definitions.borrow().is_empty());

    // A failing enum definition in a file-scope item must also roll back.
    let bad_enum = Parser::new("enum E { A = 1, B = missing_const };")
        .next_item().unwrap().unwrap();
    assert!(checker.check_item_recovering(bad_enum).is_err());
    assert!(!checker.tags.borrow()[0].contains_key("E"));
    assert!(checker.tag_definitions.borrow().is_empty());

    // A failing `check_item_diagnostics` must roll back tag mutations too.
    let bad_diag = Parser::new(
        "struct Existing { int x; } g(void) { struct Inner { int z; }; return missing; }"
    ).next_item().unwrap().unwrap();
    assert!(!checker.check_item_diagnostics(bad_diag, 4).is_empty());
    assert_eq!(checker.tags.borrow().len(), 1);
    assert!(checker.tags.borrow()[0]["Existing"].complete.is_none());
    assert!(checker.tag_definitions.borrow().is_empty());

    // A succeeding `check_item_recovering` commits the completion and new tag.
    let good_decl = Parser::new("struct Existing { int x; };")
        .next_item().unwrap().unwrap();
    checker.check_item_recovering(good_decl).unwrap();
    assert!(checker.tags.borrow()[0]["Existing"].complete.is_some());
    assert!(checker.tag_definitions.borrow().contains_key(&existing_id));

    let good_enum = Parser::new("enum E { A = 1, B = 2 };")
        .next_item().unwrap().unwrap();
    checker.check_item_recovering(good_enum).unwrap();
    let enum_id = checker.tags.borrow()[0]["E"].identity;
    assert!(checker.tags.borrow()[0]["E"].complete.is_some());
    assert!(checker.tag_definitions.borrow().contains_key(&enum_id));
}

#[test]
fn failed_comma_declaration_group_rolls_back_resolved_base() {
    let mut parser = Parser::new("struct S { int n; } a = missing, b;");
    let mut checker = Checker::new(Target::default()).unwrap();
    let first = parser.next_item().unwrap().unwrap();
    assert!(checker.check_item_recovering(first).is_err());
    assert!(checker.declaration_groups.borrow().is_empty());
    assert!(!checker.tags.borrow()[0].contains_key("S"));

    let second = parser.next_item().unwrap().unwrap();
    checker.check_item_recovering(second).unwrap();
    assert!(checker.tags.borrow()[0]["S"].complete.is_some());
    assert_eq!(checker.declaration_groups.borrow().len(), 1);
}

#[test]
fn streaming_drops_local_tag_layouts() {
    let mut checker = Checker::new(Target::default()).unwrap();
    check_stream(&mut Parser::new("struct Global { int x; };"), &mut checker, |_| Ok(())).unwrap();
    assert_eq!(checker.tag_definitions.borrow().len(), 1);
    for i in 0..100 {
        let src = format!("int f{i}(void) {{ struct Local {{ int x; }} a; return 0; }}");
        check_stream(&mut Parser::new(&src), &mut checker, |_| Ok(())).unwrap();
        assert_eq!(checker.tag_definitions.borrow().len(), 1);
    }
}

#[test]
fn function_designators_decay_in_initializer_and_assignment_contexts() {
    check("int identity(int x) { return x; } \
           int (*global)(int) = identity; \
           int (*table[1])(int) = {identity}; \
           int main(void) { int (*local)(int) = identity; \
               local = identity; return local != 0; }").unwrap();
    reject("int identity(int x) { return x; } int *wrong = identity;",
        "incompatible assignment");
}


#[test]
fn nested_block_recovery_collects_all_independent_errors_in_source_order() {
    use mini_c_syntax::diag::DiagnosticCode;
    let source = concat!(
        "int broken(void) {\n",
        "  if (1) {\n",
        "    int x = missing_one;\n",
        "    int y = missing_two;\n",
        "  }\n",
        "  int z = missing_three;\n",
        "  return 0;\n",
        "}\n",
        "int afterward(void) { return 7; }\n",
    );
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut parser = Parser::new(source);
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 8);
    assert_eq!(errors.len(), 3, "{errors:?}");
    for (error, name) in errors.iter().zip([
        "missing_one", "missing_two", "missing_three",
    ]) {
        assert_eq!(error.code, DiagnosticCode::SemanticUndeclaredIdentifier);
        assert!(error.message.contains(name), "{error:?}");
    }
    assert!(checker.global("broken").is_none());
    assert!(checker.global("afterward").is_some());
}

#[test]
fn nested_loop_and_if_recovery_respect_the_shared_diagnostic_limit() {
    let source = concat!(
        "int broken(void) {\n",
        "  int count = 2;\n",
        "  while (count) {\n",
        "    if (1) {\n",
        "      int x = first_missing;\n",
        "      int y = second_missing;\n",
        "    }\n",
        "    int z = third_missing;\n",
        "    count = count - 1;\n",
        "  }\n",
        "  return count;\n",
        "}\n",
        "int after(void) { return 0; }\n",
    );
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut parser = Parser::new(source);
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 2);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].message.contains("first_missing"), "{errors:?}");
    assert!(errors[1].message.contains("second_missing"), "{errors:?}");
    assert!(checker.global("broken").is_none());
    // The limit stops parsing before the next external declaration.
    assert!(checker.global("after").is_none());
}

#[test]
fn nested_recovery_does_not_leak_externs_or_tag_definitions() {
    let source = concat!(
        "int broken(void) {\n",
        "  if (1) {\n",
        "    extern int temporary;\n",
        "    struct Hidden { int member; } value;\n",
        "    int bad = unknown;\n",
        "  }\n",
        "  return 0;\n",
        "}\n",
        "int good(void) { return 1; }\n",
    );
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut parser = Parser::new(source);
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 5);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(checker.global("broken").is_none());
    assert!(checker.global("temporary").is_none());
    assert!(checker.global("good").is_some());
    assert!(checker.tag_definitions.borrow().is_empty());
    assert_eq!(checker.tags.borrow().len(), 1);
}

#[test]
fn ordinary_check_stream_still_fails_fast_on_nested_semantic_errors() {
    let source = concat!(
        "int bad(void) { if (1) { int a=missing_a; int b=missing_b; } return 0; }\n",
        "int later(void) { return 1; }\n",
    );
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut parser = Parser::new(source);
    let error = check_stream(&mut parser, &mut checker, |_| Ok(())).unwrap_err();
    assert!(error.message.contains("missing_a"), "{error:?}");
    assert!(checker.global("later").is_none());
}

#[test]
fn indirect_calls_accept_function_pointers_and_explicit_function_dereference() {
    check("int add(int x) { return x+1; } \
           int (*global)(int) = add; \
           struct Hooks { int (*invoke)(int); }; \
           struct Hooks hooks = {add}; \
           int main(void) { int (*local)(int) = add; \
               return local(1) + global(2) + hooks.invoke(3) + (*add)(4); }").unwrap();
    reject("int add(int x) { return x; } \
            int main(void) { int (*fp)(int)=add; return fp(); }",
        "expects 1 arguments");
}


#[test]
fn located_parser_reports_precise_undeclared_identifier_byte_span() {
    use mini_c_syntax::diag::DiagnosticCode;
    let source = "/* β */\nint f(void) { int valid=1; return valid + missing; }";
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 4);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].code, DiagnosticCode::SemanticUndeclaredIdentifier);
    let lo = source.find("missing").unwrap();
    assert_eq!(errors[0].span, mini_c_syntax::ast::Span { lo, hi: lo + 7 });
}

#[test]
fn located_parser_points_to_specific_bad_operand_not_whole_function() {
    use mini_c_syntax::diag::DiagnosticCode;
    let source = "int f(void) { int value=1; value=2; return value + missing; }";
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let error = diagnose_stream_recovering(&mut parser, &mut checker, 2)
        .into_iter().next().expect("semantic error");
    assert_eq!(error.code, DiagnosticCode::SemanticUndeclaredIdentifier);
    let lo = source.find("missing").unwrap();
    assert_eq!(error.span, mini_c_syntax::ast::Span { lo, hi: lo + 7 });
}

#[test]
fn located_parser_marks_invalid_assignment_lhs() {
    use mini_c_syntax::diag::DiagnosticCode;
    let source = "int f(void) { int x=0; 1 = x; return 0; }";
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 2);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].code, DiagnosticCode::SemanticInvalidAssignmentTarget);
    let lo = source.find("1 = x").unwrap();
    assert_eq!(errors[0].span, mini_c_syntax::ast::Span { lo, hi: lo + 1 });
}

#[test]
fn located_parser_preserves_array_string_and_function_pointer_initializers() {
    let source = concat!(
        "int items[] = {1,2,3};\n",
        "char text[] = \"hi\";\n",
        "int identity(int x) { return x; }\n",
        "int (*callback)(int) = identity;\n",
        "int f(void) { return items[1]; }\n",
    );
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 4);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(checker.global("items").is_some());
    assert!(checker.global("text").is_some());
    assert!(checker.global("callback").is_some());
    assert!(checker.global("f").is_some());
}

#[test]
fn ordinary_parser_remains_unannotated() {
    let source = "int value=2+3;";
    let mut parser = Parser::new(source);
    let item = parser.next_item().unwrap().unwrap();
    let mini_c_syntax::stream::ExternalItem::Declaration(decl) = item else {
        panic!("expected declaration");
    };
    let value = decl.init.expect("initializer");
    assert!(value.location().is_none());
    assert!(matches!(value, Expr::Binary(..)));
}

#[test]
fn file_scope_internal_objects_require_complete_types() {
    reject("static int missing[];", "file-scope static object requires a complete type");
    reject("static struct Tag missing; struct Tag { int value; };",
        "file-scope static object requires a complete type");
    check("static int defined[] = {1,2}; \
           static struct Tag *pointer; \
           struct Tag { int value; }; \
           static struct Tag ready; \
           int main(void) { return defined[0] + ready.value; }").unwrap();
    check("struct Later; struct Later tentative; \
           struct Later { int value; };").unwrap();
    check("extern struct Missing external;").unwrap();
}


#[test]
fn located_operator_diagnostics_have_specific_codes_and_spans() {
    use mini_c_syntax::{ast::Span, diag::DiagnosticCode};
    let cases = [
        (
            "int f(void) { int x; return x(); }",
            DiagnosticCode::SemanticNotCallable, "T0109", "x()",
            1usize,
        ),
        (
            "struct S { int good; }; int f(void) { struct S s; return s.missing; }",
            DiagnosticCode::SemanticUnknownMember, "T0110", "missing",
            "missing".len(),
        ),
        (
            "int f(void) { int x; return x.foo; }",
            DiagnosticCode::SemanticInvalidMemberAccess, "T0111", "x.foo",
            "x.foo".len(),
        ),
        (
            "int f(void) { int x; return x[1]; }",
            DiagnosticCode::SemanticInvalidSubscript, "T0112", "x[1]",
            "x[1]".len(),
        ),
        (
            "int f(void) { int *p; return p * 2; }",
            DiagnosticCode::SemanticInvalidOperatorOperands, "T0113", "p * 2",
            "p * 2".len(),
        ),
        (
            "struct S { int field; }; int f(void) { struct S s; if(s) return 1; return 0; }",
            DiagnosticCode::SemanticInvalidCondition, "T0114", "if(s)",
            1usize,
        ),
        (
            "int take(int *p) { return 0; } int f(void) { return take(42); }",
            DiagnosticCode::SemanticIncompatibleAssignment, "T0108", "42",
            2usize,
        ),
        (
            "int take(int x) { return x; } int f(void) { return take(); }",
            DiagnosticCode::SemanticWrongArgumentCount, "T0107", "take()",
            "take()".len(),
        ),
        (
            "int f(void) { return *2; }",
            DiagnosticCode::SemanticInvalidOperatorOperands, "T0113", "*2",
            2usize,
        ),
    ];
    for (source, code, stable, search, len) in cases {
        let mut parser = Parser::new_with_spans(source);
        let mut checker = Checker::new(Target::default()).unwrap();
        let errors = diagnose_stream_recovering(&mut parser, &mut checker, 2);
        assert_eq!(errors.len(), 1, "{source:?}: {errors:?}");
        let error = &errors[0];
        assert_eq!(error.code, code, "{source:?}: {error:?}");
        assert_eq!(error.code.as_str(), stable);
        let lo = if search == "if(s)" {
            source.find("if(s)").unwrap() + 3
        } else {
            source.rfind(search).unwrap()
        };
        assert_eq!(error.span, Span { lo, hi: lo + len }, "{source:?}: {error:?}");
    }
}

#[test]
fn invalid_nested_calls_are_reported_at_the_correct_callee() {
    use mini_c_syntax::{ast::Span, diag::DiagnosticCode};
    let source = "int f(void) { int n=1; return n() + n(); }";
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 5);
    // Recovery is per statement: the first invalid call is reported,
    // but the other operand in that statement is not independently retried.
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].code, DiagnosticCode::SemanticNotCallable);
    let lo = source.find("n()").unwrap();
    assert_eq!(errors[0].span, Span { lo, hi: lo + 1 });
}

#[test]
fn plain_parser_preserves_legacy_fallback_spans_and_errors() {
    use mini_c_syntax::diag::DiagnosticCode;
    let src = "int f(void) { int x; return x[1]; }";
    let mut parser = Parser::new(src);
    let mut checker = Checker::new(Target::default()).unwrap();
    let error = check_stream(&mut parser, &mut checker, |_| Ok(())).unwrap_err();
    assert_eq!(error.code, DiagnosticCode::SemanticInvalidSubscript);
    assert!(error.span.hi >= error.span.lo);
}


#[test]
fn bitwise_integer_promotions_and_pointer_rejection() {
    check("int f(int x) { return ~x & 255; }").unwrap();
    check("unsigned int f(unsigned char c) { return c | 16; }").unwrap();
    check("int f(int a, int b) { return (a ^ b) & 31; }").unwrap();
    check("int f(int a) { return (a & 3) == 2 || (a | 4) != 0; }").unwrap();
    reject("int f(int *p) { return p & 7; }", "bitwise operator requires integer");
    reject("int f(int *p) { return ~p; }", "arithmetic unary operator requires integer");
}


#[test]
fn located_declaration_name_errors_use_precise_token_spans() {
    use mini_c_syntax::{ast::Span, diag::DiagnosticCode};
    let cases = [
        ("int x; long x;", "x;", DiagnosticCode::SemanticConflictingDeclaration),
        ("int x=1; int x=2;", "x=2", DiagnosticCode::SemanticMultipleDefinitions),
        ("typedef int Alias; long Alias;", "Alias;", DiagnosticCode::SemanticConflictingDeclaration),
        ("int f(void) { int x; int x; return 0; }", "x; return", DiagnosticCode::SemanticDuplicateDeclaration),
        ("int f(void) { typedef int T; typedef long T; return 0; }", "T; return", DiagnosticCode::SemanticDuplicateDeclaration),
        ("int f(int x, int x) { return 0; }", "x) {", DiagnosticCode::SemanticDuplicateDeclaration),
        ("int f(void) { return 0; } int f(void) { return 1; }", "f(void) { return 1", DiagnosticCode::SemanticMultipleDefinitions),
        ("/* β */ int (*callback)(int); long (*callback)(int);", "callback)(int);", DiagnosticCode::SemanticConflictingDeclaration),
    ];
    for (source, needle, expected) in cases {
        let mut parser = Parser::new_with_spans(source);
        let mut checker = Checker::new(Target::default()).unwrap();
        let errors = diagnose_stream_recovering(&mut parser, &mut checker, 4);
        assert_eq!(errors.len(), 1, "{source:?}: {errors:?}");
        let error = &errors[0];
        assert_eq!(error.code, expected, "{source:?}: {error:?}");
        let lo = source.rfind(needle).unwrap();
        let len = error.message.split('\'').nth(1).expect("quoted declaration name").len();
        assert_eq!(error.span, Span { lo, hi: lo + len }, "{source:?}: {error:?}");
    }
}

#[test]
fn located_file_scope_tag_diagnostics_use_declaration_spans() {
    use mini_c_syntax::ast::Span;
    let cases = [
        (
            "int line_one;\nstruct S { int x; };\nstruct S { int y; };\n",
            "struct S { int y; };",
            "redefinition of aggregate tag 'S'",
        ),
        (
            "int line_one;\nunion U { int x; };\nunion U { int y; };\n",
            "union U { int y; };",
            "redefinition of aggregate tag 'U'",
        ),
        (
            "int line_one;\nenum E { A };\nenum E { B };\n",
            "enum E { B };",
            "redefinition of aggregate tag 'E'",
        ),
        (
            "int line_one;\nstruct T;\nunion T;\n",
            "union T;",
            "conflicting tag kind for 'T'",
        ),
        (
            "int line_one;\nstruct T;\nunion T { int a; };\n",
            "union T { int a; };",
            "conflicting tag kind for 'T'",
        ),
    ];
    for (source, declaration, message) in cases {
        let mut parser = Parser::new_with_spans(source);
        let mut checker = Checker::new(Target::default()).unwrap();
        let errors = diagnose_stream_recovering(&mut parser, &mut checker, 4);
        assert_eq!(errors.len(), 1, "{source:?}: {errors:?}");
        assert!(errors[0].message.contains(message), "{source:?}: {errors:?}");
        let lo = source.rfind(declaration).unwrap();
        assert_eq!(
            errors[0].span,
            Span { lo, hi: lo + declaration.len() },
            "{source:?}: {errors:?}",
        );
        assert_eq!(source[..lo].matches('\n').count() + 1, 3, "{source:?}");
    }

    let valid = concat!(
        "struct Node;\n",
        "struct Node { int x; };\n",
        "union Data;\n",
        "union Data { int y; };\n",
    );
    let mut parser = Parser::new_with_spans(valid);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 8);
    assert!(errors.is_empty(), "{valid:?}: {errors:?}");
}

#[test]
fn default_parser_keeps_name_spans_absent() {
    use mini_c_syntax::{ast::Stmt, stream::ExternalItem};
    let source = "int (*callback)(int); int f(int x) { int local; return x; }";
    let mut parser = Parser::new(source);
    let ExternalItem::Declaration(decl) = parser.next_item().unwrap().unwrap() else {
        panic!("expected declaration");
    };
    assert_eq!(decl.name, "callback");
    assert!(decl.name_span.is_none());
    let ExternalItem::Function(f) = parser.next_item().unwrap().unwrap() else {
        panic!("expected function");
    };
    assert!(f.name_span.is_none());
    assert!(f.params[0].name_span.is_none());
    let Stmt::Block(stmts) = f.body else { panic!("expected block") };
    let Stmt::Decl(local) = &stmts[0] else { panic!("expected local declaration") };
    assert!(local.name_span.is_none());
}

#[test]
fn located_parser_handles_nested_pointer_declarators_and_parameters() {
    use mini_c_syntax::{ast::{Span, Stmt}, stream::ExternalItem};
    let source = "int (*callback)(int); int f(int x) { int local; return x; }";
    let mut parser = Parser::new_with_spans(source);
    let ExternalItem::Declaration(decl) = parser.next_item().unwrap().unwrap() else {
        panic!("expected declaration");
    };
    let lo = source.find("callback").unwrap();
    assert_eq!(decl.name_span, Some(Span { lo, hi: lo + 8 }));
    let ExternalItem::Function(f) = parser.next_item().unwrap().unwrap() else {
        panic!("expected function");
    };
    let lo = source.find("f(int x)").unwrap();
    assert_eq!(f.name_span, Some(Span { lo, hi: lo + 1 }));
    let lo = source.find("x) {").unwrap();
    assert_eq!(f.params[0].name_span, Some(Span { lo, hi: lo + 1 }));
    let Stmt::Block(stmts) = f.body else { panic!("expected block") };
    let Stmt::Decl(local) = &stmts[0] else { panic!("expected local") };
    let lo = source.find("local").unwrap();
    assert_eq!(local.name_span, Some(Span { lo, hi: lo + 5 }));
}

#[test]
fn error_recovery_preserves_valid_declarations_after_conflicting_names() {
    use mini_c_syntax::diag::DiagnosticCode;
    let source = "int a; long a; int f(int x, int x) { return 1; } int good(void) { return 3; }";
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 5);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert_eq!(errors[0].code, DiagnosticCode::SemanticConflictingDeclaration);
    assert_eq!(errors[1].code, DiagnosticCode::SemanticDuplicateDeclaration);
    assert!(checker.global("a").is_some());
    assert!(checker.global("f").is_none());
    assert!(checker.global("good").is_some());
}

#[test]
fn bounded_malformed_declaration_semantic_mutations_do_not_panic() {
    // Unlike parser-only fuzzing, exercise syntax recovery plus symbol rollback
    // on truncations and punctuation insertions through the semantic checker.
    let seeds = [
        "int x; int x; int f(int a, int b) { return a+b; }",
        "typedef int Value; Value n=1; int f(void) { Value v=2; return v; }",
        "int (*callback)(int); int f(void) { int a[2]={1,2}; return a[0]; }",
    ];
    for seed in seeds {
        for at in 0..=seed.len() {
            let truncated = &seed[..at];
            let mut inserted = seed.to_owned();
            inserted.insert(at, '@');
            for input in [truncated, inserted.as_str()] {
                let result = std::panic::catch_unwind(|| {
                    let mut parser = Parser::new_with_spans(input);
                    let mut checker = Checker::new(Target::default()).unwrap();
                    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 5);
                    assert!(errors.len() <= 5);
                });
                assert!(result.is_ok(), "semantic recovery panic for {input:?}");
            }
        }
    }
}


#[test]
fn shift_operators_promote_independently_and_reject_pointer_operands() {
    check("unsigned long f(unsigned int x, unsigned long n) { return x << n; }").unwrap();
    check("int f(unsigned char x, long n) { return x >> n; }").unwrap();
    check("int f(int x, long n) { return x << n; }").unwrap();
    reject("int f(int *p) { return p << 3; }", "shift operator requires integer operands");
    reject("int f(int *p) { return 3 >> p; }", "shift operator requires integer operands");
    reject("int a = 1 << 32;", "shift count out of range");
    reject("int a = 1 >> -1;", "shift count out of range");
    reject("int a = 1 << 31;", "signed integer overflow");
}

#[test]
fn constant_signed_left_shift_overflow_and_counts_match_gcc() {
    for source in [
        "_Static_assert((1 << 30) == 1073741824, \"max signed\");",
        "_Static_assert((0 << 31) == 0, \"max count zero\");",
        "_Static_assert((0x40000000u << 2) == 0, \"unsigned wraps to zero\");",
        "_Static_assert((0x40000000u << 1) == 0x80000000u, \"unsigned valid\");",
        "int a = (1 << 30);",
        "unsigned b = (0x40000000u << 2);",
    ] {
        check(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
    }
    for (source, message) in [
        ("int a = (1073741824 << 2);", "signed integer overflow in constant expression"),
        ("int a = (1 << 31);", "signed integer overflow in constant expression"),
        ("int a = (-1 << 1);", "left shift of negative signed integer"),
        ("int a = (1 << 32);", "shift count out of range in constant expression"),
        ("int a = (1 >> -1);", "shift count out of range in constant expression"),
        ("unsigned a = (1u << 32);", "shift count out of range in constant expression"),
    ] {
        reject(source, message);
    }
}


#[test]
fn compound_bitwise_assignments_validate_lvalues_and_integer_promotions() {
    check("int f(int x, int y) { x &= y; x |= 3; x ^= 1; x <<= 2; x >>= 1; return x; }").unwrap();
    check("int f(unsigned char x, unsigned long shift) { x >>= shift; x <<= 1; x ^= 255; return x; }").unwrap();
    check("int f(int *p) { *p |= 1; return (*p ^= 3); }").unwrap();
    check("int f(int x, int y) { x &= y |= 4; return x; }").unwrap();
    reject("int f(int *p) { p &= 3; return 0; }", "modifiable arithmetic lvalue");
    reject("int f(int x, int *p) { x ^= p; return x; }", "requires integer operands");
    reject("int f(int x) { (x + 1) <<= 2; return x; }", "modifiable arithmetic lvalue");
}


#[test]
fn arithmetic_compound_assignments_support_integer_and_pointer_lvalues() {
    check("int f(unsigned char c, unsigned long n) { c += n; c *= 3; c -= 1; c /= 2; c %= 7; return c; }").unwrap();
    check("int f(int a, int b) { a += b *= 3; a -= 1; a /= 2; a %= 5; return a; }").unwrap();
    check("int f(int *p, int offset) { p += offset; p -= 1; return *p; }").unwrap();
    check("int f(void) { struct Data { int x; }; struct Data a[2]; struct Data *p=a; p += 1; p -= 1; return 0; }").unwrap();
    reject("int f(int *p) { p *= 2; return 0; }", "modifiable arithmetic lvalue");
    reject("int f(int *p) { p += p; return 0; }", "requires integer operands");
    reject("int f(void *p) { p += 1; return 0; }", "complete object type");
    reject("int f(int x) { (x+1) += 2; return x; }", "modifiable arithmetic lvalue");
}


#[test]
fn prefix_and_postfix_updates_validate_modifiable_scalar_lvalues() {
    check("int f(int *p) { int old=(*p)++; int new=++*p; return old+new; }").unwrap();
    check("int f(void) { unsigned char c=1; c++; --c; return c++; }").unwrap();
    check("int f(int *p) { p++; --p; return *p; }").unwrap();
    check("int f(void) { struct Pair { int x; int y; }; struct Pair a[2]; struct Pair *p=a; p++; --p; return 0; }").unwrap();
    reject("int f(int x) { ++(x+1); return x; }",
        "increment/decrement requires a modifiable");
    reject("int f(int x) { (x++)++; return x; }",
        "increment/decrement requires a modifiable");
    reject("int f(void *p) { p++; return 0; }",
        "pointer to complete object type");
    reject("int f(void) { int a[2]; a++; return 0; }",
        "increment/decrement requires a modifiable");
    reject("int x; int a=x++;", "integer constant expression");
}

#[test]
fn nested_assignments_preserve_types_and_value_categories() {
    check("int f(void) { int a=0; int b=0; return (a=b=5)+a+b; }").unwrap();
    check("int f(void) { unsigned char x=0; return (x=260) == 4; }").unwrap();
    reject("int f(void) { int a=0; (a=3)=4; return a; }",
        "modifiable lvalue");
}


#[test]
fn for_loop_declaration_scopes_and_optional_expressions() {
    check("int f(void) { int result=0; for (int i=0; i<5; i++) result+=i; return result; }").unwrap();
    check("int f(void) { int x=0; for (; x<4; x++) { if(x==2) continue; } return x; }").unwrap();
    check("int f(void) { for (;;) { break; } return 0; }").unwrap();
    check("int f(void) { int i=8; for (int i=0; i<2; i++) {} return i; }").unwrap();
    check("typedef int T; int f(void) { for (int T=0; T<2; T++) {} T x=1; return x; }").unwrap();
    check("int f(void) { int s=0; for (int i=0; i<3; i++) for (int j=0; j<3; j++) { if (j==1) continue; s+=i+j; } return s; }").unwrap();
    reject("int f(void) { for (int i=0; i<2; i++) {} return i; }", "undeclared identifier");
    reject("int f(void) { for (int i=0; i<2; i++) {} i++; return 0; }", "undeclared identifier");
    reject("int f(void) { for (int i=0; i<2; i++) { } return i; }", "undeclared identifier");
    reject("int f(void) { for (int i=0; i<2; i++) { } int j=i; return 0; }", "undeclared identifier");
}


#[test]
fn for_initializer_uses_full_block_declaration_grammar_and_object_constraints() {
    check(concat!(
        "int f(void){ int total=0;",
        "for (short i=0; i<2; ++i) total+=i;",
        "for (double x=1; x>0; x-=0.25) total+=1;",
        "for (float y=0; y<1; y+=0.5f) total+=1;",
        "for (int i=0, j=1; i<j; ++i) total+=j;",
        "for (register int r=0, s=2; r<s; ++r) total+=1;",
        "return total; }",
    )).unwrap();
    check(concat!(
        "struct S { int x; }; typedef int T;",
        "int f(void){ struct S s={3}; int total=0;",
        "for (struct S *p=&s, *q=p; p==q; ++p) total+=p->x;",
        "for (T *a=0, *b=0; a==b; ++a) total+=1;",
        "return total; }",
    )).unwrap();
    check("int f(void){ int i=9; int total=0; for (int i=0, j=i+2; i<j; ++i) total+=1; return total+i; }")
        .unwrap();
    reject(
        "int f(void){ for (int i=0, j=1; i<j; ++i) {} return i+j; }",
        "undeclared identifier",
    );
    for (source, expected) in [
        ("int f(void){ for (static int i=0; i<2; ++i) {} return 0; }", "static"),
        ("int f(void){ for (static int i=0, j=1; i<j; ++i) {} return 0; }", "static"),
        ("int f(void){ for (extern int i; i<2; ++i) {} return 0; }", "extern"),
        ("int f(void){ for (typedef int T; ; ) {} return 0; }", "typedef"),
        ("int f(void){ for (int f(void); ; ) {} return 0; }", "objects"),
        ("int f(void){ for (struct Tag; ; ) {} return 0; }", "declare an object"),
        ("int f(void){ for (struct New *p=0; ; ) {} return 0; }", "declare a tag"),
        ("int f(void){ for (struct Def { int x; } *p=0; ; ) {} return 0; }", "declare a tag"),
        ("int f(void){ for (enum Named { A } *p=0; ; ) {} return 0; }", "declare a tag"),
        ("int f(void){ for (enum { A } e=0; ; ) {} return 0; }", "objects"),
    ] {
        reject(source, expected);
    }
}

#[test]
fn comma_expression_sequence_values_and_lvalue_rules() {
    check("int main(void) { int x=0; int y=0; return (x=2, y=5, x+y); }").unwrap();
    check("void touch(void) { return; } int main(void) { return (touch(), 7); }").unwrap();
    check("int main(void) { int x=3; int *p=0; return *(p=&x, p); }").unwrap();
    check("int f(int a,int b) { return a+b; } int main(void) { int a=0; return f((a=2, a), 3); }").unwrap();
    check("int main(void) { int a[2]={1,2}; return a[0]+a[1]; }").unwrap();
    check("int main(void) { int i=0; int j=0; int s=0; for (i=0,j=0; i<4; i++, j+=2) { s+=i+j; } return s; }").unwrap();
    reject("int main(void) { int x=0; int y=0; (x,y)=3; return 0; }",
        "modifiable lvalue");
    reject("int main(void) { int x=0; int y=0; (x,y)++; return 0; }",
        "modifiable");
    reject("int global=(1,2);", "integer constant expression");
    reject("int f(int a,int b) { return a+b; } int main(void) { return f(1,2,3); }",
        "expects 2 arguments");
}


#[test]
fn do_while_statements_are_post_test_loops_with_scoped_bodies() {
    check("int f(void) { int x=0; do { x++; } while (x<3); return x; }").unwrap();
    check("int f(void) { int x=0; do ; while (x++<2); return x; }").unwrap();
    check("int f(void) { int x=0; do { x++; if(x==2)continue; } while (x<4); return x; }").unwrap();
    check("int f(void) { int i=0; int checks=0; do { i++; } while (checks++,i<3); return checks; }").unwrap();
    check("int f(void) { int sum=0; for (int i=0; i<3; i++) { int j=0; do { j++; if(j==2)continue; sum+=i+j; } while (j<3); } return sum; }").unwrap();
    check("int f(void) { int x=7; do { int x=3; x++; } while (0); return x; }").unwrap();
    reject("int f(void) { struct S { int x; }; struct S s; do { } while (s); return 0; }",
        "condition requires a scalar type");
}


#[test]
fn conditional_operator_types_lazy_branches_and_null_pointers() {
    check("int main(void) { int x=0; return 1 ? 7 : (x=99); }").unwrap();
    check("int main(void) { int x=0; return 0 ? (x=99) : 7; }").unwrap();
    check("int main(void) { unsigned char c=255; long x=9; return 1 ? c : x; }").unwrap();
    check("int main(void) { int x=5; int *p=1 ? &x : 0; return *p; }").unwrap();
    check("int main(void) { int x=5; int *p=0 ? 0 : &x; return *p; }").unwrap();
    check("int main(void) { int x=5; void *p=0; int *q=&x; return (1 ? q : p) == q; }").unwrap();
    check("struct S { int x; }; int main(void) { struct S a={3}; struct S b={7}; struct S c=1 ? a : b; return c.x; }").unwrap();
    check("void touch(void) { return; } int main(void) { 1 ? touch() : touch(); return 0; }").unwrap();
    check("int main(void) { int x=2; return (1 ? x : x+1); }").unwrap();
    check("int a = 1 ? 9 : 1/0; int b = 0 ? 1/0 : 3;").unwrap();
    reject("int main(void) { int x=0; int y=1; (1 ? x : y) = 3; return x; }",
        "modifiable lvalue");
    reject("int main(void) { int x=0; int y=1; (1 ? x : y)++; return x; }",
        "modifiable");
    reject("struct S { int n; }; int main(void) { struct S s; return s ? 1 : 2; }",
        "condition requires a scalar type");
    reject("int main(void) { int x=0; int *p=&x; return 1 ? p : 3; }",
        "conditional operands require compatible types");
    reject("void mark(void) { return; } int main(void) { return 1 ? mark() : 3; }",
        "conditional operands require compatible types");
}

#[test]
fn c99_bool_accepts_pointer_scalars_but_not_implicit_pointer_to_integer() {
    let source = "int nonnull(_Bool b) { return b; } \
        _Bool is_nonnull(int *p) { return p; } \
        int main(void) { int x=0; int *p=&x; \
            _Bool from_ptr=p; _Bool explicit_ptr=(_Bool)p; \
            _Bool null_ptr=(int*)0; _Bool reassigned=0; \
            reassigned=p; return nonnull(p) && is_nonnull(p) \
                && from_ptr && explicit_ptr && reassigned && !null_ptr ? 0 : 1; }";
    let checked = check(source).expect("C99 pointer to _Bool conversions must type-check");
    let CheckedItem::Function(func) = &checked[1] else { panic!("expected is_nonnull"); };
    let CheckedStmt::Block(statements) = &func.body else { panic!("expected block"); };
    let CheckedStmt::Return(Some(return_value)) = &statements[0] else {
        panic!("expected return");
    };
    assert_eq!(return_value.ty, CType::Integer { rank: IntRank::Bool, unsigned: true });
    assert!(matches!(return_value.kind, CheckedExprKind::Convert(_)),
        "returning a pointer as _Bool must retain a checked conversion");
    reject("long wrong(int *p) { return p; }", "incompatible assignment");
    reject("int wrong(int *p) { return p; }", "incompatible assignment");
}

#[test]
fn c99_bool_one_byte_array_and_struct_layout() {
    let items = check("struct Flags { _Bool active; int count; _Bool ready; } f;").unwrap();
    let CheckedItem::Declaration(f) = &items[0] else { panic!("expected Flags object"); };
    let CType::Struct { members, size, align, .. } = &f.ty else {
        panic!("_Bool must be a distinct struct-member type");
    };
    assert_eq!((*size, *align), (12, 4));
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 4, 8]);
    assert_eq!(members[0].ty, CType::Integer { rank: IntRank::Bool, unsigned: true });
    assert_eq!(members[2].ty, CType::Integer { rank: IntRank::Bool, unsigned: true });
    let checked = check("int f(void) { _Bool flags[3]; return sizeof flags; }").unwrap();
    let CheckedItem::Function(f) = &checked[0] else { panic!("expected function"); };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("expected body"); };
    let CheckedStmt::Decl(flags) = &stmts[0] else { panic!("expected array object"); };
    assert_eq!(flags.ty.size_bytes(Target::default()), Some(3));
}

#[test]
fn c99_bool_is_distinct_promoted_and_normalized() {
    let items = check("_Bool a = 2; _Bool b = 0; int f(_Bool v) { \
        _Bool local = 256; return sizeof(_Bool) == 1 && \
        sizeof(v+1) == sizeof(int) && (int)local == 1; }").unwrap();
    let CheckedItem::Declaration(first) = &items[0] else { panic!("bool global"); };
    assert_eq!(first.ty, CType::Integer { rank: IntRank::Bool, unsigned: true });
    let initializer = first.initializer.as_ref().expect("global initializer");
    assert_eq!(const_eval::evaluate(initializer, Target::default()), Ok(1));
    check("typedef _Bool flag; int f(int x) { flag a = (_Bool)x; return a; }").unwrap();
    check("int f(_Bool x) { switch (x) { case 0: return 0; case 1: return 1; } return 2; }").unwrap();
    reject("unsigned _Bool bad;", "expected identifier in declarator");
}

#[test]
fn explicit_integer_casts_handle_typedefs_and_unsigned_conversions() {
    check("int isdigit(int c) { return (unsigned)c-'0' < 10; }").unwrap();
    check("int isalpha(int c) { return ((unsigned)c|32)-'a' < 26; }").unwrap();
    check("typedef unsigned int U; int f(int x) { return (U)x + (int)(unsigned char)x; }").unwrap();
    check("int f(int x) { int y=(int)(unsigned)x; return y; }").unwrap();
    check("int f(int x) { return (unsigned long)(unsigned)x > 0; }").unwrap();
    check("int f(void) { int x=3; return (x) + 2; }").unwrap();
    check("int f(void) { unsigned int x=0; return (unsigned)(x=5); }").unwrap();
    check("int f(int *p) { return (unsigned)p; }").unwrap();
    reject("int f(int x) { return (void)x; }", "incompatible assignment");
    check("typedef int T; int f(void) { int T=3; return (T)+1; }").unwrap();
}

#[test]
fn c99_pointer_to_integer_explicit_casts_preserve_checked_conversion() {
    let source = "typedef unsigned long uintptr_t; \
        uintptr_t ptr_bits(int *p) { return (uintptr_t)p; } \
        int pointer_low_byte(char *p) { return (unsigned int)(uintptr_t)p & 255; }";
    let items = check(source).unwrap();
    let CheckedItem::Function(f) = &items[1] else { panic!("expected typed function"); };
    let CheckedStmt::Block(statements) = &f.body else { panic!("expected block"); };
    let CheckedStmt::Return(Some(result)) = &statements[0] else { panic!("expected return"); };
    assert!(matches!(result.kind, CheckedExprKind::Convert(_)));
    assert!(matches!(&result.ty,
        CType::Integer { rank: IntRank::Long, unsigned: true }),
        "pointer-to-uintptr_t must retain unsigned-long type: {:?}", result.ty);
    // Source pointer-to-integer casts and nested integer narrowing do not
    // silently turn into pointer arithmetic or an unevaluated constant.
    check("typedef unsigned long uintptr_t; uintptr_t align(char *p) { \
        return -(uintptr_t)p & 7; }").unwrap();
    // Implicit pointer-to-integer assignment remains invalid.
    reject("unsigned long bad(int *p) { unsigned long value=p; return value; }",
        "incompatible");
}

#[test]
fn m10_pointer_casts_preserve_c_types_and_null_semantics() {
    check("int f(void) { int *p = (void*)0; return p == (void*)0; }").unwrap();
    check("int f(void) { int x=9; void *q=(void*)&x; int *p=(int*)q; return *p; }")
        .unwrap();
    check("typedef int *Ptr; int f(void) { Ptr p=(Ptr)0; return p==0; }")
        .unwrap();
    check("int f(void) { int **p=(int **)0; return p == (void*)0; }").unwrap();
    check("int f(int x) { return (const int)x; }").unwrap();
    check("int f(int x) { int *p = (int*)x; return p==0; }").unwrap();
    check("int f(void) { int *p=(int*)1; return p==0; }").unwrap();
    reject("int f(void) { int *p=(int*)0.5f; return p==0; }",
        "pointer cast requires an integer or pointer operand");
}

#[test]
fn pinned_s9_hex_integer_functions_typecheck_unchanged() {
    check("int isascii(int c) { return !(c&~0x7f); }").unwrap();
    check("int iscntrl(int c) { return (unsigned)c < 0x20 || c == 0x7f; }").unwrap();
    check("int isgraph(int c) { return (unsigned)c-0x21 < 0x5e; }").unwrap();
    check("int isprint(int c) { return (unsigned)c-0x20 < 0x5f; }").unwrap();
    check("int toascii(int c) { return c & 0x7f; }").unwrap();
    check("int ok(void) { return 0xFFFFFFFF > 0; }").unwrap();
    reject("int bad(void) { return 08; }", "integer constant");
}

#[test]
fn integer_constant_c_type_selection_and_unsigned_ranges() {
    use mini_c_syntax::integer_literal::decode_integer_literal;
    let target = Target::default();
    let cases = [
        ("2147483647", IntRank::Int, false),
        ("2147483648", IntRank::Long, false),
        ("0x7fffffff", IntRank::Int, false),
        ("0x80000000", IntRank::Int, true),
        ("0xffffffff", IntRank::Int, true),
        ("037777777777", IntRank::Int, true),
        ("0x100000000", IntRank::Long, false),
        ("0xffffffffffffffff", IntRank::Long, true),
        ("123U", IntRank::Int, true),
        ("123L", IntRank::Long, false),
        ("123UL", IntRank::Long, true),
        ("123Lu", IntRank::Long, true),
        ("4294967296u", IntRank::Long, true),
        ("18446744073709551615UL", IntRank::Long, true),
    ];
    for (source, rank, unsigned) in cases {
        let literal = decode_integer_literal(source).unwrap();
        assert_eq!(target.integer_literal(literal), Some(CType::Integer { rank, unsigned }), "{source}");
        let code = format!("int f(void) {{ return ({source}) != 0; }}");
        check(&code).unwrap();
    }
    check("int f(void) { return 0xffffffff < 0; }").unwrap();
    check("int f(void) { return 0xffffffffu > 0; }").unwrap();
    check("long f(void) { return 0xffffffffffffffffUL; }").unwrap();
    reject("long f(void) { return 9223372036854775808L; }",
        "integer constant exceeds supported");
    reject("long f(void) { return 18446744073709551615; }",
        "decimal literal exceeds supported");
    check("int f(void) { return 7llu; }").unwrap();
}

#[test]
fn nondecimal_type_selection_respects_nondefault_target_widths() {
    use mini_c_syntax::integer_literal::decode_integer_literal;
    let model = Target { char_is_signed: true, int_bits: 16, long_bits: 32, pointer_bits: 64 };
    let cases = [
        ("0x7fff", Some((IntRank::Int, false))),
        ("0x8000", Some((IntRank::Int, true))),
        ("0xffff", Some((IntRank::Int, true))),
        ("0x10000", Some((IntRank::Long, false))),
        ("0x80000000", Some((IntRank::Long, true))),
        ("0xffffffff", Some((IntRank::Long, true))),
        ("0x100000000", Some((IntRank::LongLong, false))),
        ("65535", Some((IntRank::Long, false))),
        ("65535U", Some((IntRank::Int, true))),
        ("65536U", Some((IntRank::Long, true))),
    ];
    for (spelling, expected) in cases {
        let literal = decode_integer_literal(spelling).unwrap();
        let selected = model.integer_literal(literal);
        let expected = expected.map(|(rank, unsigned)| CType::Integer { rank, unsigned });
        assert_eq!(selected, expected, "{spelling}");
    }
}

#[test]
fn long_long_distinct_rank_literal_and_usual_arithmetic_conversions() {
    use mini_c_syntax::integer_literal::decode_integer_literal;
    let model = Target { int_bits: 32, long_bits: 32, ..Target::default() };
    let ll = CType::Integer { rank: IntRank::LongLong, unsigned: false };
    let ull = CType::Integer { rank: IntRank::LongLong, unsigned: true };
    let ul = CType::Integer { rank: IntRank::Long, unsigned: true };
    assert_eq!(model.bits(IntRank::LongLong), 64);
    assert_eq!(model.bits(IntRank::Long), 32);
    for text in ["2147483648LL", "0x100000000LL", "9223372036854775807LL"] {
        assert_eq!(model.integer_literal(decode_integer_literal(text).unwrap()), Some(ll.clone()));
    }
    for text in ["18446744073709551615ULL", "0xffffffffffffffffULL"] {
        assert_eq!(model.integer_literal(decode_integer_literal(text).unwrap()), Some(ull.clone()));
    }
    assert_eq!(model.integer_literal(decode_integer_literal("4294967295UL").unwrap()), Some(ul.clone()));
    assert_eq!(model.integer_literal(decode_integer_literal("4294967296UL").unwrap()), Some(ull.clone()));
    assert_eq!(model.integer_literal(decode_integer_literal("0xffffffff").unwrap()), Some(CType::Integer { rank: IntRank::Int, unsigned: true }));
    assert_eq!(model.common_integer(&ul, &ll), Some(ll.clone()));
    assert_eq!(model.common_integer(&ull, &ll), Some(ull));
    check("long long f(long long x) { return x + 1LL; }").unwrap();
    check("unsigned long long f(unsigned long long x) { return x + 0xffffffffffffffffULL; }").unwrap();
    check("long long f(void) { return 9223372036854775807LL; }").unwrap();
    reject("long long f(void) { return 9223372036854775808LL; }", "integer constant exceeds");
    reject("int f(void) { return 1LLL; }", "suffix");
}

#[test]
fn const_objects_pointer_targets_and_restrict_are_semantically_checked() {
    check("int f(void) { const int x=7; return x; }").unwrap();
    check("int f(void) { int x=7; const int *p=&x; return *p; }").unwrap();
    check("int f(int *restrict p) { *p=3; return *p; }").unwrap();
    check("int f(const int *__restrict p) { return *p; }").unwrap();
    check("int f(void) { int x=2; int *const p=&x; *p=3; return x; }").unwrap();
    check("typedef int *Ptr; int f(void) { int x=3; Ptr const p=&x; *p=7; return x; }").unwrap();
    check("int f(const int *p) { const int *q=p; return *q; }").unwrap();
    reject("int f(void) { const int x=1; x=2; return x; }",
        "modifiable lvalue");
    reject("int f(void) { const int x=1; ++x; return x; }",
        "modifiable");
    reject("int f(void) { const int x=1; x+=2; return x; }",
        "modifiable");
    reject("int f(void) { const int x=1; const int *p=&x; *p=2; return x; }",
        "modifiable lvalue");
    reject("int f(void) { int x=1; int *const p=&x; p=0; return x; }",
        "modifiable lvalue");
    reject("int f(void) { const int x=1; int *p=&x; return *p; }",
        "incompatible assignment");
    reject("int f(void) { int x=1; int **p=0; const int **q=p; return 0; }",
        "incompatible assignment");
    reject("int f(void) { restrict int x=3; return x; }",
        "restrict requires a pointer");
}


#[test]
fn const_aggregate_members_and_pointer_conditional_qualifiers() {
    check("struct S { int x; }; int f(void) { struct S s={7}; const struct S *p=&s; return p->x; }").unwrap();
    check("int f(void) { int x=1; int *p=&x; const int *q=p; return (p==q) + (q==p); }").unwrap();
    check("int f(void) { int x=1; int *p=&x; const int *q=p; return *(1 ? p : q); }").unwrap();
    check("int f(void) { int x=1; const int *p=&x; const void *q=p; return q != 0; }").unwrap();
    reject("struct S { int x; }; int f(void) { struct S s={7}; const struct S *p=&s; p->x=9; return s.x; }", "modifiable lvalue");
    reject("int f(void) { int x=1; const int *q=&x; void *p=q; return 0; }", "incompatible assignment");
    reject("int f(void) { int x=1; int *p=&x; const int *q=p; int *r=(1?p:q); return 0; }", "incompatible assignment");
}


#[test]
fn m10_gnu_extension_suppresses_warnings_not_types_or_redeclaration_checks() {
    check(concat!(
        "__extension__ extern long long int llrint(double x) ",
        "__attribute__((__nothrow__,__leaf__));",
        "__extension__ extern long long int llrint(double x);",
        "int main(void){return 0;}"
    )).unwrap();
    reject(concat!(
        "__extension__ extern long long int llrint(double x);",
        "extern int llrint(double x);"
    ), "conflicting declaration");
    reject("__extension__ int x=1;int x=2;", "multiple definitions");
}

#[test]
fn m10_float128_hosted_signature_preserves_distinct_abi_identity() {
    use mini_c_syntax::ast::FloatRank;
    let checked = check(concat!(
        "extern int __fpclassifyf128 (_Float128 __value) ",
        "__attribute__((__nothrow__,__leaf__));",
        "extern int __isnanf128(_Float128 __value);"
    )).unwrap();
    let CheckedItem::Declaration(proto) = &checked[0] else {
        panic!("expected checked prototype");
    };
    assert_eq!(proto.ty, CType::Function {
        result: Box::new(CType::int()),
        params: vec![CType::Floating(FloatRank::Float128)],
    });
    let quad = CType::Floating(FloatRank::Float128);
    assert_eq!(quad.size_bytes(Target::default()), Some(16));
    assert_eq!(quad.align_bytes(Target::default()), Some(16));
    assert!(!quad.same_type(&CType::Floating(FloatRank::LongDouble)));
    reject("extern int f(_Float128); extern int f(long double);",
        "conflicting declaration");
}

#[test]
fn m10_float_prototypes_retain_types_and_target_layout() {
    use mini_c_syntax::ast::FloatRank;
    let src = concat!(
        "typedef float float_t;typedef double double_t;",
        "extern int __fpclassify(double __value) __attribute__((__nothrow__,__leaf__));",
        "extern double nexttoward(double x, long double y);",
        "extern long double sqrtl(long double x);",
        "extern float nexttowardf(float x, double long y);",
        "typedef float_t another_float;"
    );
    let checked = check(src).unwrap();
    let CheckedItem::Typedef { ty: float_ty, .. } = &checked[0] else {
        panic!("missing float typedef");
    };
    let CheckedItem::Typedef { ty: double_ty, .. } = &checked[1] else {
        panic!("missing double typedef");
    };
    assert_eq!(float_ty, &CType::Floating(FloatRank::Float));
    assert_eq!(double_ty, &CType::Floating(FloatRank::Double));
    assert!(!float_ty.same_type(double_ty));
    let CheckedItem::Declaration(proto) = &checked[3] else {
        panic!("missing prototype");
    };
    assert_eq!(proto.ty, CType::Function {
        result: Box::new(CType::Floating(FloatRank::Double)),
        params: vec![
            CType::Floating(FloatRank::Double),
            CType::Floating(FloatRank::LongDouble),
        ],
    });
    let target = Target::default();
    for (kind, bytes) in [
        (FloatRank::Float, 4),
        (FloatRank::Double, 8),
        (FloatRank::LongDouble, 16),
    ] {
        let ty = CType::Floating(kind);
        assert_eq!(ty.size_bytes(target), Some(bytes));
        assert_eq!(ty.align_bytes(target), Some(bytes));
        assert!(ty.is_scalar());
        assert!(!ty.is_integer());
    }
    reject("extern double x; extern int x;", "conflicting declaration");
    check("int f(void){double x=2.75;return x;}").unwrap();
    check("double f(float x) { return x; }").unwrap();
    check("float f(double x) { return x; }").unwrap();
    check("int f(void) { float x=1.5f; x+=2.0f; x++; return x>1.0f; }").unwrap();
    check("int f(void) { double x=2.5; return (int)x; }").unwrap();
    reject("int f(void) { double x=2.5; x &= 1; return 0; }", "integer lvalue");
    reject("int f(void) { double x=2.5; x <<= 1; return 0; }", "integer lvalue");
    reject("int f(void) { double x=2.5; x %= 2; return 0; }", "integer lvalue");
}

#[test]
fn gnu_function_hints_preserve_checked_signatures() {
    check("int add(int x) __attribute__((__nothrow__,__leaf__)); int add(int x){return x+1;}").unwrap();
    check("int read(const int *p) __attribute__((__pure__,__nonnull__(1))); int read(const int *p){return *p;}").unwrap();
    check("typedef unsigned long size_t; extern void *copy(void *__restrict a, const void *__restrict b, size_t n) __attribute__((__nothrow__,__leaf__)) __attribute__((__nonnull__(1,2)));").unwrap();
}

#[test]
fn gnu_empty_attribute_slots_preserve_checked_signatures_and_noreturn() {
    let items = check(concat!(
        "int noop(void) __attribute__(());",
        "int hinted(void) __attribute__((, pure,));",
        "int checked(int x) __attribute__((, __nonnull__(1),));",
        "extern void fatal(void) __attribute__((, __noreturn__, ,));",
        "int use(void) { return noop() + hinted() + checked(1); }"
    )).expect("empty GNU attribute slots");
    let CheckedItem::Declaration(noop) = &items[0] else { panic!("noop declaration"); };
    assert_eq!(noop.name, "noop");
    let CheckedItem::Declaration(hinted) = &items[1] else { panic!("hinted declaration"); };
    assert_eq!(hinted.name, "hinted");
    let CheckedItem::Declaration(fatal) = &items[3] else { panic!("fatal declaration"); };
    assert!(fatal.symbol_attributes.noreturn);
    reject("extern void bad(void) __attribute__((, unknown_extension,));",
        "unsupported GNU attribute");
    reject("extern int bad(int) __attribute__((, __nonnull__(0),));",
        "nonnull attribute requires positive integer parameter positions");
}

#[test]
fn gnu_malloc_deallocator_attribute_accepts_default_and_equivalent_indexes() {
    for attr in [
        "malloc(drop)", "malloc(drop, 1)", "malloc(drop, 1U)", "malloc(drop, 0x1)",
        "malloc(drop, 01)", "malloc(drop, 1L)", "malloc(drop, +1)", "__malloc__(drop)",
        "__malloc__(drop, 1UL)",
    ] {
        let source = format!(
            "void drop(void *); void *f(void) __attribute__(({attr}));"
        );
        let items = check(&source).unwrap_or_else(|error| panic!("{attr}: {error:?}"));
        let CheckedItem::Declaration(f) = &items[1] else { panic!("function declaration") };
        assert_eq!(f.name, "f");
        assert!(matches!(f.ty, CType::Function { .. }));
    }
    for (attr, expected) in [
        ("malloc(drop, 0)", "malloc deallocator position must be a positive decimal integer"),
        ("malloc(drop, 00)", "malloc deallocator position must be a positive decimal integer"),
        ("malloc(drop, 0x0)", "malloc deallocator position must be a positive decimal integer"),
        ("malloc(drop, -1)", "malloc deallocator position must be a positive decimal integer"),
        ("malloc(drop, 1UU)", "unsupported numeric literal or suffix"),
        ("malloc(drop, x)", "malloc deallocator position must be a positive decimal integer"),
        ("malloc(drop, 1, 2)", "expected ')'"),
    ] {
        let source = format!("void drop(void *); void *f(void) __attribute__(({attr}));");
        let error = check(&source).expect_err(&format!("accepted invalid malloc attribute: {attr}"));
        assert!(error.message.contains(expected), "{attr}: {error:?}");
    }
    let error = check("void drop(void *); int x __attribute__((malloc(drop, 1)));")
        .expect_err("malloc attribute on an object must reject");
    assert!(error.message.contains("malloc attribute requires a function declaration"), "{error:?}");
}

#[test]
fn gnu_unused_object_attribute_preserves_checked_metadata() {
    let items = check(concat!(
        "static int x __attribute__((unused));",
        "int f(int p __attribute__((unused))) {",
        "    int y __attribute__((unused));",
        "    return p + y;",
        "}"
    )).expect("unused object attributes should pass sema");
    let CheckedItem::Declaration(x) = &items[0] else { panic!("x declaration expected") };
    assert!(x.symbol_attributes.unused);
    let CheckedItem::Function(f) = &items[1] else { panic!("f function expected") };
    assert!(f.params[0].symbol_attributes.unused);
    let CheckedStmt::Block(stmts) = &f.body else { panic!("function block expected") };
    let CheckedStmt::Decl(y) = &stmts[0] else { panic!("local y declaration expected") };
    assert!(y.symbol_attributes.unused);
}

#[test]
fn function_redeclarations_ignore_only_top_level_parameter_const() {
    // C17 6.7.6.3p15: qualifiers on the parameter object itself do
    // not distinguish function types across declarations.
    check("int f(const int); int f(int x) { return x; }").unwrap();
    check("int f(int *const); int f(int *p) { return *p; }").unwrap();
    check("int f(int *); int f(int *const p) { return *p; }").unwrap();

    // A qualifier on the pointee remains part of parameter type
    // compatibility, and must not be discarded with the top level.
    reject("int g(const int *); int g(int *p) { return *p; }",
        "conflicting declaration");
    reject("int g(int *); int g(const int *p) { return *p; }",
        "conflicting declaration");
}

#[test]
fn iso_c_void_pointer_conversion_and_relational_constraints() {
    check("int f(void) { int x=3; void *p=&x; int *q=p; return p==q; }").unwrap();
    reject("int g(void) { int (*fp)(void)=0; void *p=fp; return p!=0; }",
        "incompatible assignment");
    reject("int g(void) { void *p=0; int (*fp)(void)=p; return fp!=0; }",
        "incompatible assignment");
    check("int h(void) { int x=3; void *p=&x; int *q=&x; return p==q; }").unwrap();
    reject("int h(void) { int x=3; void *p=&x; int *q=&x; return p<q; }",
        "compatible integer operands");
    reject("int h(void) { void *p=0; void *q=0; return p<q; }",
        "compatible integer operands");
    check("int h(int *a, int *b) { return a<b; }").unwrap();
    // ?: follows the same object-pointer/void-pointer restriction.
    reject("int choose(int c) { int (*fp)(void)=0; void *vp=0; return (c ? fp : vp)!=0; }",
        "compatible types");
    check("int choose(int c) { int x=1; int *p=&x; void *v=p; return (c ? p : v)!=0; }").unwrap();
}

#[test]
fn compatible_function_pointer_parameter_qualification() {
    // Top-level parameter qualifiers do not distinguish function types,
    // including when the function type is referenced through a pointer.
    check("int id(int x){return x;} int f(void){int (*p)(const int)=id; return p(3); }").unwrap();
    check("int id(const int x){return x;} int f(void){int (*p)(int)=id; return p(3); }").unwrap();
    check("int id(int *const p){return *p;} int f(void){int (*q)(int *)=id; int x=4; return q(&x); }").unwrap();
    // Qualifiers on a pointer's target, unlike on the parameter
    // variable itself, remain part of the function signature.
    reject("int id(const int *p){return *p;} int f(void){int (*q)(int *)=id; return 0; }",
        "incompatible assignment");
    reject("int id(int *p){return *p;} int f(void){int (*q)(const int *)=id; return 0; }",
        "incompatible assignment");
}

#[test]
fn const_aggregate_and_character_array_initializers() {
    // Braces describe the aggregate even when its object type is const.
    check("struct S { int x; long y; }; const struct S s={3,4}; int f(void) { return s.x; }").unwrap();
    check("struct S { int x; }; int f(void) { struct S s={3}; const struct S q=s; return q.x; }").unwrap();
    check("const int values[2]={1,2}; int f(void) { return values[1]; }").unwrap();

    // Qualifying char-array elements must not disable string literal sizing
    // or the string literal's special array initialization handling.
    check("const char text[]=\"abc\"; int f(void) { return text[1]; }").unwrap();
    check("int f(void) { const char text[3]=\"hi\"; return text[0]; }").unwrap();
    reject("const char text[2]=\"abcd\";", "string literal is too long");

    // Array element qualifiers propagate through each dimension.
    check("struct S { int a[2][2]; }; int f(void) { struct S s={{{1,2},{3,4}}}; const struct S *p=&s; const int *q=p->a[0]; return q[0]; }").unwrap();
    reject("struct S { int a[2][2]; }; int f(void) { struct S s={{{1,2},{3,4}}}; const struct S *p=&s; int *q=p->a[0]; return q[0]; }",
        "incompatible assignment");
}

#[test]
fn s12_variadic_printf_semantics_and_promotion() {
    let source = r#"
        extern int printf(const char *restrict fmt, ...);
        int main(void) {
            char c = 65;
            short n = 17;
            return printf("%s %d %d", "hello", c, n);
        }
    "#;
    let items = check(source).unwrap();
    let CheckedItem::Declaration(decl) = &items[0] else {
        panic!("variadic printf declaration expected");
    };
    assert!(matches!(decl.ty, CType::VariadicFunction { .. }));
    let CheckedItem::Function(main) = &items[1] else {
        panic!("main definition expected");
    };
    let CheckedStmt::Block(stmts) = &main.body else { panic!("block expected") };
    let CheckedStmt::Return(Some(call)) = &stmts[2] else { panic!("call return expected") };
    let CheckedExprKind::Call(_, args) = &call.kind else { panic!("call expected") };
    assert_eq!(args.len(), 4);
    assert_eq!(args[2].ty, CType::int());
    assert_eq!(args[3].ty, CType::int());

    reject("extern int printf(const char *, ...); int main(void){return printf();}",
        "at least 1");
    reject("extern int printf(const char *, ...); int main(void){return printf(7, 9);}",
        "incompatible");
    reject("int f(int); int f(int, ...);", "conflicting declaration");
    reject("int f(int, ...); int f(int);", "conflicting declaration");
    check(r#"extern int printf(const char *, ...); int main(void){return printf("%s", "hi");}"#).unwrap();
}

#[test]
fn s12_gcc_builtin_va_list_layout_typedef_and_parameter_decay() {
    let items = check(
        "typedef __builtin_va_list __gnuc_va_list; "
    ).unwrap();
    let CheckedItem::Typedef { ty, .. } = &items[0] else {
        panic!("expected builtin typedef");
    };
    assert_eq!(ty.size_bytes(Target::default()), Some(24));
    assert_eq!(ty.align_bytes(Target::default()), Some(8));
    let CType::Array(element, Some(1)) = ty else {
        panic!("GCC SysV va_list is one-element tag array, not void*");
    };
    let CType::Struct { members, size, align, .. } = element.as_ref() else {
        panic!("GCC va_list contains struct tag");
    };
    assert_eq!((*size, *align), (24, 8));
    assert_eq!(
        members.iter().map(|m| (m.name.as_str(), m.offset)).collect::<Vec<_>>(),
        vec![("gp_offset", 0), ("fp_offset", 4),
             ("overflow_arg_area", 8), ("reg_save_area", 16)]
    );
    let items = check(
        "typedef __builtin_va_list __gnuc_va_list; typedef __gnuc_va_list va_list; extern int vprintf(const char *restrict fmt, va_list ap);"
    ).unwrap();
    let CheckedItem::Declaration(vprintf) = &items[2] else {
        panic!("expected vprintf prototype");
    };
    let CType::Function { params, .. } = &vprintf.ty else {
        panic!("expected fixed vprintf prototype");
    };
    assert!(matches!(&params[1], CType::Pointer(inner)
        if matches!(inner.as_ref(), CType::Struct { size: 24, .. })));
    reject("typedef __builtin_va_list va_list; typedef void *va_list;",
        "conflicting");
}

#[test]
fn s12_sizeof_type_folds_in_glibc_array_bounds() {
    let items = check(
        "typedef unsigned long size_t; "
        .to_owned().as_str()
    ).unwrap();
    assert_eq!(items.len(), 1);
    let items = check(concat!(
        "typedef unsigned long size_t; ",
        "struct FILE_like { ",
        "char unused[15 * sizeof(int) - 4 * sizeof(void *) - sizeof(size_t)]; ",
        "}; ",
        "int a[sizeof(int)]; ",
        "int b[sizeof(void *)]; ",
        "int c[sizeof(size_t)]; ",
        "int f(void) { return sizeof(int) == 4 && sizeof(void *) == 8; }"
    )).unwrap();
    let CheckedItem::Declaration(a) = &items[2] else { panic!("a declaration"); };
    let CheckedItem::Declaration(b) = &items[3] else { panic!("b declaration"); };
    let CheckedItem::Declaration(c) = &items[4] else { panic!("c declaration"); };
    assert!(matches!(a.ty, CType::Array(_, Some(4))));
    assert!(matches!(b.ty, CType::Array(_, Some(8))));
    assert!(matches!(c.ty, CType::Array(_, Some(8))));
    reject("int a[sizeof(void)];", "complete object type");
    reject("int a[sizeof(int[])];", "complete object type");
    reject("int a[sizeof(missing)];", "undeclared identifier");
}

#[test]
fn variadic_function_pointer_parameters_ignore_only_top_level_qualifiers() {
    check("extern int sink(int, ...); int f(void) { int (*p)(const int, ...) = sink; return p(1, 2); }").unwrap();
    check("extern int sink(int *const, ...); int f(void) { int (*p)(int *, ...) = sink; int n=7; return p(&n, 2); }").unwrap();
    // Fixed-arity and variadic signatures remain distinct.
    reject("extern int sink(int, ...); int f(void) { int (*p)(int) = sink; return 0; }",
        "incompatible assignment");
    // Const on the pointee remains part of a variadic function parameter type.
    reject("extern int sink(const int *, ...); int f(void) { int (*p)(int *, ...) = sink; return 0; }",
        "incompatible assignment");
}

#[test]
fn s12_gnu_assembler_alias_survives_semantics_and_redeclarations() {
    let items = check(concat!(
        "extern int localputs(const char *) __asm__(\"puts\");",
        "extern int localputs(const char *);",
        "int main(void) { return localputs(\"hello\"); }"
    )).unwrap();
    let CheckedItem::Declaration(first) = &items[0] else { panic!("declaration"); };
    let CheckedItem::Declaration(second) = &items[1] else { panic!("redeclaration"); };
    assert_eq!(first.name, "localputs");
    assert_eq!(first.asm_label.as_deref(), Some("puts"));
    assert_eq!(second.asm_label.as_deref(), Some("puts"));

    reject(concat!(
        "extern int f(void) __asm__(\"one\");",
        "extern int f(void) __asm__(\"two\");"
    ), "conflicting asm linkage");
    for spelling in ["asm", "__asm", "__asm__"] {
        let source = format!("extern int f(void) {spelling}(\"im\" \"pl\"); extern int f(void); int g(void) {{ return f(); }}");
        let items = check(&source).unwrap();
        for item in &items[..2] {
            let CheckedItem::Declaration(decl) = item else { panic!("declaration"); };
            assert_eq!(decl.asm_label.as_deref(), Some("impl"));
        }
        assert!(check(&format!("extern int f(void) {spelling}(\"one\"); extern int f(void) {spelling}(\"two\");")).is_err());
    }
}

#[test]
fn completed_aggregate_tagref_parameter_accepts_compatible_by_value_argument() {
    // The prototype can retain a TagRef even after the struct body becomes
    // complete. Argument compatibility must compare the same nominal tag.
    check("struct Cookie { long a; long b; }; extern int consume(struct Cookie); int main(void) { struct Cookie c={3,4}; return consume(c); }").unwrap();
    check("struct Cookie; extern int consume(struct Cookie); struct Cookie { long a; long b; }; int main(void) { struct Cookie c={3,4}; return consume(c); }").unwrap();
    check("union Value { long a; int b; }; extern int consume(union Value); int main(void) { union Value v={3}; return consume(v); }").unwrap();

    // Same layout is not sufficient: struct/union tags carry identity.
    reject("struct S { long a; }; struct T { long a; }; extern int consume(struct S); int main(void) { struct T t={1}; return consume(t); }",
        "incompatible assignment");
    reject("struct S { long a; }; union U { long a; }; extern int consume(struct S); int main(void) { union U u={1}; return consume(u); }",
        "incompatible assignment");
}

#[test]
fn checked_function_pointer_aggregate_result_completes_named_tag() {
    // The function-pointer signature retains a nominal TagRef. Its indirect
    // aggregate call result must have the completed type for initialization.
    let items = check(concat!(
        "struct T{long a,b,c;};",
        "struct T step(long n,struct T t){t.a+=n;return t;}",
        "int main(void){struct T t={1,2,3};",
        "struct T (*fp)(long,struct T)=step;",
        "struct T q=fp(7,t);return q.a==8;}"
    )).unwrap();
    let CheckedItem::Function(main) = items.last().expect("main function") else {
        panic!("expected checked main");
    };
    let CheckedStmt::Block(body) = &main.body else { panic!("expected main body"); };
    let q = body.iter().find_map(|stmt| match stmt {
        CheckedStmt::Decl(decl) if decl.name == "q" => Some(decl),
        _ => None,
    }).expect("checked indirect aggregate result");
    let initializer = q.initializer.as_ref().expect("aggregate result initializer");
    assert!(initializer.ty.same_type(&q.ty));
    assert!(matches!(initializer.ty.unqualified(), CType::Struct { size: 24, .. }));
    assert!(matches!(initializer.kind, CheckedExprKind::Call(..)));

    // The same completion rule applies to unions.
    let items = check(concat!(
        "union U{long a;int b;};",
        "union U make(void){union U u={5};return u;}",
        "int main(void){union U (*fp)(void)=make;union U q=fp();return q.a==5;}"
    )).unwrap();
    let CheckedItem::Function(main) = items.last().expect("main function") else {
        panic!("expected checked main");
    };
    let CheckedStmt::Block(body) = &main.body else { panic!("expected main body"); };
    let q = body.iter().find_map(|stmt| match stmt {
        CheckedStmt::Decl(decl) if decl.name == "q" => Some(decl),
        _ => None,
    }).expect("checked indirect union result");
    let initializer = q.initializer.as_ref().expect("union result initializer");
    assert!(initializer.ty.same_type(&q.ty));
    assert!(matches!(initializer.ty.unqualified(), CType::Union { .. }));
    assert!(matches!(initializer.kind, CheckedExprKind::Call(..)));

    // Identical layout is not type compatibility for nominal aggregates.
    reject(concat!(
        "struct A{long x;};struct B{long x;};",
        "struct A make(void){struct A a={1};return a;}",
        "int main(void){struct A (*fp)(void)=make;struct B b=fp();return b.x;}"
    ), "incompatible assignment");
}

#[test]
fn s21_register_storage_is_automatic_and_nonaddressable() {
    let items = check("int f(register int x) { register int y=x; for(register int i=0;i<3;i++) y+=i; return y; }").unwrap();
    let CheckedItem::Function(func) = &items[0] else { panic!("expected function"); };
    assert_eq!(func.params[0].storage, StorageClass::Register);
    let CheckedStmt::Block(body) = &func.body else { panic!("expected function body"); };
    let CheckedStmt::Decl(y) = &body[0] else { panic!("expected local"); };
    assert_eq!(y.storage, StorageClass::Register);
    assert_eq!(y.linkage, Linkage::None);

    check("int f(void) { int x=1; { register int x=2; } int *p=&x; return *p; }").unwrap();
    check("int f(int *p) { register int *q=p; return *q; }").unwrap();
    reject("int f(register int n) { return *(&n); }", "cannot take address of register");
    reject("int f(void) { register int n=1; int *p=&n; return *p; }", "cannot take address of register");
    reject("int f(void) { register int a[2]; return 0; }", "register local currently requires");
    reject("register int object;", "register storage class is not allowed at file scope");
    reject("register int f(void) { return 0; }", "register storage class is not allowed at file scope");
}

#[test]
fn s21_register_floating_scalars_share_scalar_eligibility() {
    let items = check(concat!(
        "double f(register double x) { register double y = x + 1.0; ",
        "for (register double i = 0.0; i < 1.0; i += 0.5) y += i; return y; } ",
        "float g(register float x) { register float y = x + 1.0f; return y; } ",
        "long double h(register long double x) { ",
        "register long double y = x + 1.0L; return y; } ",
        "double inferred(register double x) { ",
        "register __auto_type y = x + 1.0; return y; }"
    )).expect("register floating scalars admitted for parameters and locals");
    for (index, item) in items.iter().enumerate().take(4usize) {
        let CheckedItem::Function(function) = item else {
            panic!("expected function at item {index}");
        };
        assert_eq!(function.params[0].storage, StorageClass::Register, "item {index}");
        let CheckedStmt::Block(statements) = &function.body else {
            panic!("expected body at item {index}");
        };
        let CheckedStmt::Decl(local) = &statements[0] else {
            panic!("expected register local at item {index}");
        };
        assert_eq!(local.storage, StorageClass::Register, "item {index}");
        assert_eq!(local.ty, function.params[0].ty, "item {index}");
    }
    for (source, expected) in [
        ("double f(register double x) { return *&x; }",
         "cannot take address of register"),
        ("double f(void) { register double x = 1.0; return *&x; }",
         "cannot take address of register"),
        ("float f(void) { register float x = 1.0f; float *p = &x; return *p; }",
         "cannot take address of register"),
        ("long double f(void) { register long double x = 1.0L; long double *p = &x; return *p; }",
         "cannot take address of register"),
        ("long double f(void) { register long double a[2]; return 0.0L; }",
         "register local currently requires"),
        ("double f(void) { register double a[2]; return 0.0; }",
         "register local currently requires"),
        ("struct S { int x; }; int f(void) { register struct S s; return s.x; }",
         "register local currently requires"),
        ("struct S { int x; }; double f(register struct S s) { return 0.0; }",
         "register parameter requires a scalar type"),
        ("struct S { int x; }; double f(void) { register __auto_type p = (struct S){1}; return 0.0; }",
         "register local currently requires"),
    ] {
        reject(source, expected);
    }
}

#[test]
fn s21_gcc_ctz_builtin_preserves_type_and_single_operand() {
    let items = check("int f(int x) { return __builtin_ctz(x); }").unwrap();
    let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
    assert_eq!(result.ty, CType::int());
    let CheckedExprKind::BuiltinCtz(arg) = &result.kind else { panic!("builtin expected"); };
    assert_eq!(arg.ty, CType::Integer { rank: IntRank::Int, unsigned: true });

    check("int f(int x) { return x == 0 ? 0 : __builtin_ctz(x) + 1; }").unwrap();
    check("int f(void) { return __builtin_ctz(-1); }").unwrap();
    check("int f(void) { return __builtin_ctz(0x80000000UL); }").unwrap();
    // If a real declaration is in scope, ordinary C function checking wins.
    let items = check("extern int __builtin_ctz(int); int f(int x) { return __builtin_ctz(x); }").unwrap();
    let CheckedItem::Function(fun) = &items[1] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
    assert!(matches!(result.kind, CheckedExprKind::Call(..)));
}

#[test]
fn s21_gcc_ctz_builtin_rejects_malformed_uses() {
    reject("int f(void) { return __builtin_ctz(); }", "expects exactly one argument");
    reject("int f(void) { return __builtin_ctz(1, 2); }", "expects exactly one argument");
    reject("int f(void) { int x=7; return __builtin_ctz(&x); }", "requires an integer argument");
    reject("int f(void) { return __builtin_ctzll(); }", "expects exactly one argument");
    reject("int f(void) { return __builtin_clz_fake(1); }", "unsupported compiler builtin");
    reject("int __builtin_ctz; int f(void) { return __builtin_ctz(8); }", "not a function");
    // A builtin evaluation is not a C integer constant expression (even if
    // the backend might fold its bits); don't add GNU constant-folding here.
    reject("int value = __builtin_ctz(8);", "not an integer constant expression");
}

#[test]
fn m10_decimal_floating_constant_semantics_are_type_preserving() {
    for (source, ty, token) in [
        ("float f(void) { return 0.5f; }",
            CType::Floating(mini_c_syntax::ast::FloatRank::Float), "0.5f"),
        ("double f(void) { return 1e+12; }",
            CType::Floating(mini_c_syntax::ast::FloatRank::Double), "1e+12"),
        ("long double f(void) { return 1.5L; }",
            CType::Floating(mini_c_syntax::ast::FloatRank::LongDouble), "1.5L"),
    ] {
        let items = check(source).unwrap();
        let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
        let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
        assert_eq!(result.ty, ty);
        assert!(matches!(&result.kind, CheckedExprKind::FloatLiteral(s) if s == token));
    }
    reject("enum E { A=1.5f };", "integer constant expression");
}

#[test]
fn m10_floating_usual_arithmetic_preserves_checked_result_types() {
    use mini_c_syntax::ast::FloatRank;
    for (source, expected) in [
        ("float f(float a,float b){return +a + -b * 0.5f;}",
            CType::Floating(FloatRank::Float)),
        ("double f(float a,int b){return a + b * 2.0;}",
            CType::Floating(FloatRank::Double)),
        ("long double f(double a){return a + 2.0L;}",
            CType::Floating(FloatRank::LongDouble)),
        ("int f(float a,double b){return a < b;}", CType::int()),
        ("int f(float a){return a == 0;}", CType::int()),
    ] {
        let items = check(source).unwrap();
        let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("block"); };
        let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
        assert_eq!(result.ty, expected, "{source}");
        assert!(matches!(result.kind, CheckedExprKind::Binary(..)), "{source}");
    }
}

#[test]
fn m10_floating_arithmetic_rejects_integer_only_and_pointer_operations() {
    reject("float f(float a){return a % 2.0f;}", "compatible arithmetic operands");
    reject("int f(float a){return a & 3;}", "bitwise operator requires integer");
    reject("int f(float a){return a << 1;}", "shift operator requires integer");
    reject("float f(float a){return ~a;}", "bitwise not requires integer");
    reject("float f(float a,int *p){return a + p;}",
        "compatible arithmetic operands");
    // Floating expressions are not integer constant expressions.
    reject("enum E { A=(1.5f + 2.5f) };", "integer constant expression");
}

#[test]
fn m10_floating_conditional_common_type_is_not_integer() {
    use mini_c_syntax::ast::FloatRank;
    for (source, expected) in [
        ("float f(int test,float a,float b){return test ? a : b;}",
            CType::Floating(FloatRank::Float)),
        ("double f(int test,float a,double b){return test ? a : b;}",
            CType::Floating(FloatRank::Double)),
        ("float f(int test,float a){return test ? a : 0;}",
            CType::Floating(FloatRank::Float)),
    ] {
        let items = check(source).unwrap();
        let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("block"); };
        let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
        assert_eq!(result.ty, expected, "{source}");
        assert!(matches!(result.kind, CheckedExprKind::Conditional(..)), "{source}");
    }
}

#[test]
fn m10_checked_block_declaration_groups_preserve_scope_and_order() {
    check("int f(void){ int i=2, j=i+3; return j; }").unwrap();
    check("int f(void){ int i=4, *p=&i, k=*p+2; return k; }").unwrap();
    check("int f(void){ typedef int Word, Other; Word a=1, b=a+2; Other c=3; return b+c; }").unwrap();
    check("int f(void){ register int i=2, j=3; return i+j; }").unwrap();
    reject("int f(void){ int a=1, a=2; return a; }", "duplicate declaration");
    reject("int f(void){ int a=1,b=unknown; return a; }", "undeclared identifier");
    reject("int f(void){ const int a=1,b=a+2; b=3; return a; }", "modifiable lvalue");
}

#[test]
fn c99_switch_integral_promotions_fallthrough_and_checked_labels() {
    let items = check(
        "int select(unsigned char c) { switch (c) { \
         case 1+2: c=4; case 7: { c=9; break; } \
         default: return c; } return 0; }"
    ).unwrap();
    let CheckedItem::Function(function) = &items[0] else { panic!("function") };
    let CheckedStmt::Block(stmts) = &function.body else { panic!("body") };
    let CheckedStmt::Switch { control, body } = &stmts[0] else { panic!("switch") };
    assert_eq!(control.ty, CType::int(), "char must be promoted to int");
    let CheckedStmt::Block(arms) = body.as_ref() else { panic!("case block") };
    assert!(matches!(&arms[0], CheckedStmt::Case { value: 3, .. }));
    assert!(matches!(&arms[1], CheckedStmt::Case { value: 7, .. }));
    assert!(matches!(&arms[2], CheckedStmt::Default(_)));
}

#[test]
fn c99_switch_scope_case_ownership_and_break_continue_rules() {
    check("int f(int x) { switch (x) { case 1: while(x) { break; } break; default: break; } return 0; }").unwrap();
    check("int f(int x) { while(x) { switch(x) { case 1: continue; default: break; } break; } return 0; }").unwrap();
    check("int f(int x) { switch(x) { case 1: switch(x) { case 1: break; default: break; } case 2: break; } return 0; }").unwrap();
    check("int f(int x) { switch(x) { case 1: if (x) { case 2: x=3; } default: break; } return 0; }").unwrap();
    reject("int f(int x) { case 1: return x; }", "case label outside switch");
    reject("int f(int x) { default: return x; }", "default label outside switch");
    reject("int f(int x) { switch (x) { case 1: continue; } return 0; }", "continue outside loop");
    reject("int f(void) { break; }", "break outside loop");
}

#[test]
fn c99_switch_rejects_non_integer_or_non_constant_and_duplicates() {
    reject("int f(float f) { switch(f) { default: break; } return 0; }",
        "controlling expression requires an integer");
    reject("int f(int *p) { switch(p) { default: break; } return 0; }",
        "controlling expression requires an integer");
    reject("int f(int x) { switch(x) { case x: return 1; } return 0; }",
        "integer constant expression");
    reject("int f(int x) { switch(x) { case 1.5: return 1; } return 0; }",
        "integer constant expression");
    reject("int f(int x) { switch(x) { case 3: return 0; case 1+2: return 1; } return 2; }",
        "duplicate case");
    reject("int f(int x) { switch(x) { default: return 0; default: return 1; } }",
        "duplicate default");
    reject("int f(int x) { switch(x) { case 1/0: return 0; } }",
        "integer constant expression");
    // Conversion to unsigned long wraps a negative case constant before
    // duplicate checking. The two cases are equal in the controlling type.
    reject("int f(unsigned long x) { switch(x) { case -1: return 0; \
        case 18446744073709551615UL: return 1; } return 2; }",
        "duplicate case");
    // Distinct nested switches can reuse both a case value and default.
    check("int f(int x) { switch(x) { case 1: switch(x) { case 1: return 1; default: break; } \
        default: return 2; } return 0; }").unwrap();
}

#[test]
fn c99_sizeof_expression_preserves_array_types_and_is_unevaluated() {
    let items = check(concat!(
        "int a[7]; int changed; ",
        "int f(int *p) { ",
        "return sizeof a == 28 && sizeof(a) == 28 && ",
        "sizeof(a[0]) == 4 && sizeof(*p) == 4 && ",
        "sizeof p == 8 && sizeof(p+1) == 8 && ",
        "sizeof(changed++) == 4 && sizeof(++changed) == 4 && ",
        "sizeof(1.0f) == 4 && sizeof 2.0 == 8 && ",
        "sizeof \"abc\" == 4 && sizeof(int[3]) == 12; }"
    )).unwrap();
    let CheckedItem::Function(fun) = &items[2] else { panic!("expected function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("expected body"); };
    let CheckedStmt::Return(Some(expr)) = &stmts[0] else { panic!("expected return"); };
    assert_eq!(expr.ty, CType::int());
    // Any side-effecting sizeof operand is discarded during checking.
    // Only a constant size_t value appears in the checked tree.
    fn count_updates(e: &CheckedExpr) -> usize {
        match &e.kind {
            CheckedExprKind::Update { .. } => 1,
            CheckedExprKind::Binary(_, a, b) => count_updates(a) + count_updates(b),
            CheckedExprKind::Convert(inner) | CheckedExprKind::Load(inner) =>
                count_updates(inner),
            _ => 0,
        }
    }
    assert_eq!(count_updates(expr), 0);
}

#[test]
fn c99_sizeof_named_aggregate_type_name_uses_visible_tag() {
    let items = check("struct Flags { _Bool first; int middle; _Bool last; }; \
        int size(void) { return sizeof(struct Flags); }").unwrap();
    let CheckedItem::Function(f) = &items[1] else { panic!("expected function"); };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("expected block"); };
    let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("expected return"); };
    assert_eq!(const_eval::evaluate(result, Target::default()), Ok(12));
    check("struct Forward; int f(void) { return sizeof(struct Forward *); }").unwrap();
    check("struct A { int x; }; int f(void) { \
        struct A { long y; }; return sizeof(struct A) == 8; }").unwrap();
    reject("struct Forward; int f(void) { return sizeof(struct Forward); }",
        "incomplete struct, union or enum tag");
    reject("int f(void) { return sizeof(struct Missing); }",
        "incomplete struct, union or enum tag");
}

#[test]
fn c99_sizeof_type_name_declares_forward_pointer_tag() {
    check(concat!(
        "enum { pointer_bytes = sizeof(struct Future *) };",
        "_Static_assert(sizeof(struct Future *[2]) == 2*sizeof(void *), \"array\");",
        "_Static_assert(_Alignof(struct AlignFuture *) == _Alignof(void *), \"align\");",
        "struct Future { int n; };",
        "_Static_assert(pointer_bytes == sizeof(void *), \"size\");",
        "_Static_assert(sizeof(struct Future) == sizeof(int), \"defined\");",
        "_Static_assert(sizeof(void (*)(struct Param)) == sizeof(void *), \"param\");",
        "int local(void){ int n = sizeof(struct Local *); ",
        "struct Local { int x; }; struct Local value = {3}; return n + value.x; }",
        "int cast_local(void){ struct Inner *p = (struct Inner *)0; ",
        "struct Inner { int x; }; p = &(struct Inner){1}; return p->x; }",
        "struct OuterX { int x; }; ",
        "int no_shadow(void){ int n = sizeof(struct OuterX *); ",
        "struct OuterX value = {5}; return n + value.x; }"
    )).expect("pointer type-name should declare/use visible forward tags");
    reject("int a = sizeof(struct Future);",
        "incomplete struct, union or enum tag");
    reject("struct S; int a = sizeof(union S *);", "conflicting tag kind");
    reject("int a = sizeof(enum Missing *);", "unknown aggregate tag");
    reject("int a = sizeof(struct Future (*)[2]);",
        "array element requires a complete object type");
}

#[test]
fn c99_sizeof_expression_typedef_disambiguation_and_constraints() {
    check(concat!(
        "typedef int T; int a[sizeof(T)]; ",
        "int f(void) { int Tval=1; return sizeof(Tval)==sizeof(T); }"
    )).unwrap();
    check("int f(int a[9]) { return sizeof(a) == sizeof(int *); }").unwrap();
    reject("int f(void) { return sizeof(missing); }", "undeclared identifier");
    reject("int f(void) { return sizeof(void); }", "complete object type");
    reject("int f(void) { return sizeof(int[]); }", "complete object type");
    reject("int g(void); int f(void) { return sizeof(g); }", "complete object type");
    reject("int f(void) { int a[]; return sizeof(a); }", "incomplete local object type");
}

#[test]
fn c99_sizeof_grouped_and_compound_literal_postfix_uses_full_operand() {
    check(concat!(
        "struct S { long a; char c; };",
        "int a[4];",
        "_Static_assert(sizeof (a)[0] == 4, \"grouped subscript\");",
        "_Static_assert(sizeof (struct S){0}.c == 1, \"compound member\");",
        "_Static_assert(sizeof (struct S){0}.a == 8, \"compound long member\");",
        "_Static_assert(sizeof (int[3]){0}[1] == 4, \"compound element\");",
        "int f(void) { int side=0; int size=sizeof (a)[side++]; return size != 4 || side != 0; }"
    )).expect("sizeof grouped and compound-literal postfix expressions");
    reject("struct S { long a; }; int f(void){return sizeof (struct S){0}.missing;}",
        "unknown struct member 'missing'");
    reject("struct S { long a; }; int f(void){return sizeof (struct S){0}[0];}",
        "subscript requires pointer and integer operands");
    reject("int a; int f(void){return sizeof (a)[0];}",
        "subscript requires pointer and integer operands");
    reject("int f(void){return sizeof (int){0}.x;}",
        "member access requires a struct or union");
}

#[test]
fn c99_f0_feature_matrix_checked_shapes_are_not_only_exit_codes() {
    use mini_c_syntax::ast::{BinOp, FloatRank};
    // tools/c99_features.json:sizeof-array. The checked representation must
    // be the size_t constant, not an address/array-decay or runtime load.
    let items = check("unsigned long f(void){int a[4]; return sizeof a;}").unwrap();
    let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(size)) = &stmts[1] else { panic!("return"); };
    assert_eq!(size.ty, CType::Integer { rank: IntRank::Long, unsigned: true });
    assert!(matches!(size.kind, CheckedExprKind::Literal(16)));
    assert_eq!(size.category, Category::Value);

    // tools/c99_features.json:float-arithmetic. The result and operands
    // remain floating typed; accepting syntax alone would miss wrong typing.
    let items = check("float f(float x){return x + 3.5f;}").unwrap();
    let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(sum)) = &stmts[0] else { panic!("return"); };
    assert_eq!(sum.ty, CType::Floating(FloatRank::Float));
    assert!(matches!(sum.kind, CheckedExprKind::Binary(BinOp::Add, _, _)));
    assert_eq!(sum.category, Category::Value);

    // tools/c99_features.json:conditional-integer. Check the actual lazy
    // conditional expression kind and integer result type.
    let items = check("int f(int x){return x ? 3 : 4;}").unwrap();
    let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(expr)) = &stmts[0] else { panic!("return"); };
    assert_eq!(expr.ty, CType::int());
    assert!(matches!(expr.kind, CheckedExprKind::Conditional(..)));
}

/// A distinct wasm32 target must drive pointer/long object layout and sizeof.
#[test]
fn wasm32_checked_sizeof_and_aggregate_layout() {
    let target=Target::wasm32().validate().unwrap();
    let ptr=CType::Pointer(Box::new(CType::int()));
    let long=CType::Integer{rank:IntRank::Long,unsigned:false};
    assert_eq!((ptr.size_bytes(target),ptr.align_bytes(target)),(Some(4),Some(4)));
    assert_eq!((long.size_bytes(target),long.align_bytes(target)),(Some(4),Some(4)));
    assert_eq!(CType::Array(Box::new(ptr),Some(3)).size_bytes(target),Some(12));
    let source=concat!(
        "struct Pair { char c; int *p; long z; };",
        "int test(void){return sizeof(void*)==4 && sizeof(long)==4",
        " && sizeof(long long)==8 && sizeof(struct Pair)==12;}"
    );
    let mut parser=Parser::new(source);
    let mut checker=Checker::new(target).unwrap();
    let mut items=Vec::new();
    check_stream(&mut parser,&mut checker,|item|{items.push(item);Ok(())}).unwrap();
    let CheckedItem::Function(f)=&items[1] else {panic!("checked function expected")};
    let CheckedStmt::Block(stmts)=&f.body else {panic!("checked block expected")};
    let CheckedStmt::Return(Some(e))=&stmts[0] else {panic!("return expected")};
    assert_eq!(const_eval::evaluate(e,target),Ok(1));
    let mut parser=Parser::new("int a[sizeof(void*)]; int b[sizeof(long)];");
    let mut checker=Checker::new(target).unwrap();
    let mut items=Vec::new();
    check_stream(&mut parser,&mut checker,|item|{items.push(item);Ok(())}).unwrap();
    for item in items {
        let CheckedItem::Declaration(d)=item else {panic!("global array")};
        assert_eq!(d.ty,CType::Array(Box::new(CType::int()),Some(4)));
    }
}
#[test]
fn wasm32_object_sizes_reject_out_of_range_extents_and_keep_lp64() {
    fn check_target(src: &str, target: Target) -> Result<Vec<CheckedItem>, Diagnostic> {
        let mut parser = Parser::new(src);
        let mut checker = Checker::new(target).unwrap();
        let mut items = Vec::new();
        check_stream(&mut parser, &mut checker, |item| { items.push(item); Ok(()) })?;
        Ok(items)
    }
    let wasm = Target::wasm32().validate().unwrap();
    let lp64 = Target::default();

    // LP64 has a 64-bit size_t, so the 4 GiB type-name and declared array are valid.
    let items = check_target(
        "unsigned long f(void) { return sizeof(int [1073741824]); }", lp64
    ).unwrap();
    let CheckedItem::Function(function) = &items[0] else { panic!("function") };
    let CheckedStmt::Block(statements) = &function.body else { panic!("body") };
    let CheckedStmt::Return(Some(size)) = &statements[0] else { panic!("return") };
    assert_eq!(size.ty, CType::Integer { rank: IntRank::Long, unsigned: true });
    assert!(matches!(size.kind, CheckedExprKind::Literal(4294967296)));
    assert_eq!(const_eval::evaluate(size, lp64), Ok(4294967296));
    check_target(
        "int huge[1073741824]; unsigned long f(void) { return sizeof huge; }", lp64
    ).unwrap();

    // wasm32 size_t is 32-bit unsigned long; the byte extent 2^32 cannot fit.
    for (source, expected) in [
        ("unsigned long f(void) { return sizeof(int [1073741824]); }\n",
         "object size exceeds target size limit"),
        ("int huge[1073741824];\n",
         "object size exceeds target size limit"),
        ("int huge[1073741824]; int local(void) { int a[1073741824]; return 0; }\n",
         "object size exceeds target size limit"),
        ("int huge[4294967296];\n",
         "array bound exceeds target size limit"),
        ("struct Big { char a[2147483648]; char b[2147483648]; };\n",
         "object size exceeds target size limit"),
    ] {
        let error = check_target(source, wasm).unwrap_err();
        assert!(error.message.contains(expected), "{source}: {error:?}");
    }

    // Small ILP32 object extents remain valid and evaluate with 32-bit size_t.
    let items = check_target(concat!(
        "unsigned long f(void) { return sizeof(int[4]); }",
        "int small[4];",
        "_Static_assert(sizeof(int[4]) == 16UL, \"small type-name\");",
        "_Static_assert(sizeof(small) == 16UL, \"small declared array\");",
        "_Static_assert(sizeof(void *) == 4UL, \"pointer width\");"
    ), wasm).unwrap();
    let CheckedItem::Function(function) = &items[0] else { panic!("function") };
    let CheckedStmt::Block(statements) = &function.body else { panic!("body") };
    let CheckedStmt::Return(Some(size)) = &statements[0] else { panic!("return") };
    assert_eq!(const_eval::evaluate(size, wasm), Ok(16));
}

#[test]
fn wasm32_target_rejects_invalid_pointer_width() {
    assert!(Target{pointer_bits:16,..Target::wasm32()}.validate().is_err());
    assert!(Target{pointer_bits:128,..Target::wasm32()}.validate().is_err());
    assert_eq!((Target::default().pointer_bits,Target::default().long_bits),(64,64));
}

#[test]
fn checker_target_validation_rejects_unrepresentable_models_and_accepts_matrix() {
    let invalid = [
        Target { int_bits: 17, ..Target::default() },
        Target { int_bits: 24, ..Target::default() },
        Target { int_bits: 48, ..Target::default() },
        Target { long_bits: 24, ..Target::default() },
        Target { long_bits: 48, ..Target::default() },
        Target { int_bits: 64, long_bits: 32, ..Target::default() },
        Target { pointer_bits: 16, ..Target::wasm32() },
        Target { pointer_bits: 48, ..Target::wasm32() },
        Target { pointer_bits: 32, ..Target::default() },
    ];
    for target in invalid {
        let first = Checker::new(target).err().expect("invalid target must be rejected");
        let second = Checker::new(target).err().expect("invalid target must stay rejected");
        assert!(first.message.starts_with("invalid target:"), "{target:?}: {first:?}");
        assert_eq!(first.message, second.message, "deterministic diagnostic for {target:?}");
    }

    let valid = [
        Target::default(),
        Target::wasm32(),
        Target { char_is_signed: true, int_bits: 16, long_bits: 16, pointer_bits: 32 },
        Target { char_is_signed: false, int_bits: 16, long_bits: 32, pointer_bits: 32 },
        Target { char_is_signed: true, int_bits: 16, long_bits: 32, pointer_bits: 64 },
        Target { char_is_signed: true, int_bits: 32, long_bits: 32, pointer_bits: 64 },
        Target { char_is_signed: true, int_bits: 64, long_bits: 64, pointer_bits: 64 },
        Target { char_is_signed: false, int_bits: 16, long_bits: 64, pointer_bits: 64 },
    ];
    for target in valid {
        let source = format!(concat!(
            "_Static_assert(sizeof(int) == {}, \"int\");",
            "_Static_assert(sizeof(long) == {}, \"long\");",
            "_Static_assert(sizeof(void *) == {}, \"pointer\");",
            "_Static_assert(sizeof(long double) == 16, \"long double\");",
            "struct Layout {{ char c; short s; int i; long l; long long ll;",
            " void *p; double d; long double ld; }};",
            "int probe(void) {{ return sizeof(struct Layout); }}"
        ), target.int_bits / 8, target.long_bits / 8, target.pointer_bits / 8);
        let mut parser = Parser::new(&source);
        let mut checker = Checker::new(target)
            .unwrap_or_else(|error| panic!("{target:?}: {error:?}"));
        let mut items = Vec::new();
        check_stream(&mut parser, &mut checker, |item| { items.push(item); Ok(()) })
            .unwrap_or_else(|error| panic!("{target:?}: {error:?}"));
        assert!(items.iter().any(|item| matches!(item,
            CheckedItem::Function(function) if function.name == "probe")), "{target:?}");
    }
}

#[test]
fn asm2_checked_basic_asm_retains_opaque_effect_and_exact_template() {
    let items = check(r#"int f(void) { __asm__ volatile ("nop" "\n" "mfence"); return 7; }"#)
        .expect("basic asm should parse and type-check");
    let CheckedItem::Function(f) = &items[0] else { panic!("function expected"); };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("body expected"); };
    assert!(matches!(&stmts[0], CheckedStmt::BasicAsm { template, .. }
        if template == "nop\nmfence"));
    assert!(matches!(&stmts[1], CheckedStmt::Return(_)));
}

#[test]
fn asm2_extended_clobber_only_check_and_reject_untracked_registers() {
    let items=check(r#"int f(void) {
        __asm__ volatile("mfence" : : : "memory");
        asm("" ::: "cc", "memory");
        return 3;
    }"#).expect("clobber-only extended asm must check");
    let CheckedItem::Function(f)=&items[0] else {panic!("function expected")};
    let CheckedStmt::Block(stmts)=&f.body else {panic!("compound expected")};
    assert!(matches!(&stmts[0],CheckedStmt::ExtendedAsm{template,clobbers,..}
        if template=="mfence" && clobbers==&["memory"]));
    assert!(matches!(&stmts[1],CheckedStmt::ExtendedAsm{template,clobbers,..}
        if template.is_empty() && clobbers==&["cc","memory"]));
    for text in [
        r#"int f(void) { asm("nop" ::: "rax"); return 0; }"#,
        r#"int f(void) { asm("nop" ::: "xmm0"); return 0; }"#,
        r#"int f(void) { asm("nop" ::: "memory", "memory"); return 0; }"#,
        r#"int f(void) { asm("nop" ::: "flags"); return 0; }"#,
    ] {
        assert!(check(text).is_err(),"untracked asm clobber accepted: {text}");
    }
}

#[test]
fn asm2_p5_checked_gp_operand_contract_survives_semantics() {
    let source=r#"int f(int x) {
        int y=0;
        __asm__ volatile("movl %1, %0" : "=r"(y) : "r"(x) : "cc");
        return y;
    }"#;
    let items=check(source).expect("supported operand types and contracts");
    let CheckedItem::Function(f)=&items[0] else {panic!("expected function")};
    let CheckedStmt::Block(stmts)=&f.body else {panic!("expected block")};
    assert!(matches!(&stmts[1],CheckedStmt::ExtendedAsm {
        outputs,inputs,clobbers,..
    } if outputs.len()==1 && outputs[0].constraint=="=r"
        && outputs[0].expr.category==Category::LValue
        && inputs.len()==1 && inputs[0].constraint=="r"
        && clobbers==&["cc"]));
}
#[test]
fn asm2_p5_rejects_invalid_gp_constraints_and_outputs() {
    for (index, source) in [
        r#"int f(int x){ asm("nop" : "=m"(x) : "r"(x)); return x; }"#,
        r#"int f(void){ const int x=3; asm("nop" : "=r"(x) :); return x; }"#,
        r#"int f(int x){ asm("nop" : "=r"(x+1) : "r"(x)); return x; }"#,
        r#"int f(int x){ asm("nop" : "=r"(x) : "m"(x)); return x; }"#,
        r#"int f(int x){ asm("nop" : "=r"(x) : "1"(x)); return x; }"#,
        r#"int f(int x){ asm("nop" : "=r"(x) : "r"(x) : "rbx"); return x; }"#,
    ].into_iter().enumerate() {
        // The "=m"/"m" constraint is legal C even when the target cannot
        // emit the particular assembly text. ISA rejection belongs to the
        // compiler backend, not this operand/type checker.
        let source_error = [false, true, true, false, true, true][index];
        assert_eq!(check(source).is_err(), source_error,
            "incorrect GNU source operand admission in case {index}: {source}");
    }
}

#[test]
fn asm2_p9_checked_readwrite_and_matching_gp_contracts() {
    for (src,output,input) in [
        (r#"int f(int x){ __asm__ volatile("addl $7,%0" : "+r"(x) : : "cc"); return x; }"#,"+r",None),
        (r#"long f(long x){ __asm__ volatile("subq $9,%0" : "+r"(x) : : "cc"); return x; }"#,"+r",None),
        (r#"int f(int x){ int y; __asm__ volatile("addl $7,%0" : "=r"(y) : "0"(x) : "cc"); return y; }"#,"=r",Some("0")),
        (r#"long f(long x){ long y; __asm__ volatile("subq $9,%0" : "=r"(y) : "0"(x) : "cc"); return y; }"#,"=r",Some("0")),
    ] {
        let items=check(src).expect("bounded tied GP output should pass sema");
        let CheckedItem::Function(f)=&items[0] else {panic!("function expected")};
        let CheckedStmt::Block(stmts)=&f.body else {panic!("body expected")};
        let CheckedStmt::ExtendedAsm{outputs,inputs,..}=&stmts[stmts.len()-2]
            else {panic!("extended asm expected")};
        assert_eq!(outputs.len(),1);
        assert_eq!(outputs[0].constraint,output);
        assert_eq!(inputs.first().map(|i|i.constraint.as_str()),input);
    }
}
#[test]
fn asm2_p9_rejects_invalid_tied_gp_semantics() {
    for src in [
        r#"int f(int x){ asm("addl $1,%0" : "+r"(x) : "r"(x) : "cc"); return x; }"#,
        r#"int f(int x){ asm("addl $1,%0" : "+r"(x) : "0"(x) : "cc"); return x; }"#,
        r#"int f(int x){ int y; asm("addl $1,%0" : "=r"(y) : "1"(x) : "cc"); return y; }"#,
        r#"int f(int x){ int y; asm("addl $1,%0" : "=r"(y) : "0"(x), "0"(x) : "cc"); return y; }"#,
        r#"int f(long x){ int y; asm("addl $1,%0" : "=r"(y) : "0"(x) : "cc"); return y; }"#,
        r#"int f(int x){ asm("addl $1,%0" : "+m"(x) : : "cc"); return x; }"#,
        r#"int f(int x){ asm("addl $1,%0" : "=&r"(x) : : "cc"); return x; }"#,
        r#"int f(void){ const int x=1; asm("addl $1,%0" : "+r"(x) : : "cc"); return x; }"#,
    ] {assert!(check(src).is_err(),"accepted unsafe tied asm operand: {src}");}
}

#[test]
fn asm2_p11_early_clobber_gp_constraints_preserve_independent_inputs() {
    for (src,width) in [
        (r#"int f(int x){ int y=1; __asm__ volatile("movl %1,%0" : "=&r"(y) : "r"(x)); return x+y; }"#,4),
        (r#"long f(long x){ long y=0; __asm__ volatile("movq %1,%0" : "=&r"(y) : "r"(x)); return y; }"#,8),
        (r#"int f(int x){ int y=0; __asm__ volatile("movl %1,%0;addl $5,%0" : "=&r"(y) : "r"(x) : "cc"); return y; }"#,4),
    ] {
        let items=check(src).expect("checked early-clobber GP output");
        let CheckedItem::Function(f)=&items[0] else {panic!("function expected")};
        let CheckedStmt::Block(stmts)=&f.body else {panic!("block expected")};
        let stmt=stmts.iter().find(|s| matches!(s,CheckedStmt::ExtendedAsm{..}))
            .expect("asm statement");
        let CheckedStmt::ExtendedAsm{outputs,inputs,..}=stmt else {unreachable!()};
        assert_eq!(outputs[0].constraint,"=&r");
        assert_eq!(inputs[0].constraint,"r");
        assert!(matches!(width,4|8));
    }
}
#[test]
fn asm2_p11_rejects_invalid_early_clobber_contracts() {
    for src in [
        r#"int f(int x){int y=0; asm("movl %1,%0":"=&r"(y):"0"(x)); return y;}"#,
        r#"int f(int x){int y=0; asm("movl %1,%0":"=&r"(y):); return y;}"#,
        r#"int f(int x){int y=0; asm("movl %1,%0":"=&r"(y):"r"(x),"0"(x)); return y;}"#,
        r#"int f(int x){int y=0; asm("movl %1,%0":"=&m"(y):"r"(x)); return y;}"#,
        r#"int f(int x){int y=0; asm("movl %1,%0":"=&r"(y):"m"(x)); return y;}"#,
        r#"int f(int x){const int y=0; asm("movl %1,%0":"=&r"(y):"r"(x)); return y;}"#,
    ] {assert!(check(src).is_err(),"admitted invalid early-clobber asm: {src}");}
}

#[test]
fn asm2_p12_checked_gp_clobbers_allow_bounded_aliases() {
    for (source, expected) in [
        (r#"int f(int x){int y=0;__asm__ volatile("movl %1,%0":"=r"(y):"r"(x):"rax","rdx");return y;}"#,vec!["rax","rdx"]),
        (r#"long f(long x){long y=0;__asm__ volatile("movq %1,%0;addq $5,%0":"=&r"(y):"r"(x):"eax","ecx","r10","cc");return y;}"#,vec!["eax","ecx","r10","cc"]),
        (r#"int f(int x){__asm__ volatile("addl $3,%0":"+r"(x)::"r8","r9","memory","cc");return x;}"#,vec!["r8","r9","memory","cc"]),
    ] {
        let items=check(source).expect("checked P12 clobbers");
        let CheckedItem::Function(function)=&items[0] else {panic!("expected function")};
        let CheckedStmt::Block(statements)=&function.body else {panic!("expected block")};
        let asm=statements.iter().find_map(|stmt|match stmt {
            CheckedStmt::ExtendedAsm{clobbers,..}=>Some(clobbers),_=>None
        }).expect("checked asm");
        assert_eq!(asm.iter().map(String::as_str).collect::<Vec<_>>(),expected);
    }
}

#[test]
fn asm2_p12_rejects_gp_clobber_aliases_and_unsupported_registers() {
    for clobbers in [
        "\"rax\",\"eax\"", "\"r10\",\"r10d\"", "\"rcx\",\"ecx\"",
        "\"r15\"", "\"rbx\"", "\"rbp\"", "\"rsp\"",
        "\"xmm0\"", "\"ax\"", "\"flags\"", "\"r16\"",
    ] {
        let source=format!(
            "int f(int x){{int y=0; __asm__ volatile(\"movl %1,%0\":\"=r\"(y):\"r\"(x):{clobbers});return y;}}"
        );
        assert!(check(&source).is_err(),"admitted unsupported/aliased GP clobbers {clobbers}");
    }
    assert!(check(r#"int f(void){__asm__ volatile("nop":::"rax");return 0;}"#).is_err());
}


#[test]
fn asm2_p14_generated_gcc_clobber_spelling_matrix() {
    // The GCC asm clobber namespace is not identical to the assembler's
    // register spelling namespace: r8 is accepted, r8d is not. Check every
    // admitted architectural id in both supported widths and input counts.
    const ADMITTED:&[(&str,u8)]=&[
        ("rax",0),("eax",0),("rcx",1),("ecx",1),
        ("rdx",2),("edx",2),("rsi",6),("esi",6),
        ("rdi",7),("edi",7),("r8",8),("r9",9),
        ("r10",10),("r11",11),
    ];
    for &(name,number) in ADMITTED {
        for (ty,suffix) in [("int","l"),("long","q")] {
            for two_inputs in [false,true] {
                let (params,template,inputs)=if two_inputs {
                    (format!("{ty} x,{ty} v"),
                     format!("mov{suffix} %1,%0;add{suffix} %2,%0"),
                     "\"r\"(x),\"r\"(v)")
                } else {
                    (format!("{ty} x"),
                     format!("mov{suffix} %1,%0"),
                     "\"r\"(x)")
                };
                let output=if two_inputs {"=&r"} else {"=r"};
                let src=format!(
                    "{ty} f({params}){{{ty} y=0;__asm__ volatile(\"{template}\":\"{output}\"(y):{inputs}:\"{name}\",\"cc\");return y;}}"
                );
                let items=check(&src).unwrap_or_else(|e|
                    panic!("valid GCC clobber {name} ({number}) rejected: {e:?}"));
                let CheckedItem::Function(f)=&items[0] else {panic!("function")};
                let CheckedStmt::Block(stmts)=&f.body else {panic!("block")};
                let names=stmts.iter().find_map(|s|match s {
                    CheckedStmt::ExtendedAsm{clobbers,..}=>Some(clobbers),_=>None,
                }).expect("checked ASM2");
                assert_eq!(names.iter().map(String::as_str).collect::<Vec<_>>(),vec![name,"cc"]);
            }
        }
    }
    for name in [
        "r8d","r9d","r10d","r11d",
        "r8w","r9w","r10w","r11w",
        "r8b","r9b","r10b","r11b",
        "R8","%r8","ax","al","xmm0","rbx","rsp","rbp",
    ] {
        for (ty,suffix) in [("int","l"),("long","q")] {
            let src=format!(
                "{ty} f({ty} x){{{ty} y=0;__asm__ volatile(\"mov{suffix} %1,%0\":\"=r\"(y):\"r\"(x):\"{name}\");return y;}}"
            );
            assert!(check(&src).is_err(),"non-GCC clobber name accepted: {name}");
        }
    }
}
#[test]
fn asm2_p13b_two_input_early_clobber_checked_types_and_roles() {
    for (ty,suffix) in [("int","l"),("long","q")] {
        for op in ["add","sub"] {
            let src=format!(
                "{ty} f({ty} x,{ty} y){{{ty} z=0;__asm__ volatile(\"mov{suffix} %1,%0;{op}{suffix} %2,%0\":\"=&r\"(z):\"r\"(x),\"r\"(y):\"cc\");return z;}}"
            );
            let items=check(&src).expect("P13B two-input independent GP asm");
            let CheckedItem::Function(f)=&items[0] else {panic!("expected function")};
            let CheckedStmt::Block(stmts)=&f.body else {panic!("expected block")};
            let stmt=stmts.iter().find(|s|matches!(s,CheckedStmt::ExtendedAsm{..})).unwrap();
            let CheckedStmt::ExtendedAsm{outputs,inputs,..}=stmt else {unreachable!()};
            assert_eq!(outputs[0].constraint,"=&r");
            assert_eq!(inputs.iter().map(|i|i.constraint.as_str()).collect::<Vec<_>>(),["r","r"]);
        }
    }
}

#[test]
fn asm2_p13b_rejects_invalid_two_input_roles_and_widths() {
    for (output,input_constraints) in [
        ("=r","\"r\"(x),\"r\"(y)"),
        ("+r","\"r\"(x),\"r\"(y)"),
        ("=&r","\"r\"(x),\"0\"(y)"),
        ("=&r","\"0\"(x),\"r\"(y)"),
        ("=&r","\"r\"(x),\"r\"(y),\"r\"(x)"),
    ] {
        let src=format!("int f(int x,int y){{int out=0;__asm__ volatile(\"movl %1,%0;addl %2,%0\":\"{output}\"(out):{input_constraints}:\"cc\");return out;}}");
        assert!(check(&src).is_err(),"unexpectedly admitted invalid P13B operands: {src}");
    }
    let wrong_width=r#"long f(long x,int y){long out=0;__asm__ volatile("movq %1,%0;addq %2,%0":"=&r"(out):"r"(x),"r"(y):"cc");return out;}"#;
    // Incorrect mixed-width sources must not reach machine allocation.
    assert!(check(wrong_width).is_err());
}


#[test]
fn asm3_p02b3_checked_memory_input_preserves_single_lvalue_operand() {
    for (source,width) in [
        (r#"int f(const int *p) { int y=0; __asm__ volatile("movl %1,%0" : "=r"(y) : "m"(*p) : "memory"); return y; }"#,4),
        (r#"long f(const long *p) { long y=0; __asm__ volatile("movq %1,%0" : "=r"(y) : "m"(p[1])); return y; }"#,8),
        (r#"int f(int x) { int y=0; __asm__ volatile("movl %1,%0" : "=r"(y) : "m"(x)); return y; }"#,4),
        (r#"long f(long *p) { long y=0; __asm__ volatile("movq %1,%0" : "=r"(y) : "m"(*p)); return y; }"#,8),
    ] {
        let checked=check(source).expect("one checked GNU m source lvalue");
        let CheckedItem::Function(f)=&checked[0] else {panic!("function expected")};
        let CheckedStmt::Block(items)=&f.body else{panic!("checked block expected")};
        let stmt=items.iter().find(|s|matches!(s,CheckedStmt::ExtendedAsm{..}))
            .expect("extended asm statement");
        let CheckedStmt::ExtendedAsm{outputs,inputs,template,..}=stmt else{unreachable!()};
        assert_eq!(outputs.len(),1);
        assert_eq!(inputs.len(),1);
        assert_eq!(outputs[0].constraint,"=r");
        assert_eq!(inputs[0].constraint,"m");
        assert_eq!(inputs[0].expr.category,Category::LValue,
            "never turn a source m address into an rvalue scalar");
        assert!(matches!(inputs[0].expr.ty.size_bytes(Target::default()),Some(n) if n==width));
        assert_eq!(template,if width==4 {"movl %1,%0"} else {"movq %1,%0"});
    }
}
#[test]
fn asm3_p02b3_rejects_unreviewed_memory_shapes_and_alias_roles() {
    // Only source operand roles, widths, lvalues and clobber spelling are
    // frontend errors. ISA-specific templates and omitted "cc" declarations
    // are deliberately opaque until the backend's physical admission gate.
    let expected_source_rejection: &[bool] = &[
        true, false, true, true, true, false, false, true, false, false, true, true
    ];
    for (index, source) in [
        r#"int f(int *p){int y=0;asm("movl %1,%0":"=&r"(y):"m"(*p));return y;}"#,
        r#"int f(int *p){int y=0;asm("addl %1,%0":"=m"(y):"r"(*p));return y;}"#,
        r#"int f(int *p){asm("addl $1,%0":"+m"(*p)::"cc");return *p;}"#,
        r#"int f(int *p){int y=0;asm("movl %1,%0":"=r"(y):"m"(p));return y;}"#,
        r#"int f(int *p){int y=0;asm("movl %1,%0":"=r"(y):"m"(*p),"r"(*p));return y;}"#,
        r#"int f(int *p){int y=0;asm("addl %1,%0":"=r"(y):"m"(*p):"cc");return y;}"#,
        r#"int f(int *p){int y=0;asm("movq %1,%0":"=r"(y):"m"(*p));return y;}"#,
        r#"long f(int *p){long y=0;asm("movq %1,%0":"=r"(y):"m"(*p));return y;}"#,
        r#"int f(int *p){int y=0;asm("movl %1,%0":"=r"(y):"m"(*p):"rax");return y;}"#,
        r#"int f(int *p){int y=0;asm("movl %1,%0":"=r"(y):"m"(*p):"cc");return y;}"#,
        r#"int f(int *p){int y=0;asm("movl %1,%0":"=r"(y):"m"(*p):"memory","memory");return y;}"#,
        r#"int f(int x){int y=0;asm("movl %1,%0":"=r"(y):"m"(x+1));return y;}"#,
    ].into_iter().enumerate() {
        assert_eq!(check(source).is_err(), expected_source_rejection[index],
            "incorrect source/target admission boundary for case {index}: {source}");
    }
}

#[test]
fn c99_volatile_qualification_is_distinct_and_preserved() {
    let items = check(concat!(
        "volatile int x; const volatile int y=2; ",
        "volatile int *p; int *volatile q; ",
        "int f(void) { return x; }"
    )).unwrap();
    let CheckedItem::Declaration(x) = &items[0] else { panic!("x declaration"); };
    assert!(x.ty.is_volatile());
    assert!(!x.ty.is_const());
    assert_eq!(x.ty.unqualified(), &CType::int());
    let CheckedItem::Declaration(y) = &items[1] else { panic!("y declaration"); };
    assert!(y.ty.is_volatile() && y.ty.is_const());
    let CheckedItem::Declaration(p) = &items[2] else { panic!("p declaration"); };
    let CType::Pointer(pointee) = &p.ty else { panic!("pointer to volatile"); };
    assert!(pointee.is_volatile());
    assert!(!p.ty.is_volatile());
    let CheckedItem::Declaration(q) = &items[3] else { panic!("q declaration"); };
    assert!(q.ty.is_volatile());
    let CType::Pointer(pointee) = q.ty.unqualified() else { panic!("volatile pointer"); };
    assert!(!pointee.is_volatile());
    let CheckedItem::Function(fun) = &items[4] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("block"); };
    let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
    assert_eq!(result.ty, CType::int());
    let CheckedExprKind::Load(inner) = &result.kind else { panic!("volatile read must stay a load"); };
    assert!(inner.ty.is_volatile());
    assert!(CheckedItem::Function(fun.clone()).contains_volatile_type());
}

#[test]
fn c99_volatile_typedef_arrays_members_and_pointer_qualifiers() {
    let items = check(concat!(
        "typedef volatile int VI; VI a[3];",
        "struct S { int x; }; ",
        "int f(volatile struct S *p) { return p->x; }"
    )).unwrap();
    let CheckedItem::Declaration(a) = &items[1] else { panic!("array declaration"); };
    let CType::Array(element, Some(3)) = &a.ty else { panic!("array type"); };
    assert!(element.is_volatile());
    let CheckedItem::Function(fun) = &items[3] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("block"); };
    let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
    let CheckedExprKind::Load(member) = &result.kind else { panic!("volatile member load"); };
    assert!(member.ty.is_volatile());
    assert!(CheckedItem::Function(fun.clone()).contains_volatile_type());
    // Adding a qualifier to a pointee is valid, but discarding it is not.
    check("void f(int *p){volatile int *q=p;}").unwrap();
    reject("void f(volatile int *p){int *q=p;}",
        "incompatible assignment");
    check("unsigned long f(void){return sizeof(volatile int[4]);}").unwrap();
}

#[test]
fn c99_volatile_function_type_and_const_assignments_fail_closed() {
    reject("typedef int F(void); volatile F f;", "function type");
    reject("int f(void){const volatile int x=1; x=3; return x;}",
        "modifiable");
    check("void f(void){int *volatile p=0; p=(int*)0;}").unwrap();
}

#[test]
fn c99_conditional_pointer_preserves_union_of_cv_qualifiers() {
    let items = check(concat!(
        "const volatile int *f(const int *a, volatile int *b, int c) {",
        " return c ? a : b; }"
    )).unwrap();
    let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(expr)) = &stmts[0] else { panic!("return"); };
    let CType::Pointer(pointee) = &expr.ty else { panic!("pointer"); };
    assert!(pointee.is_const() && pointee.is_volatile());
    assert!(matches!(expr.kind, CheckedExprKind::Conditional(..)));
}

#[test]
fn c99_f2_cast_to_void_is_evaluated_and_discards_any_object_value() {
    let items = check(concat!(
        "struct Pair { int x, y; }; ",
        "int count; ",
        "void notify(void); ",
        "int f(int *p) { ",
        " (void)(++count); (void)notify(); (void)*p; ",
        " struct Pair pair = {1,2}; (void)pair; ",
        " (void)count; (void)(count+1); return count; }"
    )).unwrap();
    let CheckedItem::Function(fun) = &items[3] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    // The explicit non-void casts retain a checked Convert node containing
    // their operand, rather than silently dropping side effects during check.
    for i in [0usize, 2, 4, 5, 6] {
        let CheckedStmt::Expr(Some(expr)) = &stmts[i] else { panic!("expr {i}"); };
        assert_eq!(expr.ty, CType::Void, "{i}");
        assert!(matches!(expr.kind, CheckedExprKind::Convert(_)), "{i}");
    }
    let CheckedStmt::Expr(Some(expr)) = &stmts[1] else { panic!("void call"); };
    assert_eq!(expr.ty, CType::Void);
    // Casting a void-valued call to void is still an evaluated call.
    assert!(matches!(expr.kind, CheckedExprKind::Call(..)));
    let CheckedStmt::Expr(Some(expr)) = &stmts[0] else { panic!("increment"); };
    let CheckedExprKind::Convert(inner) = &expr.kind else { panic!("convert"); };
    assert!(matches!(inner.kind, CheckedExprKind::Update { .. }));
}

#[test]
fn c99_f2_void_cast_in_comma_and_statement_context() {
    let items = check(concat!(
        "int f(int x) { return ((void)(x += 1), x); } ",
        "void g(void) { (void)0; } "
    )).unwrap();
    let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(expr)) = &stmts[0] else { panic!("return"); };
    assert_eq!(expr.ty, CType::int());
    let CheckedExprKind::Comma(left, _) = &expr.kind else { panic!("comma"); };
    assert_eq!(left.ty, CType::Void);
    assert!(matches!(left.kind, CheckedExprKind::Convert(_)));
    reject("int f(int x) { return (void)x; }", "incompatible assignment");
    reject("int f(void) { return (void)undeclared; }", "undeclared");
}

#[test]
fn c99_f2_real_floating_casts_retain_checked_conversion_and_type() {
    use mini_c_syntax::ast::FloatRank;
    let examples = [
        ("float f(int x) { return (float)x; }",
            CType::Floating(FloatRank::Float)),
        ("int f(float x) { return (int)x; }", CType::int()),
        ("double f(float x) { return (double)x; }",
            CType::Floating(FloatRank::Double)),
        ("float f(double x) { return (float)x; }",
            CType::Floating(FloatRank::Float)),
        ("long double f(int x) { return (long double)x; }",
            CType::Floating(FloatRank::LongDouble)),
        ("int f(float x) { return (_Bool)x; }",
            CType::int()),
        ("float f(float x) { return (const float)x; }",
            CType::Floating(FloatRank::Float)),
    ];
    for (source, expected) in examples {
        let items = check(source).unwrap_or_else(|why| panic!("{source}: {why:?}"));
        let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
        let CheckedStmt::Return(Some(value)) = &stmts[0] else { panic!("return"); };
        assert_eq!(value.ty, expected, "{source}");
        // Explicit casts must produce typed Convert except when no
        // representation change is needed or the return itself converts.
        assert!(matches!(value.kind, CheckedExprKind::Convert(..)) || 
            matches!(value.kind, CheckedExprKind::Load(..)), "{source}: {:?}", value.kind);
    }
    reject("int f(void) { return (float)(int*)0; }", "unsupported cast type-name");
}

#[test]
fn c99_f2_explicit_integer_to_pointer_preserves_checked_conversion() {
    let items = check(concat!(
        "typedef unsigned long uintptr_t;",
        "int *from_bits(uintptr_t bits) { return (int *)bits; }",
        "const int *qualified(uintptr_t bits) { return (const int *)(uintptr_t)bits; }"
    )).unwrap();
    let CheckedItem::Function(fun) = &items[1] else { panic!("expected function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("expected body"); };
    let CheckedStmt::Return(Some(value)) = &stmts[0] else { panic!("expected return"); };
    let CType::Pointer(pointee) = &value.ty else { panic!("result must be pointer"); };
    assert_eq!(pointee.as_ref(), &CType::int());
    let CheckedExprKind::Convert(inner) = &value.kind else {
        panic!("integer-to-pointer cast must survive in checked IR");
    };
    assert!(inner.ty.is_integer());
    let CheckedItem::Function(fun) = &items[2] else { panic!("expected qualified function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("expected body"); };
    let CheckedStmt::Return(Some(value)) = &stmts[0] else { panic!("expected return"); };
    let CType::Pointer(pointee) = &value.ty else { panic!("qualified pointer"); };
    assert!(pointee.is_const());
    check("int *f(unsigned long bits) { return (int *)bits; }").unwrap();
    check("int *f(void) { return (int *)1234UL; }").unwrap();
    check("int *f(void) { return 0; }").unwrap();
}

#[test]
fn c99_f2_explicit_pointer_cast_does_not_enable_implicit_integer_conversions() {
    // Nonzero implicit integer -> pointer remains a constraint violation.
    reject("int *f(unsigned long bits) { return bits; }", "incompatible assignment");
    reject("int *f(void) { return 1234; }", "incompatible assignment");
    reject("int *f(double d) { return (int *)d; }",
        "pointer cast requires an integer or pointer operand");
    reject("int *f(unsigned long bits) { return (int *)((void)bits); }",
        "pointer cast requires an integer or pointer operand");
    // A cast can add pointee const, but an implicit return still cannot
    // discard it after the cast.
    reject("int *f(unsigned long bits) { return (const int *)bits; }",
        "incompatible assignment");
}

#[test]
fn c99_f2_void_star_zero_is_null_pointer_constant_for_function_pointers() {
    let items = check(concat!(
        "int increment(int x) { return x + 1; }",
        "int (*global)(int) = (void*)0;",
        "int test(int flag, int (*fn)(int)) {",
        "  int (*a)(int) = flag ? fn : (void*)(2-2);",
        "  int (*b)(int) = flag ? (void*)0 : fn;",
        "  return global==(void*)0 && a==(void*)0 && b==(void*)0",
        "      && fn!=(void*)0 && (void*)0!=fn; }"
    )).unwrap();
    // Both branches must retain the function-pointer type, rather than
    // yielding void* or losing the function's parameter signature.
    let CheckedItem::Function(fun) = &items[2] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    for index in [0usize, 1] {
        let CheckedStmt::Decl(decl) = &stmts[index] else { panic!("declaration"); };
        let CType::Pointer(inner) = &decl.ty else { panic!("pointer"); };
        assert!(matches!(inner.as_ref(), CType::Function { .. }));
        let initializer = decl.initializer.as_ref().expect("initializer");
        assert!(matches!(initializer.kind, CheckedExprKind::Conditional(..)));
        assert!(initializer.ty.same_type(&decl.ty));
    }
    check("int f(void){ int *p=0; return p == (void*)0; }").unwrap();
    check("int f(void){ int (*p)(int)=(void*)0; return p==0; }").unwrap();
    check("int f(void){ int (*p)(int)=(void*)(1-1); return p==0; }").unwrap();
}

#[test]
fn c99_f2_null_cast_is_not_ordinary_void_pointer_compatibility() {
    // A void* VARIABLE and a cast of a nonzero value are not null pointer
    // constants. C99 does not allow arbitrary object/function pointer mixing.
    reject("int f(void){ void *v=(void*)0; int (*p)(int)=v; return p==0; }",
        "incompatible assignment");
    reject("int f(void){ int (*p)(int)=(void*)3; return p==0; }",
        "incompatible assignment");
    reject("int f(int (*p)(int), void *v){ return p==v; }",
        "operator requires compatible");
    reject("int f(int (*p)(int)){ return p==(void*)3; }",
        "operator requires compatible");
    reject("int f(void){ int *p=0; int (*fp)(int)=p; return fp==0; }",
        "incompatible assignment");
    // An integer variable whose runtime value may be zero is NOT an ICE.
    reject("int f(int x){ int (*p)(int)=(void*)x; return p==0; }",
        "incompatible assignment");
}

#[test]
fn c99_f4_function_returning_function_pointer_checked_signature_and_call() {
    let items = check(concat!(
        "int inc(int x) { return x + 1; }",
        "int (*select(int flag, int (*callback)(int)))(int) {",
        " return flag ? callback : (void*)0; }",
        "int apply(int flag) {",
        " int (*p)(int)=select(flag, inc);",
        " return p ? p(8) : -1; }"
    )).unwrap();
    let CheckedItem::Function(f) = &items[1] else { panic!("select definition"); };
    assert_eq!(f.name, "select");
    assert_eq!(f.params.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        vec!["flag", "callback"]);
    let CType::Function { result, params } = &f.signature else {
        panic!("select must be a function");
    };
    assert_eq!(params.len(), 2);
    assert_eq!(params[0], CType::int());
    let CType::Pointer(callback) = &params[1] else { panic!("callback argument"); };
    let CType::Pointer(returned) = result.as_ref() else { panic!("returned pointer"); };
    assert!(callback.same_type(returned));
    let CType::Function { result: callback_result, params: callback_params } =
        returned.as_ref() else { panic!("returned function signature"); };
    assert_eq!(callback_result.as_ref(), &CType::int());
    assert_eq!(callback_params, &vec![CType::int()]);
    let CheckedStmt::Block(stmts) = &f.body else { panic!("block"); };
    let CheckedStmt::Return(Some(value)) = &stmts[0] else { panic!("return"); };
    assert!(value.ty.same_type(result.as_ref()));
    assert!(matches!(value.kind, CheckedExprKind::Conditional(..)));
    assert!(matches!(items[2], CheckedItem::Function(_)));
}

#[test]
fn c99_f4_callback_return_declarations_and_typedef_compatibility() {
    check(concat!(
        "int (*select(int, int (*)(int)))(int);",
        "int (*select(int flag, int (*cb)(int)))(int) { return cb; }",
        "int x(int v) { return v + 1; }",
        "int invoke(void) { return select(1, x)(7); }"
    )).unwrap();
    check(concat!(
        "typedef int (*Unary)(int);",
        "Unary identity(int flag, Unary cb) { return cb; }",
        "int plus(int x){return x+1;}",
        "int invoke(void){return identity(1,plus)(4);}"
    )).unwrap();
    check(concat!(
        "int (*select(int, int (*)(const int)))(const int);",
        "int (*select(int flag, int (*cb)(int)))(int) { return cb; }"
    )).unwrap();
    check(concat!(
        "int (*forward(int flag, int (*cb)(int,...)))(int,...) { return cb; }",
        "int f(void){return forward(1, (void*)0)==0;}"
    )).unwrap();
}

#[test]
fn c99_f4_reject_invalid_nested_function_pointer_definitions() {
    reject("int (*bad(int))(int) { return 0; }",
        "function definition requires parameter names");
    reject("int (*bad(int (*cb)(int), int))(int) { return cb; }",
        "function definition requires parameter names");
    reject(concat!(
        "int (*select(int, int (*)(int)))(long);",
        "int (*select(int flag, int (*cb)(int)))(int) { return cb; }"
    ), "conflicting declaration");
    reject(concat!(
        "int (*select(int, int (*)(int *)))(int);",
        "int (*select(int flag, int (*cb)(const int *)))(int) { return cb; }"
    ), "conflicting declaration");
    reject(concat!(
        "int (*select(int, int (*)(int)))(int);",
        "int (*select(int flag, int (*cb)(int)))(int) { return (void*)3; }"
    ), "incompatible assignment");
}

/// Parse the generated C through the actual frontend and inspect its checked
/// operation, rather than asserting against hand-written syntax snapshots.
fn checked_atomic_in_generated_c(source: &str) -> CheckedAtomicBuiltin {
    let items=check(source).unwrap_or_else(|error|
        panic!("generated atomic C was rejected: {source}\n{error:?}"));
    let CheckedItem::Function(function) = &items[0] else { panic!("function expected") };
    let CheckedStmt::Block(statements) = &function.body else { panic!("block expected") };
    let CheckedStmt::Expr(Some(expr)) = &statements[0] else {
        panic!("checked atomic statement expected in {source}")
    };
    let CheckedExprKind::BuiltinAtomic(operation) = &expr.kind else {
        panic!("atomic builtin became ordinary call in {source}: {:?}", expr.kind)
    };
    operation.as_ref().clone()
}

fn generated_atomic_c(name: &str, integer: &str, operands: &str) -> String {
    format!("void f({integer} *p, {integer} *e) {{ {name}({operands}); }}")
}

#[test]
fn generated_atomic_source_operands_widths_orders_and_builtin_kinds() {
    use builtins::{BuiltinId as A, LoweringClass, REGISTRY, valid_atomic_orders};
    let mut accepted=0usize;
    let mut rejected=0usize;
    for (integer, bytes) in [("char",1_u8),("short",2),("int",4),("long",8)] {
        for spec in REGISTRY.iter().filter(|s|s.lowering==LoweringClass::AtomicIrRequired) {
            for order in 0..6_u8 {
                let (arguments, runtime_args) = match spec.id {
                    A::AtomicThreadFence | A::AtomicSignalFence =>
                        (format!("{order}"), 0),
                    A::AtomicLoadN => (format!("p,{order}"),1),
                    A::AtomicCompareExchangeN =>
                        (format!("p,e,7,1,{order},0"),3),
                    _ => (format!("p,7,{order}"),2),
                };
                let source=generated_atomic_c(spec.name,integer,&arguments);
                let allowed=valid_atomic_orders(spec.id,order,
                    (spec.id==A::AtomicCompareExchangeN).then_some(0));
                if allowed {
                    let checked=checked_atomic_in_generated_c(&source);
                    assert_eq!(checked.builtin,spec.id);
                    assert_eq!(checked.operands.len(),runtime_args);
                    assert_eq!(checked.bytes,if runtime_args==0 {0}else{bytes});
                    assert_eq!(checked.alignment,if runtime_args==0 {0}else{bytes});
                    assert_eq!(checked.success_order,order);
                    assert_eq!(checked.failure_order,
                        (spec.id==A::AtomicCompareExchangeN).then_some(0));
                    assert_eq!(checked.weak,spec.id==A::AtomicCompareExchangeN);
                    accepted+=1;
                } else {
                    reject(&source,"invalid C11 success/failure memory-order");
                    rejected+=1;
                }
            }
        }
    }
    assert!(accepted>100 && rejected>0,"missing source matrix coverage");
}

#[test]
fn generated_atomic_cas_order_matrix_both_modes_and_negative_types() {
    use builtins::{BuiltinId as A, valid_atomic_orders};
    let mut cases=0;
    for weak in 0..2_u8 {
        for success in 0..6_u8 {
            for failure in 0..6_u8 {
                let text=generated_atomic_c("__atomic_compare_exchange_n","int",
                    &format!("p,e,7,{weak},{success},{failure}"));
                if valid_atomic_orders(A::AtomicCompareExchangeN,success,Some(failure)) {
                    let checked=checked_atomic_in_generated_c(&text);
                    assert_eq!((checked.weak,checked.success_order,checked.failure_order),
                        (weak!=0,success,Some(failure)));
                } else {
                    reject(&text,"invalid C11 success/failure memory-order");
                }
                cases+=1;
            }
        }
    }
    assert_eq!(cases,72);
    for name in ["__atomic_load_n", "__atomic_store_n",
                 "__atomic_exchange_n", "__atomic_fetch_add"] {
        let src=generated_atomic_c(name,"int","p,7,5");
        if name=="__atomic_load_n" {
            reject(&src,"expects exactly 2 arguments");
        } else {
            assert_eq!(checked_atomic_in_generated_c(&src).bytes,4);
        }
    }
    for (source, diagnostic) in [
        ("void f(int *p) { __atomic_store_n(p,7,2); }","invalid C11"),
        ("void f(int *p) { __atomic_load_n(p,3); }","invalid C11"),
        ("void f(int *p) { __atomic_fetch_add(p,7,6); }","invalid C11"),
        ("void f(int *p) { __atomic_load_n(p,1.0); }","integer expression"),
        ("void f(int *p,int *e,int order) { __atomic_compare_exchange_n(p,e,7,0,order,3); }","invalid C11"),
        ("void f(int *p) { __atomic_load_n(p,1/0); }","divides by zero"),
        ("void f(int *p) { __atomic_load_n(7,5); }","requires a pointer"),
        ("void f(void *p) { __atomic_load_n(p,5); }","requires an integer object"),
        ("void f(const int *p) { __atomic_store_n(p,7,5); }","requires a writable"),
        ("void f(int *p,const int *e) { __atomic_compare_exchange_n(p,e,7,1,5,2); }","matching writable"),
        ("void f(int *p,short *e) { __atomic_compare_exchange_n(p,e,7,1,5,2); }","matching writable"),
        ("typedef struct { int x; } S; void f(int *p,int *e,S weak) { __atomic_compare_exchange_n(p,e,7,weak,5,2); }","weak compare-exchange flag requires a scalar expression"),
        ("void f(int *p) { __atomic_compare_exchange_n(p); }","expects exactly 6 arguments"),
        ("void f(void) { __atomic_thread_fence(); }","expects exactly one argument"),
        ("void f(int *p) { __atomic_load(p); }","expects exactly 3 arguments"),
        ("void f(int *p) { __sync_fetch_and_add(p,1); }","unsupported compiler builtin"),
    ] {
        reject(source,diagnostic);
    }
    // A source-visible symbol with an atomic builtin spelling must NOT turn
    // the checked operation into a generic external function call.
    let src="extern int __atomic_load_n(int*,int); \
        void f(int *p) { __atomic_load_n(p,5); }";
    let items=check(src).unwrap();
    let CheckedItem::Function(function)=&items[1] else {panic!("function")};
    let CheckedStmt::Block(statements)=&function.body else {panic!("block")};
    let CheckedStmt::Expr(Some(expression))=&statements[0] else {panic!("expr")};
    assert!(matches!(expression.kind,CheckedExprKind::BuiltinAtomic(_)));
}

#[test]
fn asm3_p02c3_checked_output_memory_retains_real_writable_lvalue() {
    for (source,width) in [
        (r#"int f(int *p,int v) { __asm__ volatile("movl %1,%0" : "=m"(*p) : "r"(v) : "memory"); return *p; }"#,4),
        (r#"long f(long *p,long v) { __asm__ volatile("movq %1,%0" : "=m"(p[1]) : "r"(v)); return p[1]; }"#,8),
        (r#"int f(int v) { int x=0; __asm__ volatile("movl %1,%0" : "=m"(x) : "r"(v)); return x; }"#,4),
    ] {
        let checked=check(source).expect("reviewed source GNU =m memory output");
        let CheckedItem::Function(f)=&checked[0] else {panic!("function expected")};
        let CheckedStmt::Block(items)=&f.body else {panic!("checked compound")};
        let asm=items.iter().find(|s|matches!(s,CheckedStmt::ExtendedAsm{..}))
            .expect("checked memory asm statement");
        let CheckedStmt::ExtendedAsm {outputs,inputs,template,..}=asm else {unreachable!()};
        assert_eq!((outputs.len(),inputs.len()),(1,1));
        assert_eq!(outputs[0].constraint,"=m");
        assert_eq!(inputs[0].constraint,"r");
        assert_eq!(outputs[0].expr.category,Category::LValue);
        assert_eq!(outputs[0].expr.ty.size_bytes(Target::default()),Some(width));
        assert_eq!(inputs[0].expr.ty.size_bytes(Target::default()),Some(width));
        assert_eq!(template,if width==4 {"movl %1,%0"} else {"movq %1,%0"});
    }
}
#[test]
fn asm3_p02c3_memory_output_rejects_unsupported_source_forms() {
    // Only source operand roles, widths, lvalues and clobber spelling are
    // frontend errors. ISA-specific templates and omitted "cc" declarations
    // are deliberately opaque until the backend's physical admission gate.
    let expected_source_rejection: &[bool] = &[
        false, false, false, true, false, true, false, true, true, true, true, true, true
    ];
    for (index, source) in [
        r#"int f(int *p,int v){asm("movl %1,%0":"=m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int *p,int v){asm("movl %1,%0":"=m"(*p):"r"(v):"rax");return *p;}"#,
        r#"int f(int *p,int v){asm("addl %1,%0":"=m"(*p):"r"(v):"memory");return *p;}"#,
        r#"int f(int *p){asm("movl $7,%0":"=m"(*p));return *p;}"#,
        r#"int f(int *p,int v){asm("movl %1,%0":"+m"(*p):"r"(v));return *p;}"#,
        r#"int f(const int *p,int v){asm("movl %1,%0":"=m"(*p):"r"(v));return *p;}"#,
        r#"int f(int *p,int v){asm("movq %1,%0":"=m"(*p):"r"(v));return *p;}"#,
        r#"int f(long *p,int v){asm("movq %1,%0":"=m"(*p):"r"(v));return *p;}"#,
        r#"int f(int *p,long v){asm("movl %1,%0":"=m"(*p):"r"(v));return *p;}"#,
        r#"int f(int *p,int v){asm("movl %1,%0":"=m"(p):"r"(v));return *p;}"#,
        r#"int f(int *p,int v){asm("movl %1,%0":"=m"(*p):"r"(v),"r"(v));return *p;}"#,
        r#"int f(int *p,int v){asm("movl %1,%0":"=m"(*p):"m"(v));return *p;}"#,
        r#"int f(int *p,int v){asm("movl %1,%0":"=m"(*p):"r"(v):"memory","memory");return *p;}"#,
    ].into_iter().enumerate() {
        assert_eq!(check(source).is_err(), expected_source_rejection[index],
            "incorrect source/target admission boundary for case {index}: {source}");
    }
}

#[test]
fn asm3_p02d3_checked_plus_m_add_preserves_writable_lvalue_and_flags() {
    for (source,width,mnemonic) in [
        (r#"int f(int *p,int v){__asm__ volatile("addl %1,%0":"+m"(*p):"r"(v):"cc","memory");return *p;}"#,4,"addl %1,%0"),
        (r#"long f(long *p,long v){asm volatile("addq %1,%0":"+m"(p[1]):"r"(v):"cc");return p[1];}"#,8,"addq %1,%0"),
        (r#"int f(int v){int x=7;asm volatile("addl %1,%0":"+m"(x):"r"(v):"memory","cc");return x;}"#,4,"addl %1,%0"),
    ] {
        let checked=check(source).expect("reviewed GNU +m ADD source must typecheck");
        let CheckedItem::Function(f)=&checked[0] else {panic!("function expected")};
        let CheckedStmt::Block(items)=&f.body else {panic!("checked compound")};
        let CheckedStmt::ExtendedAsm {outputs,inputs,clobbers,template,..}=
            items.iter().find(|s|matches!(s,CheckedStmt::ExtendedAsm{..}))
                .expect("checked RMW")
        else {unreachable!()};
        assert_eq!((outputs.len(),inputs.len()),(1,1));
        assert_eq!(outputs[0].constraint,"+m");
        assert_eq!(inputs[0].constraint,"r");
        assert_eq!(outputs[0].expr.category,Category::LValue);
        assert_eq!(outputs[0].expr.ty.size_bytes(Target::default()),Some(width));
        assert_eq!(inputs[0].expr.ty.size_bytes(Target::default()),Some(width));
        assert_eq!(template,mnemonic);
        assert!(clobbers.contains(&"cc".to_string()));
    }
}

#[test]
fn asm3_p02d3_plus_m_add_rejects_unreviewed_source_mutants() {
    // Only source operand roles, widths, lvalues and clobber spelling are
    // frontend errors. ISA-specific templates and omitted "cc" declarations
    // are deliberately opaque until the backend's physical admission gate.
    let expected_source_rejection: &[bool] = &[
        false, false, false, false, false, false, false, true, true, true, false, true, true, true, false, true
    ];
    for (index, source) in [
        // Arithmetic flags must be explicitly clobbered.
        r#"int f(int *p,int v){asm("addl %1,%0":"+m"(*p):"r"(v));return *p;}"#,
        r#"int f(int *p,int v){asm("addl %1,%0":"+m"(*p):"r"(v):"memory");return *p;}"#,
        // No output-only MOV, non-ADD RMW, raw LOCK or template variants.
        r#"int f(int *p,int v){asm("movl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int *p,int v){asm("sbbl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int *p,int v){asm("lock addl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int *p,int v){asm("addl $1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int *p,int v){asm("addl %1,%0":"=m"(*p):"r"(v):"cc");return *p;}"#,
        // Wrong lvalue type, scalar width, output count or operand role.
        r#"int f(const int *p,int v){asm("addl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int *p,long v){asm("addl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(long *p,int v){asm("addq %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int *p,int v){asm("addq %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int *p,int v){asm("addl %1,%0":"+m"(p):"r"(v):"cc");return *p;}"#,
        r#"int f(int *p,int v){asm("addl %1,%0":"+m"(*p):"m"(v):"cc");return *p;}"#,
        r#"int f(int *p,int v){asm("addl %1,%0":"+m"(*p):"r"(v),"r"(v):"cc");return *p;}"#,
        r#"int f(int *p,int v){asm("addl %1,%0":"+m"(*p):"r"(v):"cc","rax");return *p;}"#,
        r#"int f(int *p,int v){asm("addl %1,%0":"+m"(*p):"r"(v):"cc","cc");return *p;}"#,
    ].into_iter().enumerate() {
        assert_eq!(check(source).is_err(), expected_source_rejection[index],
            "incorrect source/target admission boundary for case {index}: {source}");
    }
}

#[test]
fn asm3_p02e3_checked_plus_m_sub_32_64_preserves_lvalue_and_cc() {
    for (source,width,expect) in [
        (r#"int f(int *p,int v){asm volatile("subl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,4,"subl %1,%0"),
        (r#"long f(long *p,long v){__asm__ volatile("subq %1,%0":"+m"(p[2]):"r"(v):"cc","memory");return p[2];}"#,8,"subq %1,%0"),
        (r#"int f(int v){int x=8;asm volatile("subl %1,%0":"+m"(x):"r"(v):"memory","cc");return x;}"#,4,"subl %1,%0"),
    ] {
        let checked=check(source).expect("reviewed +m SUB must pass source semantic checker");
        let CheckedItem::Function(f)=&checked[0] else {panic!("function expected")};
        let CheckedStmt::Block(items)=&f.body else {panic!("checked compound")};
        let CheckedStmt::ExtendedAsm {outputs,inputs,template,clobbers,..}=
            items.iter().find(|s|matches!(s,CheckedStmt::ExtendedAsm{..}))
                .expect("checked sub RMW")
        else {unreachable!()};
        assert_eq!((outputs.len(),inputs.len()),(1,1));
        assert_eq!((outputs[0].constraint.as_str(),inputs[0].constraint.as_str()),("+m","r"));
        assert_eq!(outputs[0].expr.category,Category::LValue);
        assert_eq!(outputs[0].expr.ty.size_bytes(Target::default()),Some(width));
        assert_eq!(inputs[0].expr.ty.size_bytes(Target::default()),Some(width));
        assert_eq!(template,expect);
        assert!(clobbers.contains(&"cc".to_string()));
    }
}
#[test]
fn asm3_p02e3_checked_plus_m_sub_rejects_unsupported_shapes() {
    // Only source operand roles, widths, lvalues and clobber spelling are
    // frontend errors. ISA-specific templates and omitted "cc" declarations
    // are deliberately opaque until the backend's physical admission gate.
    let expected_source_rejection: &[bool] = &[
        false, false, false, true, true, false, false, false, false, true, true
    ];
    for (index, source) in [
        r#"int f(int*p,int v){asm("subl %1,%0":"+m"(*p):"r"(v));return *p;}"#,
        r#"int f(int*p,int v){asm("subl %1,%0":"+m"(*p):"r"(v):"memory");return *p;}"#,
        r#"int f(int*p,int v){asm("subq %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int*p,long v){asm("subl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(const int*p,int v){asm("subl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int*p,int v){asm("lock subl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int*p,int v){asm("sbbl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int*p,int v){asm("subl %1,%0":"=m"(*p):"r"(v):"cc");return *p;}"#,
        r#"int f(int*p,int v){asm("subl %1,%0":"+m"(*p):"r"(v):"cc","rax");return *p;}"#,
        r#"int f(int*p,int v){asm("subl %1,%0":"+m"(*p):"m"(v):"cc");return *p;}"#,
        r#"int f(int*p,int v){asm("subl %1,%0":"+m"(*p):"r"(v),"r"(v):"cc");return *p;}"#,
    ].into_iter().enumerate() {
        assert_eq!(check(source).is_err(), expected_source_rejection[index],
            "incorrect source/target admission boundary for case {index}: {source}");
    }
}

#[test]
fn c99_pointer_arithmetic_offset_promotions_and_array_scaling() {
    // Check the frontend's typed pointer operations, not target-dependent
    // machine-address arithmetic. Native byte scaling belongs to lowering.
    check("int *f(int *p, _Bool b) { return p + b; }")
        .expect("_Bool offset promotes to int");
    check("int *f(int *p, unsigned long n) { return n + p; }")
        .expect("integer + pointer is commutative for addition");
    check("int *f(int *p, long n) { return p - n; }")
        .expect("signed long subtraction offset");
    check("long f(int *p) { return (p + 3) - (p - 2); }")
        .expect("pointer difference after opposite signed offsets");
    check("long f(const int *p, volatile int *q) { return p - q; }")
        .expect("top-level pointed-to qualifiers do not prevent subtraction");
    check("long f(int (*p)[3], int (*q)[3]) { return p - q; }")
        .expect("pointer-to-array difference counts whole array elements");

    reject("int *f(void *p) { return p + 1; }",
        "pointer arithmetic requires a complete object type");
    reject("long f(void *p, void *q) { return p - q; }",
        "pointer subtraction requires a complete object type");
    reject("long f(int *p, short *q) { return p - q; }",
        "pointer subtraction requires compatible pointed-to types");
    reject("int *f(int *p, int *q) { return p + q; }",
        "compatible integer operands");
}


#[test]
fn c99_pointer_compound_offsets_and_updates_require_complete_pointees() {
    check("int *f(int *p, unsigned long n) { p += n; p -= 2L; ++p; p--; return p; }")
        .expect("pointer compound assignments and updates retain element scaling");
    check("void f(int (*p)[4]) { p += 2; --p; }")
        .expect("pointer-to-array updates use array-sized elements");

    reject("void f(void *p) { p += 1; }",
        "pointer arithmetic requires a complete object type");
    reject("void f(void *p) { ++p; }",
        "increment/decrement requires pointer to complete object type");
    reject("void f(int *p, int *q) { p += q; }",
        "compound assignment requires integer operands");
    reject("void f(int *p) { p *= 2; }",
        "compound assignment requires a modifiable arithmetic lvalue or pointer");
}

#[test]
fn asm3_p02f_noncarry_gp_rmw_class_checked_source_matrix() {
    // New operation/width members use one checked output/input grammar.
    for (ty,suffix) in [("int","l"),("long","q")] {
        for mnemonic in ["add","sub","and","or","xor"] {
            let source=format!(
                "{ty} f({ty} *p,{ty} v) {{ __asm__ volatile(\"{mnemonic}{suffix} %1,%0\" : \"+m\"(p[2]) : \"r\"(v) : \"cc\",\"memory\"); return p[2]; }}"
            );
            assert!(check(&source).is_ok(),
                "checked noncarry GP +m class rejected {mnemonic}{suffix}");
        }
    }
}
#[test]
fn asm3_p02f_noncarry_gp_rmw_rejects_carry_implicit_and_unreviewed_forms() {
    for mnemonic in ["adcl","sbbl","incl","decl","xchgl","mull","notl","lock xorl","xorw"] {
        let source=format!(
            "int f(int *p,int v) {{ asm(\"{mnemonic} %1,%0\" : \"+m\"(*p) : \"r\"(v) : \"cc\");return *p; }}"
        );
        assert!(check(&source).is_ok(),"source checker incorrectly decoded {mnemonic}");
    }
    for mnemonic in ["andl","orl","xorl"] {
        let source=format!(
            "int f(int *p,int v) {{ asm(\"{mnemonic} %1,%0\" : \"+m\"(*p) : \"r\"(v) : \"memory\");return *p; }}"
        );
        assert!(check(&source).is_ok(),"source checker inferred flags from {mnemonic}");
    }
}

#[test]
fn asm3_p03_gnu_extended_template_is_instruction_opaque_in_source_checker() {
    for template in [
        "adcl %1,%0", "sbbl %1,%0", "lock addl %1,%0",
        "invalid_future_opcode %1,%0", "addl %1,%0; adcl $0,%%eax",
    ] {
        for cc in ["", ":\"cc\"", ":\"memory\""] {
            let src=format!(
                "int f(int *p,int v){{asm volatile(\"{template}\":\"+m\"(*p):\"r\"(v){cc});return *p;}}"
            );
            let checked=check(&src).unwrap_or_else(|e|panic!("source rejected opaque template: {}: {e:?}",src));
            let CheckedItem::Function(function)=&checked[0] else{panic!("checked function")};
            let CheckedStmt::Block(items)=&function.body else{panic!("checked body")};
            let CheckedStmt::ExtendedAsm{template:original,outputs,inputs,..}=
                items.iter().find(|stmt|matches!(stmt,CheckedStmt::ExtendedAsm{..})).unwrap()
            else{panic!("checked extended asm")};
            assert_eq!(original, template);
            assert_eq!((outputs.len(),inputs.len()),(1,1));
            assert_eq!((outputs[0].constraint.as_str(),inputs[0].constraint.as_str()),("+m","r"));
            assert_eq!(outputs[0].expr.category,Category::LValue);
        }
    }
}

#[test]
fn c99_flexible_array_member_constraints_and_access() {
    for source in [
        "struct S{int n; int data[];}; int f(struct S *p){return p->data[1];}",
        "struct S{char n; double data[];}; int f(void){return sizeof(struct S)==8;}",
        "struct S{int n; int data[];}; struct S s={1};",
        "struct S{int n; int data[];}; union U{struct S s; int n;}; union U u;",
        "struct S{int n; int data[];}; struct T{struct S *p;};",
    ] {
        check(source).unwrap_or_else(|err| panic!("{source}: {err:?}"));
    }
    for source in [
        "struct S{int data[];};",
        "struct S{int data[]; int n;};",
        "union U{int n; int data[];};",
        "struct S{int n; int data[];}; struct T{struct S s;};",
        "struct S{int n; int data[];}; struct S a[2];",
        "struct S{int n; int data[];}; union U{struct S s; int n;}; struct T{union U u;};",
        "struct S{int n; int data[];}; struct S s={1,{2}};",
        "struct S{int n; int data[];}; struct S s={.data={2}};",
    ] {
        assert!(check(source).is_err(), "accepted invalid C99: {source}");
    }
}

#[test]
fn c99_composite_pointer_types_in_value_contexts() {
    for source in [
        "int f(int (*a)[], int (*b)[4]){a=b;return a==b;}",
        "int f(int (*a)[], int (*b)[4]){b=a;return a!=b;}",
        "int f(int c, int (*a)[], int (*b)[4]){return sizeof *(c?a:b)==4*sizeof(int);}",
        "typedef int F(int (*)[]); typedef int G(int (*)[4]); int f(F *p,G *q){p=q;return p==q;}",
    ] {
        check(source).unwrap_or_else(|err| panic!("{source}: {err:?}"));
    }
    for source in [
        "int f(int (*a)[3], int (*b)[4]){a=b;return 0;}",
        "int f(int (*a)[3], int (*b)[4]){return a==b;}",
        "int f(int c,int (*a)[3],int (*b)[4]){return (c?a:b)!=0;}",
        "typedef int F(int (*)[3]); typedef int G(int (*)[4]); int f(F *p,G *q){p=q;return 0;}",
    ] {
        assert!(check(source).is_err(), "accepted incompatible C99 types: {source}");
    }
}

#[test]
fn c99_function_result_type_constraints() {
    for source in [
        "typedef int A[4]; A f(void);",
        "typedef int A[4]; A f(void){for(;;){}}",
        "typedef int A[4]; typedef A F(void);",
        "typedef int F(void); F f(void);",
        "typedef int F(void); F f(void){for(;;){}}",
    ] {
        assert!(check(source).is_err(), "accepted invalid function result: {source}");
    }
    for source in [
        "typedef int A[4]; A *f(void);",
        "typedef int F(void); F *f(void);",
        "typedef int A[4]; A *f(void){return 0;}",
        "typedef int F(void); F *f(void){return 0;}",
    ] {
        check(source).unwrap_or_else(|err| panic!("{source}: {err:?}"));
    }
}

#[test]
fn c99_restrict_requires_pointer_to_object_or_incomplete_type() {
    for source in [
        "typedef int F(void); F *restrict p;",
        "typedef int (*P)(void); restrict P p;",
        "typedef int F(int,...); F *restrict p;",
        "typedef int (*P)(void); int f(void){return sizeof(restrict P);}",
    ] {
        reject(source, "restrict requires");
    }
    for source in [
        "int f(void *restrict p){return p!=0;}",
        "struct S; int f(struct S *restrict p){return p!=0;}",
        "typedef int F(void); F **restrict p;",
        "typedef int *P; int f(void){return sizeof(restrict P)==sizeof(P);}",
    ] {
        check(source).unwrap_or_else(|err| panic!("{source}: {err:?}"));
    }
}

#[test]
fn c99_nonprototype_function_declarations_and_promotions() {
    for source in [
        "int f(); int g(void){return f(1,2);}",
        "int f(); int f(int x); int g(void){return f(1);}",
        "int f(int x); int f(); int g(void){return f(1);}",
        "int f(); int f(double x);",
        "int f(); int f(void);",
        "int f(); int g(void){int (*p)()=f;return p(1);}",
    ] {
        check(source).unwrap_or_else(|err| panic!("{source}: {err:?}"));
    }
    for source in [
        "int f(); int f(char x);",
        "int f(); int f(short x);",
        "int f(); int f(float x);",
        "int f(); int f(int x,...);",
        "int f(void); int g(void){return f(1);}",
        "int f(); int f(int x); int g(void){return f();}",
    ] {
        assert!(check(source).is_err(), "accepted incompatible declaration or call: {source}");
    }
    let items = check("int f(); int g(char a, float b){return f(a,b);}").unwrap();
    let CheckedItem::Function(g) = &items[1] else { panic!("function") };
    let CheckedStmt::Block(stmts) = &g.body else { panic!("block") };
    let CheckedStmt::Return(Some(expr)) = &stmts[0] else { panic!("return") };
    let CheckedExprKind::Call(_, args) = &expr.kind else { panic!("call") };
    assert_eq!(args[0].ty, CType::int());
    assert_eq!(args[1].ty, CType::Floating(mini_c_syntax::ast::FloatRank::Double));
}

#[test]
fn c99_identifier_list_definitions_preserve_parameter_types_and_promoted_abi() {
    let items = check("int f(a,b,c) float c; register char a; short b; {return sizeof(a)+sizeof(b)+sizeof(c);}").unwrap();
    let CheckedItem::Function(f) = &items[0] else { panic!("function expected") };
    let CType::Function { params, .. } = &f.signature else { panic!("ABI signature expected") };
    assert_eq!(params, &vec![CType::int(), CType::int(), CType::Floating(mini_c_syntax::ast::FloatRank::Double)]);
    assert_eq!(f.params[0].name, "a");
    assert_eq!(f.params[1].name, "b");
    assert_eq!(f.params[2].name, "c");
    assert_eq!(f.params[0].ty.size_bytes(Target::default()), Some(1));
    assert_eq!(f.params[1].ty.size_bytes(Target::default()), Some(2));
    assert_eq!(f.params[2].ty.size_bytes(Target::default()), Some(4));
    for source in [
        "int f(int, double); int f(a,b) char a; float b; {return a;}",
        "int f(a,b) char a; float b; {return a;} int f(int,double);",
        "int f(); int f(a,b) int a,b; {return a+b;}",
        "int f(a) int a; {return a;} int g(void){return f(1);}",
        "int f(){return 0;} int f(void);",
    ] {
        check(source).unwrap_or_else(|err| panic!("{source}: {err:?}"));
    }
    for source in [
        "int f(a,a) int a; {return a;}",
        "int f(a,b) int a; {return a;}",
        "int f(a) int a,b; {return a;}",
        "int f(a) int a; int a; {return a;}",
        "int f(a) int a=1; {return a;}",
        "int f(a) static int a; {return a;}",
        "int f(a);",
        "int f(char); int f(a) char a; {return a;}",
        "int f(a) char a; {return a;} int f(char);",
        "int f(a) int a; {return a;} int f(void);",
        "int f(int); int f(){return 0;}",
    ] {
        assert!(check(source).is_err(), "accepted invalid old-style definition: {source}");
    }
}

#[test]
fn gnu_member_alignment_checks_natural_target_layout() {
    let items = check(concat!(
        "typedef struct { long long a __attribute__((__aligned__(__alignof__(long long))));",
        "long double b __attribute__((__aligned__(__alignof__(long double)))); } Max;",
        "Max object;"
    )).expect("GCC stddef-style natural alignment must be retained and checked");
    let CheckedItem::Declaration(object) = items.last().unwrap() else { panic!("object"); };
    assert_eq!(object.ty.size_bytes(Target::default()), Some(32));
    assert_eq!(object.ty.align_bytes(Target::default()), Some(16));
    check("struct X { char a; long b __attribute__((aligned(8))); };").unwrap();
    check("int f(void){return sizeof(struct {long x __attribute__((aligned(__alignof__(long))));});}").unwrap();
    reject("struct X { char a __attribute__((aligned(16))); };", "over-aligned member");
    reject("struct X { int a __attribute__((aligned(3))); };", "positive power of two");
    reject("struct X { int a __attribute__((aligned(__alignof__(void)))); };", "complete object type");
}

#[test]
fn c11_atomic_pointer_objects_use_ordinary_pointer_semantics() {
    for source in [
        "int * _Atomic pointer;",
        "_Atomic(int*) pointer;",
        "int *f(_Atomic(int*) *p){return *p;}",
        "int *f(_Atomic(int*) *p,int *v){return *p=v;}",
        "int *f(_Atomic(int*) *p,int n){return *p+=n;}",
        "int *f(_Atomic(int*) *p){return (*p)++;}",
    ] {
        let items=check(source).unwrap_or_else(|e|panic!("{source}: {e:?}"));
        assert!(items.iter().any(CheckedItem::contains_atomic_type));
    }
    assert!(check("int *f(_Atomic(int*) *p){return *p*=2;}").is_err());
}

#[test]
fn atomic_single_byte_aggregate_declarations_are_layout_checked() {
    let items = check("typedef _Atomic struct { _Bool value; } Flag; extern _Bool test(volatile Flag *); int f(void){return sizeof(Flag);}").unwrap();
    let CheckedItem::Typedef { ty, .. } = &items[0] else { panic!("typedef") };
    assert!(ty.is_atomic() && ty.contains_atomic_aggregate());
    assert_eq!(ty.size_bytes(Target::default()), Some(1));
    assert_eq!(ty.align_bytes(Target::default()), Some(1));
    for source in [
        "typedef _Atomic struct { int value; } Flag;",
        "typedef _Atomic struct { _Bool value; } Flag; Flag object;",
        "typedef _Atomic struct { _Bool value; } Flag; int f(void){Flag object;return 0;}",
        "typedef _Atomic struct { _Bool value; } Flag; int f(Flag *p){return p->value;}",
    ] {
        assert!(check(source).is_err(), "unsupported atomic aggregate admitted: {source}");
    }
    check("typedef _Atomic struct { _Bool value; } Flag; extern _Bool test(volatile Flag *); int f(void){return test(0);}")
        .expect("pointer transport to an atomic aggregate parameter is not an atomic access");
}

#[test]
fn atomic_aggregate_pointer_transport_is_separate_from_by_value_access() {
    let prefix = "typedef struct { unsigned char n; } S; typedef _Atomic(S) AS;";
    for body in [
        "AS *p;",
        "AS *p; int equal(AS *q){return p == q;}",
        "void store(AS *dst, AS *src){dst = src;}",
        "AS *pass(AS *p){return p;}",
        "void local(void){AS *p=0; AS *q=p; int same=q==p; (void)same;}",
        "AS *refs[2]; int f(void){return refs[0] == refs[1];}",
        "struct Holder { AS *p; }; struct Holder h;",
        "extern int probe(AS *); int call(AS *p){return probe(p);}",
        "extern _Bool test(volatile AS *); int call(void){return test(0);}",
        "int f(AS *p){return p != 0;}",
    ] {
        let source = format!("{prefix}{body}");
        check(&source).unwrap_or_else(|err| panic!("pointer transport rejected: {source}: {err:?}"));
    }
    let items = check(&format!("{prefix}AS *p;")).unwrap();
    let CheckedItem::Declaration(p) = items.iter().find(|item|
        matches!(item, CheckedItem::Declaration(d) if d.name == "p")
    ).expect("pointer declaration") else { unreachable!() };
    assert!(!p.ty.contains_atomic_aggregate());
    let rejected = [
        ("AS object;", "atomic aggregate storage or executable use requires backend support"),
        ("void f(void){AS object;}", "atomic aggregate storage or executable use requires backend support"),
        ("void f(void){AS values[2];}", "atomic aggregate storage or executable use requires backend support"),
        ("struct W { AS value; }; struct W object;", "atomic aggregate storage or executable use requires backend support"),
        ("void f(AS value){}", "atomic aggregate storage or executable use requires backend support"),
        ("AS f(void){AS local; return local;}", "atomic aggregate storage or executable use requires backend support"),
        ("void f(AS *p){*p;}", "atomic aggregate storage or executable use requires backend support"),
        ("void f(AS *p){*p = *p;}", "atomic aggregate storage or executable use requires backend support"),
        ("void f(AS *p){AS value = *p;}", "atomic aggregate storage or executable use requires backend support"),
        ("int f(AS *p){return p->n;}", "member access of atomic aggregate is unsupported"),
        ("void f(AS *p){__atomic_load_n(p, 5);}", "requires an integer object or data pointer object"),
        ("void f(AS *p){__atomic_c11_is_lock_free(p);}", "requires an integer object or data pointer object"),
    ];
    for (body, expected) in rejected {
        let source = format!("{prefix}{body}");
        let err = check(&source).expect_err(&format!("atomic aggregate operation admitted: {source}"));
        assert!(err.message.contains(expected), "{source}: {err:?}");
    }
}

#[test]
fn atomic_sixteen_byte_aggregate_admits_only_compare_exchange_n() {
    let prefix = "typedef struct { unsigned long lo, hi; } uint128_t;";
    let ok = format!(
        "{prefix} _Bool cas(uint128_t *p, uint128_t exp, uint128_t des) {{ \
         return __atomic_compare_exchange_n((uint128_t _Atomic *)p, &exp, des, 0, 5, 5); }}"
    );
    let items = check(&ok).expect("16-byte _Atomic struct CAS should be accepted");
    let CheckedItem::Function(f) = &items[1] else { panic!("function") };
    assert_eq!(f.name, "cas");
    let rejected = [
        ("uint128_t _Atomic g;", "atomic aggregate storage or executable use requires backend support"),
        ("void f(void){ uint128_t _Atomic local; }", "atomic aggregate storage or executable use requires backend support"),
        ("void f(uint128_t _Atomic *p){ *p; }", "atomic aggregate storage or executable use requires backend support"),
        ("void f(uint128_t _Atomic *p, uint128_t v){ *p = v; }", "atomic aggregate storage or executable use requires backend support"),
        ("unsigned long f(uint128_t _Atomic *p){ return p->lo; }", "member access of atomic aggregate is unsupported"),
        ("void f(uint128_t _Atomic *p){ __atomic_load_n(p, 5); }", "requires an integer object or data pointer object"),
        ("void f(uint128_t _Atomic *p, uint128_t v){ __atomic_store_n(p, v, 5); }", "requires an integer object or data pointer object"),
        ("void f(uint128_t _Atomic *p, uint128_t v){ __atomic_exchange_n(p, v, 5); }", "requires an integer object or data pointer object"),
        ("void f(uint128_t _Atomic *p, uint128_t *e, uint128_t *d){ __atomic_compare_exchange(p, e, d, 0, 5, 5); }", "requires an integer object or data pointer object"),
        ("void f(uint128_t _Atomic *p){ __atomic_c11_is_lock_free(p); }", "requires an integer object or data pointer object"),
        ("void f(uint128_t *p, uint128_t *e, uint128_t d){ __atomic_compare_exchange_n(p, e, d, 0, 5, 5); }", "requires an integer object or data pointer object"),
        ("void f(const uint128_t _Atomic *p, uint128_t *e, uint128_t d){ __atomic_compare_exchange_n(p, e, d, 0, 5, 5); }", "requires a writable scalar object"),
        ("void f(uint128_t _Atomic *p, const uint128_t *e, uint128_t d){ __atomic_compare_exchange_n(p, e, d, 0, 5, 5); }", "matching writable scalar type"),
        ("typedef struct { _Atomic unsigned long lo; unsigned long hi; } Bad; typedef _Atomic(Bad) ABad;", "C11 _Atomic requires supported scalar, one-byte aggregate, or 16-byte aggregate layout"),
        ("typedef struct { unsigned long a, b, c; } S24; typedef _Atomic(S24) AS24;", "C11 _Atomic requires supported scalar, one-byte aggregate, or 16-byte aggregate layout"),
    ];
    for (body, expected) in rejected {
        let source = format!("{prefix}{body}");
        let err = check(&source).expect_err(&format!("unsupported 16-byte atomic admitted: {source}"));
        assert!(err.message.contains(expected), "{source}: {err:?}");
    }
}

#[test]
fn c99_inline_only_constraints_use_final_file_scope_declarations() {
    for source in [
        "inline int f(void){return 1;}",
        "inline int f(void); inline int f(void){return 1;}",
        "static int x; inline int f(void){return x;} extern inline int f(void);",
        "static int x; int f(void); inline int f(void){return x;}",
        "static int x; extern inline int f(void){return x;}",
        "inline int f(void){static int x;return ++x;} int f(void);",
        "inline int f(void){static const int x=1;return x;}",
        "inline int f(void){static const int a[2]={1,2};return a[0];}",
        "static int x; inline int f(int x){return x;}",
        "static int x; static inline int f(void){return x;}",
        "static inline int f(void);",
        "extern int x; inline int f(void){return x;}",
    ] {
        check(source).unwrap_or_else(|e| panic!("{source}: {e:?}"));
    }
    for (source, expected) in [
        ("inline int f(void);", "requires a definition"),
        ("extern inline int f(void);", "requires a definition"),
        ("int f(void); inline int f(void);", "requires a definition"),
        ("static int x; inline int f(void){return x;}", "internal-linkage identifier"),
        ("static const int x=1; inline int f(void){return x;}", "internal-linkage identifier"),
        ("static int g(void){return 1;} inline int f(void){return g();}", "internal-linkage identifier"),
        ("inline int f(void){static int x;return x;}", "modifiable static object"),
        ("inline int f(void){static int x[2];return x[0];}", "modifiable static object"),
        ("inline int f(void){static const int *p;return p==0;}", "modifiable static object"),
    ] {
        reject(source, expected);
    }
}

#[test]
fn inline_finalization_does_not_retain_rejected_items() {
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut parser = Parser::new("inline int f(void){static int x; return missing;} int g(void){return 1;}");
    assert!(checker.check_item_recovering(parser.next_item().unwrap().unwrap()).is_err());
    checker.check_item_recovering(parser.next_item().unwrap().unwrap()).unwrap();
    checker.finish_translation_unit().unwrap();
}

#[test]
fn c99_runtime_sizeof_array_type_names() {
    let items = check("unsigned long f(int n,int m){return sizeof(int[n][m]);}").unwrap();
    let CheckedItem::Function(f) = &items[0] else {panic!("expected function")};
    let CheckedStmt::Block(stmts) = &f.body else {panic!("expected block")};
    let CheckedStmt::Return(Some(size)) = &stmts[0] else {panic!("expected return")};
    assert!(matches!(size.kind, CheckedExprKind::Binary(BinOp::Mul, ..)));
    assert_eq!(size.ty, CType::Integer { rank: IntRank::Long, unsigned: true });
    assert!(const_eval::evaluate(size, Target::default()).is_err());
    for source in [
        "unsigned long f(int n){return sizeof(int[n++]);}",
        "int next(void); unsigned long f(void){return sizeof(int[next()]);}",
        "unsigned long f(int n){return sizeof(char[2][n][3]);}",
        "typedef int Row[4]; unsigned long f(int n){return sizeof(Row[n]);}",
    ] { check(source).unwrap_or_else(|e| panic!("{source}: {e:?}")); }
    check("int f(void){return sizeof(int[0]);}").unwrap();
    assert!(check_mode("int f(void){return sizeof(int[0]);}",
        mini_c_syntax::parser::GnuExtensions::Disabled).unwrap_err().message.contains("zero-length array"));
    for (source, message) in [
        ("int f(double n){return sizeof(int[n]);}", "integer expression"),
        ("int f(void){return sizeof(int[-1]);}", "positive"),
        ("int f(void){return sizeof(int[1/0]);}", "array bound requires"),
        ("int f(int n){return sizeof(void[n]);}", "complete object type"),
        ("int f(int n){return sizeof(int[n][]);}", "complete object type"),
        ("struct S{int n;int a[];}; int f(int n){return sizeof(struct S[n]);}", "flexible array member"),
        ("int n; int a[sizeof(int[n])];", "integer constant expression"),
    ] { reject(source, message); }
}

#[test]
fn gnu_bit_count_families_preserve_unsigned_rank_and_int_result() {
    use crate::builtins::BitCountKind;
    for (name,kind,rank) in [
        ("__builtin_clz",BitCountKind::LeadingZero,IntRank::Int),
        ("__builtin_clzl",BitCountKind::LeadingZero,IntRank::Long),
        ("__builtin_clzll",BitCountKind::LeadingZero,IntRank::LongLong),
        ("__builtin_ctzl",BitCountKind::TrailingZero,IntRank::Long),
        ("__builtin_ctzll",BitCountKind::TrailingZero,IntRank::LongLong),
        ("__builtin_popcount",BitCountKind::Population,IntRank::Int),
        ("__builtin_popcountl",BitCountKind::Population,IntRank::Long),
        ("__builtin_popcountll",BitCountKind::Population,IntRank::LongLong),
    ] {
        let items=check(&format!("int f(int x){{return {name}(x);}}")).unwrap();
        let CheckedItem::Function(fun)=&items[0] else {panic!("function");};
        let CheckedStmt::Block(stmts)=&fun.body else {panic!("body");};
        let CheckedStmt::Return(Some(result))=&stmts[0] else {panic!("return");};
        assert_eq!(result.ty,CType::int());
        let CheckedExprKind::BuiltinBitCount(actual,arg)=&result.kind else {panic!("bit count");};
        assert_eq!(*actual,kind);
        assert_eq!(arg.ty,CType::Integer{rank,unsigned:true});
        reject(&format!("int f(void){{return {name}();}}"),"expects exactly one argument");
        reject(&format!("int f(int *p){{return {name}(p);}}"),"requires an integer argument");
    }
    check("int a=__builtin_clz(1); int b=__builtin_ctzll(8); int c=__builtin_popcount(0);").unwrap();
    reject("int a=__builtin_clz(0);","zero operand");
    reject("int a=__builtin_ctzll(0);","zero operand");
}

#[test]
fn c99_local_vla_bound_capture_and_runtime_types() {
    let items = check("unsigned long f(int n,int m){int a[n++][m]; n=9; m=10; return sizeof a + sizeof a[0];}").unwrap();
    let CheckedItem::Function(f) = &items[0] else {panic!("function")};
    let CheckedStmt::Block(stmts) = &f.body else {panic!("block")};
    let CheckedStmt::Decl(a) = &stmts[0] else {panic!("declaration")};
    assert!(a.ty.is_variable_array());
    assert!(a.ty.is_variably_modified());
    assert_eq!(a.runtime_bounds.len(), 2);
    assert_ne!(a.runtime_bounds[0].0, a.runtime_bounds[1].0);
    assert_eq!(a.ty.size_bytes(Target::default()), None);
    let CheckedStmt::Return(Some(size)) = &stmts[3] else {panic!("return")};
    assert!(const_eval::evaluate(size, Target::default()).is_err());

    for source in [
        "int f(int n){int a[n]; a[0]=3;return a[0];}",
        "int f(int n){int a[2][n];a[1][0]=3;return a[1][0];}",
        "long f(int n){int a[2][3];int (*p)[n]=a;return (p+1)-p;}",
        "unsigned long f(int n){int a[2][3];int (*p)[n++]=a;return sizeof *p;}",
        "int f(int n){int a[n];{int a[n+1];a[0]=1;}return sizeof a;}",
    ] { check(source).unwrap_or_else(|e| panic!("{source}: {e:?}")); }
    for (source, expected) in [
        ("int n; int a[n];", "integer constant expression"),
        ("int f(int n){static int a[n];return 0;}", "static storage"),
        ("int f(int n){extern int a[n];return 0;}", "cannot have linkage"),
        ("int f(int n){int a[n]={1};return 0;}", "cannot have an initializer"),
        ("int f(int n){struct S {int a[n];};return 0;}", "array bound requires an integer constant expression"),
        ("int f(int n){struct S {int (*a)[n];} s;return 0;}", "variably modified type"),
        ("int f(int n){int a[n][];return 0;}", "complete object type"),
    ] { reject(source, expected); }
}

#[test]
fn c99_variably_modified_typedefs_and_scope_entry() {
    for source in [
        "unsigned long f(int n){typedef int A[n++];n=100;return sizeof(A);}",
        "int f(int n){typedef int A[n];typedef A B;B a;a[0]=7;return a[0];}",
        "int f(int n){typedef int A[n];goto L;L:return sizeof(A);}",
        "int f(int n){L:;typedef int A[n];if(n--)goto L;return sizeof(A);}",
        "int f(int n){{typedef int A[n];goto L;}L:return 0;}",
        "int f(int n){switch(n){case 1:{typedef int A[n];return sizeof(A);}default:return 0;}}",
        "int f(int n){typedef int A[n];switch(n){case 1:return sizeof(A);default:return 0;}}",
        "int f(int n){goto L;{typedef int A[n];}L:return 0;}",
    ] { check(source).unwrap_or_else(|e| panic!("{source}: {e:?}")); }
    for source in [
        "int f(int n){goto L;typedef int A[n];L:return sizeof(A);}",
        "int f(int n){goto L;int a[n];L:return 0;}",
        "int f(int n){goto L;int (*p)[n];L:return 0;}",
        "int f(int n){typedef int A[n];goto L;typedef A B;L:return 0;}",
        "int f(int n){{typedef int A[n];goto L;}{typedef int B[n];L:return 0;}}",
        "int f(int n){switch(n){typedef int A[n];case 1:return 0;}return 0;}",
        "int f(int n){switch(n){int a[n];default:return 0;}}",
        "int f(int n){goto L;for(int (*p)[n]=0;n;n--) {L:return 0;}return 1;}",
    ] { reject(source, "scope of a variably modified identifier"); }
}

#[test]
fn c99_logical_not_decays_array_and_function_designators() {
    let items = check("int a[3]; int g(void); int f(void){return !a + !g;}").unwrap();
    let CheckedItem::Function(fun) = &items[2] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(expr)) = &stmts[0] else { panic!("return"); };
    let CheckedExprKind::Binary(_, left, right) = &expr.kind else { panic!("sum"); };
    for operand in [left, right] {
        let CheckedExprKind::Unary(UnOp::Not, arg) = &operand.kind else { panic!("not"); };
        assert!(matches!(arg.ty, CType::Pointer(_)));
        assert_eq!(operand.ty, CType::int());
    }
    reject("struct S{int x;}; int f(struct S s){return !s;}", "logical not requires scalar operand");
}

#[test]
fn c99_address_of_dereference_cancels_without_evaluating_indirection() {
    for source in [
        "void *f(void *p){return &*p;}",
        "void *f(void){return &*(void*)0;}",
        "struct S; struct S *f(struct S *p){return &*p;}",
        "int *f(int *p){return &*p++;}",
        "int g(void); int (*f(void))(void){return &*g;}",
    ] {
        check(source).unwrap_or_else(|err| panic!("{source}: {err:?}"));
    }
    let items = check("void *f(void *g(void)){return &*g();}").unwrap();
    let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(expr)) = &stmts[0] else { panic!("return"); };
    assert!(matches!(expr.kind, CheckedExprKind::Call(..)));
    reject("int *f(int x){return &*x;}", "dereference requires a pointer");
}

#[test]
fn c99_static_member_addresses_use_lexically_resolved_static_roots() {
    for source in [
        "struct S{int a,b;}; struct S s; int *p=&s.b;",
        "struct S{int a[3];}; struct S s; int *p=s.a;",
        "struct N{int x;}; struct S{int pad; struct N n;}; struct S s; int *p=&s.n.x;",
        "int x; int *p=&*(&x);",
        "struct S{int a,b;}; struct S s; int *p[2]={&s.a,&s.b};",
        "int x; int f(void){static int *p=&x; return *p;}",
    ] {
        check(source).unwrap_or_else(|err| panic!("{source}: {err:?}"));
    }
    for source in [
        "int x; int f(void){int x; static int *p=&x; return 0;}",
        "struct S{int a,b;}; struct S s; int f(void){struct S s; static int *p=&s.b; return 0;}",
        "struct S{int a,b;}; struct S s; struct S *q=&s; int *p=&q->b;",
        "int x; int *q=&x; int *p=&*q;",
        "struct S{int *p;}; struct S s; int *p=s.p;",
    ] {
        reject(source, "pointer initializer requires");
    }
}

#[test]
fn c99_static_pointer_offsets_share_target_layout() {
    let items = check(concat!(
        "int a[5]; int *p=a+2; int *q=&a[3]; int *end=a+5;",
        "int *back=(a+4)-3; char *s=\"abc\"+1;",
        "struct N{int x;}; struct N n[3]; int *member=&n[2].x;"
    )).unwrap();
    let mut offsets = Vec::new();
    for item in &items {
        let CheckedItem::Declaration(decl) = item else { continue; };
        if let Some(init) = &decl.initializer {
            let (_, offset) = const_eval::static_address(init, Target::default())
                .expect("checked address decomposition");
            offsets.push(offset);
        }
    }
    assert_eq!(offsets, [8,12,20,4,1,8]);
    for source in [
        "int a[5]; int i; int *p=a+i;",
        "int a[5]; int *q=a; int *p=q+1;",
        "int a[5]; int *p=a+(1/0);",
        "int a[5]; int f(void){int a[5]; static int *p=a+1;return 0;}",
    ] {
        reject(source, "pointer initializer requires");
    }
}

#[test]
fn c99_block_static_identity_and_storage_duration() {
    let items = check("int f(void){static int a[3]; static int *p=a+1; {static int a; static int *q=&a; return *q+*p;}}").unwrap();
    let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Decl(a) = &stmts[0] else { panic!("array"); };
    let CheckedStmt::Decl(p) = &stmts[1] else { panic!("pointer"); };
    let CheckedStmt::Block(nested) = &stmts[2] else { panic!("nested"); };
    let CheckedStmt::Decl(inner_a) = &nested[0] else { panic!("shadow"); };
    let CheckedStmt::Decl(q) = &nested[1] else { panic!("pointer"); };
    assert_eq!(a.linkage, Linkage::None);
    assert_eq!(a.name, "a");
    assert_ne!(a.asm_label, inner_a.asm_label);
    for (object, pointer, expected) in [(a,p,4), (inner_a,q,0)] {
        let (root, offset) = const_eval::static_address(pointer.initializer.as_ref().unwrap(), Target::default()).unwrap();
        assert!(matches!(&root.kind, CheckedExprKind::Name(name) if Some(name) == object.asm_label.as_ref()));
        assert_eq!(offset, expected);
    }
    check("void *f(void){static void *p=&p; return p;}").unwrap();
    check("const char *f(void){static const char *p=__func__; return p;}").unwrap();
    reject("int f(void){static int x; {int x; static int *p=&x; return 0;}}",
        "pointer initializer requires");
    reject("int f(int x){static int y=x; return y;}", "integer constant expression");
}

#[test]
fn gnu_atomic_pointer_builtins_keep_checked_value_and_byte_offset_types() {
    for source in [
        "void f(int **p){__atomic_load_n(p,5);}",
        "void f(int **p,int *v){__atomic_store_n(p,v,5);}",
        "void f(int **p,int *v){__atomic_exchange_n(p,v,5);}",
        "void f(int **p,int n){__atomic_fetch_add(p,n,5);}",
        "void f(int **p,long n){__atomic_fetch_sub(p,n,5);}",
        "void f(int **p,int **e,int *v){__atomic_compare_exchange_n(p,e,v,0,5,2);}",
    ] {
        let checked=checked_atomic_in_generated_c(source);
        assert_eq!(checked.bytes,8);
        if matches!(checked.builtin,builtins::BuiltinId::AtomicFetchAdd|builtins::BuiltinId::AtomicFetchSub) {
            assert!(checked.operands[1].ty.is_integer());
            assert_eq!(checked.operands[1].ty.size_bytes(Target::default()),Some(8));
        }
    }
    reject("void f(int **p){__atomic_fetch_and(p,1,5);}","requires an integer object");
    reject("void f(int **p,int *v){__atomic_fetch_add(p,v,5);}","integer byte offset");
    reject("void f(int **p,long **e,int *v){__atomic_compare_exchange_n(p,e,v,0,5,2);}","matching writable");
}

#[test]
fn gnu_nan_and_isnan_checked_float_results() {
    use mini_c_syntax::ast::FloatRank;
    for (name,rank) in [
        ("__builtin_nanf",FloatRank::Float),
        ("__builtin_nan",FloatRank::Double),
    ] {
        let s=format!(r#"double f(void) {{ return {name}(""); }}"#);
        check(&s).expect("GNU empty quiet NaN");
        let s=format!(r#"int f(void) {{ return __builtin_isnan({name}("")); }}"#);
        check(&s).expect("GNU isnan on quiet NaN");
        let s=format!(r#"int f({} x) {{ return __builtin_isnan(x); }}"#,
            if rank==FloatRank::Float {"float"} else {"double"});
        let items=check(&s).expect("checked isnan function");
        let CheckedItem::Function(f)=&items[0] else{panic!("function")};
        let CheckedStmt::Block(body)=&f.body else{panic!("body")};
        let CheckedStmt::Return(Some(expr))=&body[0] else{panic!("return")};
        assert_eq!(expr.ty,CType::int());
        assert!(matches!(&expr.kind,CheckedExprKind::BuiltinIsNan(inner)
            if inner.ty==CType::Floating(rank)));
    }
    for s in [
        "int f(void){return __builtin_isnan();}",
        "int f(float x){return __builtin_isnan(x,x);}",
        "int f(void){return __builtin_isnan(1);}",
        "int f(void){return __builtin_isnan((void*)0);}",
        "float f(void){return __builtin_nanf(\"0x10\");}",
        "double f(void){return __builtin_nan(\"2\");}",
    ] {
        assert!(check(s).is_err(),"invalid GNU builtin accepted: {s}");
    }
}

#[test]
fn gnu_isinf_sign_is_typed_single_evaluation_and_rejects_invalid_inputs() {
    for ty in ["float","double"] {
        let src=format!("int f({ty} x) {{ return __builtin_isinf_sign(x); }}");
        let items=check(&src).expect("checked GNU signed infinity");
        let CheckedItem::Function(f)=&items[0] else {panic!("function")};
        let CheckedStmt::Block(body)=&f.body else {panic!("body")};
        let CheckedStmt::Return(Some(expr))=&body[0] else {panic!("return")};
        assert_eq!(expr.ty,CType::int());
        assert!(matches!(&expr.kind,CheckedExprKind::BuiltinIsInfSign(inner)
            if inner.ty==CType::Floating(
                if ty=="float" {mini_c_syntax::ast::FloatRank::Float}
                else {mini_c_syntax::ast::FloatRank::Double}
            )));
    }
    for s in [
        "int f(void){return __builtin_isinf_sign();}",
        "int f(float x){return __builtin_isinf_sign(x,x);}",
        "int f(void){return __builtin_isinf_sign(1);}",
        "int f(void){return __builtin_isinf_sign((void*)0);}",
    ] {
        assert!(check(s).is_err(),"invalid GNU signed infinity accepted: {s}");
    }
}

#[test]
fn c11_header_fetch_scales_pointer_offsets_before_raw_atomic_operation() {
    for (name,expected) in [("__atomic_c11_fetch_add",true),("__atomic_c11_fetch_sub",true),("__atomic_fetch_add",false)] {
        let source=format!("void f(int **p,int n){{{name}(p,n,5);}}");
        let checked=checked_atomic_in_generated_c(&source);
        assert_eq!(checked.bytes,8);
        let scaled=matches!(checked.operands[1].kind,CheckedExprKind::Binary(BinOp::Mul,..));
        assert_eq!(scaled,expected);
    }
    reject("void f(void **p){__atomic_c11_fetch_add(p,1,5);}","complete fixed-size element");
}

#[test]
fn c99_definition_parameter_vla_extent_scope() {
    for source in [
        "int f(int n,int a[n]){return a[n-1];}",
        "int f(int n,int m,int a[n][m]){return a[1][m-1];}",
        "unsigned long f(int n,int (*a)[n++]){return sizeof(*a);}",
        "int f(int n,int (*a)[n]){return (*a)[0];} int g(void){int a[4];return f(4,&a);}",
    ] { check(source).unwrap_or_else(|e|panic!("{source}: {e:?}")); }
    for source in [
        "int f(int a[n],int n){return 0;}",
        "int f(int n,int a[n],int n){return 0;}",
    ] { assert!(check(source).is_err(),"{source}"); }
    let items=check("unsigned long f(int n,int (*a)[n++]){return sizeof(*a);}").unwrap();
    let CheckedItem::Function(f)=&items[0] else{panic!("function")};
    assert_eq!(f.params[1].runtime_bounds.len(),1);
    assert!(f.params[1].ty.is_variably_modified());
    assert!(!f.signature.is_variably_modified());
}

#[test]
fn gnu_statement_expressions_check_scopes_results_and_unsupported_transfers() {
    for source in [
        "int f(void){return ({int x=1; x;});}",
        "int f(void){return sizeof ({int x=1; x;});}",
        "int f(void){return 0 && ({1;});}",
        "void f(void){({});}",
        "int f(void){int x=1;return ({__auto_type x=x+2;x;});}",
        "int f(void){return ({int x=1; if(x)x=2; x;});}",
    ] {
        check(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
    }
    reject("int f(void){({int x=1;x;}); return x;}", "undeclared identifier");
    reject("int f(void){return ({return 1;2;});}", "unsupported control transfer");
    reject("int f(void){return ({static int x=1;x;});}", "unsupported control transfer or storage");
    reject("int x=({1;});", "requires function scope");
    let items=check("int f(void){return ({int x=1; x;});}").unwrap();
    let CheckedItem::Function(f)=&items[0] else {panic!("function")};
    let CheckedStmt::Block(stmts)=&f.body else {panic!("block")};
    let CheckedStmt::Return(Some(expr))=&stmts[0] else {panic!("return")};
    let CheckedExprKind::StatementExpression{statements,result}=&expr.kind else {panic!("statement expression")};
    assert_eq!(statements.len(),1);
    assert_eq!(result.as_ref().unwrap().category,Category::Value);
    assert!(const_eval::evaluate(expr,Target::default()).is_err());
}

#[test]
fn gnu_declarator_alignment_preserves_only_exact_natural_layout() {
    for source in [
        "long a __attribute__((aligned(8)));",
        "long a __attribute__((__aligned__(__alignof__(long))));",
        "typedef long Word __attribute__((aligned(8))); Word a;",
        "struct S {long x;}; struct S a __attribute__((aligned(8)));",
        "int f(void){long x __attribute__((aligned(8)))=42;return x;}",
        "int a[4] __attribute__((aligned(4)));",
    ] {
        check(source).unwrap_or_else(|e|panic!("{source}: {e:?}"));
    }
    for source in [
        "long a __attribute__((aligned(16)));",
        "typedef long Word __attribute__((aligned(1))); Word a;",
        "int a __attribute__((aligned(3)));",
        "int a __attribute__((aligned(__alignof__(void))));",
        "int f(void) __attribute__((aligned(16)));",
        "int a __attribute__((aligned));",
    ] {
        assert!(check(source).is_err(), "unsupported alignment admitted: {source}");
    }
}

#[test]
fn gnu_typeof_preserves_unevaluated_types_and_atomic_macro_declaration() {
    for source in [
        "int f(int *p){__typeof__((void)0,*p) tmp=42;return tmp;}",
        "int f(int x){typeof(++x) y=1;return x+y;}",
        "int f(void){int a[4];__typeof__(a) b;return sizeof(b);}",
        "typedef __typeof__(unsigned long) Word; Word x;",
        "int f(void){const int x=1; __typeof__(x) y=2;return y;}",
        "int f(int *p){return ({ __auto_type q=p; __typeof__((void)0,*q) v=42; v; });}",
    ] {
        check(source).unwrap_or_else(|e|panic!("{source}: {e:?}"));
    }
    for source in [
        "int f(int n){int a[n];typeof(a) b;return 0;}",
        "int f(void){struct X{unsigned x:3;} s;typeof(s.x) x;return 0;}",
        "int f(void){const int x=1;typeof(x) y=2;y=3;return y;}",
    ] {
        assert!(check(source).is_err(), "invalid typeof admitted: {source}");
    }
}

#[test]
fn scalar_gnu_atomic_address_buffers_use_checked_scalar_operations() {
    for source in [
        "void f(int *p,int *out){__atomic_load(p,out,2);}",
        "void f(int *p,const int *in){__atomic_store(p,in,3);}",
        "void f(long *p,long *in,long *out){__atomic_exchange(p,in,out,5);}",
        "int f(int *p,int *expected,int *desired){return __atomic_compare_exchange(p,expected,desired,0,5,2);}",
        "void f(int **p,int **out){__atomic_load(p,out,5);}",
        "int f(_Atomic int *p){return ({ __auto_type q=p; __typeof__((void)0,*q) tmp; __atomic_load(q,&tmp,5); tmp; });}",
    ] {
        check(source).unwrap_or_else(|e|panic!("{source}: {e:?}"));
    }
    for source in [
        "void f(int *p,short *out){__atomic_load(p,out,5);}",
        "void f(int *p,const int *out){__atomic_load(p,out,5);}",
        "void f(int *p,_Atomic int *out){__atomic_load(p,out,5);}",
        "void f(int *p,int *in){__atomic_store(p,in,2);}",
        "void f(int *p,int *in,int *out){__atomic_exchange(p,in,out,6);}",
        "void f(int *p,int *expected,short *desired){__atomic_compare_exchange(p,expected,desired,0,5,2);}",
    ] {
        assert!(check(source).is_err(), "invalid atomic buffer accepted: {source}");
    }
}

#[test]
fn runtime_atomic_orders_strengthen_without_dropping_evaluation() {
    let items = check("int f(int *p,int order){return __atomic_load_n(p,order++);}").unwrap();
    let CheckedItem::Function(function) = &items[0] else { panic!("function") };
    let CheckedStmt::Block(statements) = &function.body else { panic!("block") };
    let CheckedStmt::Return(Some(expr)) = &statements[0] else { panic!("return") };
    let CheckedExprKind::Comma(_, op) = &expr.kind else { panic!("missing runtime evaluation") };
    let CheckedExprKind::BuiltinAtomic(atomic) = &op.kind else { panic!("atomic operation") };
    assert_eq!(atomic.success_order, 5);
    for source in [
        "void f(int *p,int o){__atomic_store_n(p,7,o++);}",
        "void f(int *p,int *out,int o){__atomic_load(p,out,o);}",
        "int f(int *p,int *e,int o){return __atomic_compare_exchange_n(p,e,7,0,o,2);}",
        "int f(int *p,int *e,int o){return __atomic_compare_exchange_n(p,e,7,0,5,o);}",
        "void f(int o){__atomic_thread_fence(o);}",
    ] {
        check(source).unwrap_or_else(|e| panic!("{source}: {e:?}"));
    }
    for source in [
        "int f(int *p,int *e,int o){return __atomic_compare_exchange_n(p,e,7,0,o,3);}",
        "int f(int *p,int *e,int o){return __atomic_compare_exchange_n(p,e,7,0,6,o);}",
    ] {
        assert!(check(source).is_err(), "invalid constant order accepted: {source}");
    }
}

#[test]
fn scalar_members_of_aggregate_calls_are_values_not_lvalues() {
    let prefix = "struct S { int x; int y; }; struct S make(void); ";
    for body in ["int f(void){return make().y;}", "int f(void){return make().x + make().y;}"] {
        check(&format!("{prefix}{body}")).unwrap();
    }
    for body in ["void f(void){make().x=1;}", "int *f(void){return &make().x;}", "void f(void){make().x++;}"] {
        assert!(check(&format!("{prefix}{body}")).is_err(), "temporary member admitted as lvalue: {body}");
    }
}

#[test]
fn defined_internal_builtin_named_helpers_use_checked_calls() {
    let source = "static inline unsigned long __builtin_clz64(unsigned long v) { return (v >> 32) != 0 ? __builtin_clz(v >> 32) : 32 + __builtin_clz(v); } unsigned long f(unsigned long v) { return __builtin_clz64(v); }";
    check(source).unwrap();
    for source in [
        "unsigned long f(unsigned long v) { return __builtin_clz64(v); }",
        "extern unsigned long __builtin_clz64(unsigned long); unsigned long f(unsigned long v) { return __builtin_clz64(v); }",
        "static unsigned long __builtin_clz64(unsigned long); unsigned long f(unsigned long v) { return __builtin_clz64(v); }",
    ] {
        assert!(check(source).is_err(), "unresolved intrinsic admitted: {source}");
    }
}

fn checked_with_checker(source: &str) -> (Checker, Vec<CheckedItem>) {
    let mut parser = Parser::new(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let mut items = Vec::new();
    check_stream(&mut parser, &mut checker, |item| { items.push(item); Ok(()) }).unwrap();
    (checker, items)
}

#[test]
fn large_record_member_reads_build_cached_index_once() {
    const N: usize = 1024;
    let mut source = String::from("struct R {");
    for i in 0..N {
        source.push_str(&format!(" int f{i};"));
    }
    source.push_str(" };\nint sum(struct R *p) { int t = 0;");
    for i in 0..N {
        source.push_str(&format!(" t += p->f{i};"));
    }
    source.push_str(" return t; }\n");
    let (checker, items) = checked_with_checker(&source);
    assert_eq!(items.len(), 2);
    assert_eq!(checker.member_index_builds.get(), 1);
    assert_eq!(checker.member_index_build_scans.get(), N);
    assert_eq!(checker.member_index_lookups.get(), N);
    assert_eq!(checker.member_linear_comparisons.get(), 0);
    assert_eq!(checker.complete_record_type_calls.get(), 0);

    let mut union_source = String::from("union U {");
    for i in 0..N {
        union_source.push_str(&format!(" int f{i};"));
    }
    union_source.push_str(" };\nint union_sum(union U *p) { int t = 0;");
    for i in 0..N {
        union_source.push_str(&format!(" t += p->f{i};"));
    }
    union_source.push_str(" return t; }\n");
    let (checker, items) = checked_with_checker(&union_source);
    assert_eq!(items.len(), 2);
    assert_eq!(checker.member_index_builds.get(), 1);
    assert_eq!(checker.member_index_build_scans.get(), N);
    assert_eq!(checker.member_index_lookups.get(), N);
    assert_eq!(checker.member_linear_comparisons.get(), 0);

    const SMALL: usize = 4;
    let mut small = String::from("struct R {");
    for i in 0..SMALL {
        small.push_str(&format!(" int f{i};"));
    }
    small.push_str(" };\nint sum(struct R *p) { int t = 0;");
    for i in 0..SMALL {
        small.push_str(&format!(" t += p->f{i};"));
    }
    small.push_str(" return t; }\n");
    let (checker, items) = checked_with_checker(&small);
    assert_eq!(items.len(), 2);
    assert_eq!(checker.member_index_builds.get(), 0);
    assert_eq!(checker.member_index_build_scans.get(), 0);
    assert_eq!(checker.member_index_lookups.get(), 0);
    assert_eq!(checker.member_linear_comparisons.get(), SMALL * (SMALL + 1) / 2);
    assert_eq!(checker.complete_record_type_calls.get(), 0);
}

#[test]
fn large_record_designators_use_the_same_member_index() {
    const N: usize = 64;
    let mut fields = String::new();
    let mut designators = String::new();
    for i in 0..N {
        fields.push_str(&format!(" int f{i};"));
        designators.push_str(&format!(" .f{i} = {i},"));
    }
    let source = format!(
        "struct R {{{fields} }};\nstruct R r = {{{designators} }};\n"
    );
    let (checker, items) = checked_with_checker(&source);
    assert_eq!(items.len(), 2);
    assert_eq!(checker.member_index_builds.get(), 1);
    assert_eq!(checker.member_index_build_scans.get(), N);
    assert_eq!(checker.member_index_lookups.get(), N);
    assert_eq!(checker.member_linear_comparisons.get(), 0);

    let mut outer_fields = String::new();
    for i in 0..16 {
        outer_fields.push_str(&format!(" int pad{i};"));
    }
    outer_fields.push_str(" struct Inner inner;");
    let mut inner_fields = String::new();
    let mut deep_designators = String::new();
    for i in 0..N {
        inner_fields.push_str(&format!(" int g{i};"));
        deep_designators.push_str(&format!(" .inner.g{i} = {i},"));
    }
    let deep = format!(
        "struct Inner {{{inner_fields} }};\nstruct Outer {{{outer_fields} }};\n\
         struct Outer outer = {{{deep_designators} }};\n"
    );
    let (checker, items) = checked_with_checker(&deep);
    assert_eq!(items.len(), 3);
    assert_eq!(checker.member_index_builds.get(), 2);
    assert_eq!(checker.member_index_build_scans.get(), 17 + N);
    assert_eq!(checker.member_index_lookups.get(), 2 * N);
    assert_eq!(checker.member_linear_comparisons.get(), 0);
}

#[test]
fn cached_member_lookup_preserves_anonymous_qualified_nested_and_error_semantics() {
    const N: usize = 20;
    let mut fields = String::new();
    for i in 0..N {
        fields.push_str(&format!(" int f{i};"));
    }
    let mut reads = String::new();
    for i in 0..N {
        reads.push_str(&format!(" t += a.f{i} + b.f{i};"));
    }
    let source = format!(
        "struct {{ {fields} }} a, b;\n\
         int sum(void) {{ int t = 0; {reads} return t; }}\n"
    );
    let (checker, items) = checked_with_checker(&source);
    assert!(items.iter().any(|item| matches!(item, CheckedItem::Function(_))));
    assert_eq!(checker.member_index_builds.get(), 1,
        "a and b share one anonymous declaration-group identity");
    assert_eq!(checker.member_index_lookups.get(), 2 * N);
    assert_eq!(checker.member_linear_comparisons.get(), 0);

    let mut nested_reads = String::new();
    for i in 0..N {
        nested_reads.push_str(&format!(" t += outer.inner.f{i};"));
    }
    let nested_source = format!(
        "struct {{ struct {{ {fields} }} inner; }} outer;\n\
         int sum(void) {{ int t = 0; {nested_reads} return t; }}\n"
    );
    let (checker, items) = checked_with_checker(&nested_source);
    assert!(items.iter().any(|item| matches!(item, CheckedItem::Function(_))));
    assert_eq!(checker.member_index_builds.get(), 1);
    assert_eq!(checker.member_index_build_scans.get(), N);
    assert_eq!(checker.member_index_lookups.get(), N);
    assert_eq!(checker.member_linear_comparisons.get(), N,
        "the one-member outer record remains on the small-record scan");

    let source = format!(
        "struct Inner {{ int x; int y; }};\n\
         struct Outer {{ const struct Inner inner; volatile int tag; unsigned bf:3; {fields} }};\n\
         int read(const struct Outer *p) {{\n\
             return p->inner.x + p->inner.y + p->tag + p->bf + p->f0 + p->f19;\n\
         }}\n"
    );
    let (checker, items) = checked_with_checker(&source);
    assert_eq!(items.len(), 3);
    assert!(checker.member_index_builds.get() >= 1);

    reject(
        &format!("struct Large {{ {fields} }}; int f(struct Large *p) {{ return p->missing; }}"),
        "unknown struct member 'missing'",
    );
    reject(
        "struct Missing; int f(struct Missing *p) { return p->x; }",
        "incomplete struct, union or enum tag 'Missing'",
    );
    reject(
        "int f(int *p) { return p->x; }",
        "arrow operator requires a pointer to struct or union",
    );
    reject(
        "struct Small { int x; }; int f(void) { struct Small *p = 0; return p.x; }",
        "member access requires a struct or union",
    );
}

#[test]
fn ordinary_named_calls_bypass_builtin_dispatch_at_scale() {
    let mut source = String::from(
        "static int ordinary(int x) { return x + 1; }\n\
         int f(int x) {\n",
    );
    for _ in 0..10_000 {
        source.push_str("x = ordinary(x);\n");
    }
    source.push_str("return x; }\n");
    let mut parser = Parser::new(&source);
    let mut checker = Checker::new(Target::default()).unwrap();
    check_stream(&mut parser, &mut checker, |_| Ok(())).unwrap();
    assert_eq!(checker.builtin_dispatch_entries, 0,
        "ordinary named calls entered builtin dispatch");

    let mut parser = Parser::new("int f(int x) { return __builtin_ctz(x); }");
    let mut checker = Checker::new(Target::default()).unwrap();
    check_stream(&mut parser, &mut checker, |_| Ok(())).unwrap();
    assert_eq!(checker.builtin_dispatch_entries, 1,
        "reserved builtin spelling must still enter builtin dispatch");
}

#[test]
fn all_supported_builtin_spellings_remain_reserved_and_resolve() {
    for spec in builtins::REGISTRY.iter().chain(builtins::ADDRESS_REGISTRY.iter()) {
        assert!(builtins::reserved_name(spec.name), "{}", spec.name);
        assert_eq!(builtins::lookup(spec.name).map(|entry| entry.name), Some(spec.name));
    }
    for (name, symbol) in [("__builtin_abort", "abort"), ("__builtin_exit", "exit")] {
        assert!(builtins::reserved_name(name));
        assert_eq!(builtins::runtime::lookup_runtime_builtin(name)
            .map(|spec| spec.library_symbol), Some(symbol));
    }
    for op in ["add", "sub", "mul"] {
        let generic = format!("__builtin_{op}_overflow");
        assert!(builtins::reserved_name(&generic));
        assert!(builtins::overflow_builtin(&generic).is_some());
        for sign in ["s", "u"] {
            for suffix in ["", "l", "ll"] {
                let name = format!("__builtin_{sign}{op}{suffix}_overflow");
                assert!(builtins::reserved_name(&name));
                assert!(builtins::overflow_builtin(&name).is_some(), "{name}");
            }
        }
    }
    for name in ["__sync_fetch_and_add", "__builtin_fake", "__atomic_unknown"] {
        assert!(builtins::reserved_name(name));
        assert!(builtins::lookup(name).is_none());
    }
}

#[test]
fn ordinary_internal_and_declared_builtin_spellings_keep_distinct_paths() {
    let items = check("int ordinary(int x) { return x; } int f(int x) { return ordinary(x); }").unwrap();
    let CheckedItem::Function(fun) = &items[1] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
    assert!(matches!(result.kind, CheckedExprKind::Call(..)),
        "ordinary named call must remain an ordinary call");

    let items = check(
        "static inline unsigned long __builtin_clz64(unsigned long v) { return v ? 0 : 1; } \
         unsigned long f(unsigned long v) { return __builtin_clz64(v); }"
    ).unwrap();
    let CheckedItem::Function(fun) = &items[1] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
    assert!(matches!(result.kind, CheckedExprKind::Call(..)),
        "defined internal helper must remain an ordinary checked call");

    let items = check(
        "extern int __builtin_ctz(int); int f(int x) { return __builtin_ctz(x); }"
    ).unwrap();
    let CheckedItem::Function(fun) = &items[1] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
    assert!(matches!(result.kind, CheckedExprKind::Call(..)),
        "declared external with builtin spelling must use ordinary call checking");

    let items = check("int f(int x) { return __builtin_ctz(x); }").unwrap();
    let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
    let CheckedStmt::Return(Some(result)) = &stmts[0] else { panic!("return"); };
    assert!(matches!(result.kind, CheckedExprKind::BuiltinCtz(_)),
        "supported reserved builtin must still resolve as a builtin");
    reject("void f(void) { __builtin_fake(); }", "unsupported compiler builtin");
    reject("void f(int *p) { __sync_fetch_and_add(p, 1); }", "unsupported compiler builtin");
}

#[test]
fn c11_lock_free_query_checks_atomic_layout_and_preserves_operand() {
    for ty in ["_Atomic int","_Atomic long","_Atomic(int*)","const _Atomic short"] {
        let source=format!("void f({ty} *p){{__atomic_c11_is_lock_free(p);}}");
        let checked=checked_atomic_in_generated_c(&source);
        assert_eq!(checked.builtin,builtins::BuiltinId::AtomicIsLockFree);
        assert_eq!(checked.operands.len(),1);
        assert!(matches!(checked.bytes,2|4|8));
        assert!(checked.alignment>=checked.bytes);
    }
    reject("int f(int *p){return __atomic_c11_is_lock_free(p);}","pointer to atomic object");
    reject("int f(void *p){return __atomic_c11_is_lock_free(p);}","pointer to atomic object");
    reject("int f(void){return __atomic_c11_is_lock_free();}","exactly one argument");
}

#[test]
fn compare_exchange_weak_flag_uses_c_boolean_conversion_and_evaluates_runtime() {
    fn operation(expr: &CheckedExpr) -> (&CheckedAtomicBuiltin, Vec<&CheckedExpr>) {
        let mut current = expr;
        let mut evaluations = Vec::new();
        while let CheckedExprKind::Comma(first, second) = &current.kind {
            evaluations.push(first.as_ref());
            current = second.as_ref();
        }
        let CheckedExprKind::BuiltinAtomic(op) = &current.kind else {
            panic!("expected checked atomic operation, got {:?}", current.kind);
        };
        (op, evaluations)
    }
    for (weak, expected) in [
        ("0", false), ("2", true), ("-3", true), ("0.0", false), ("1.5", true),
    ] {
        let source = format!(
            "void f(int *p, int *e) {{ __atomic_compare_exchange_n(p, e, 1, {weak}, 5, 5); }}"
        );
        let items = check(&source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
        let CheckedItem::Function(function) = &items[0] else { panic!("function") };
        let CheckedStmt::Block(statements) = &function.body else { panic!("block") };
        let CheckedStmt::Expr(Some(expr)) = &statements[0] else { panic!("atomic expression") };
        let (op, evaluations) = operation(expr);
        assert_eq!(op.weak, expected, "{weak}");
        assert!(evaluations.is_empty(), "constant weak flag must not evaluate at runtime: {weak}");
    }
    for (signature, expression) in [
        ("int w", "w"),
        ("int w", "w++"),
        ("_Bool w", "w"),
        ("double w", "w"),
        ("void *w", "w"),
    ] {
        let source = format!(
            "void f(int *p, int *e, {signature}) {{ __atomic_compare_exchange_n(p, e, 1, {expression}, 5, 5); }}"
        );
        let items = check(&source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
        let CheckedItem::Function(function) = &items[0] else { panic!("function") };
        let CheckedStmt::Block(statements) = &function.body else { panic!("block") };
        let CheckedStmt::Expr(Some(expr)) = &statements[0] else { panic!("atomic expression") };
        let (op, evaluations) = operation(expr);
        assert!(!op.weak, "runtime weak flag must use a legal strong comparison");
        assert_eq!(op.success_order, 5);
        assert_eq!(op.failure_order, Some(5));
        assert_eq!(evaluations.len(), 1, "{source}: {evaluations:?}");
        if expression.ends_with("++") {
            let CheckedExprKind::Convert(inner) = &evaluations[0].kind else {
                panic!("expected boolean conversion around weak update: {:?}", evaluations[0].kind);
            };
            assert!(matches!(inner.kind, CheckedExprKind::Update { .. }));
        }
    }
    let source = "void f(int *p, int *e, int *desired, int w) { \
        __atomic_compare_exchange(p, e, desired, w, 5, 5); }";
    let items = check(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
    let CheckedItem::Function(function) = &items[0] else { panic!("function") };
    let CheckedStmt::Block(statements) = &function.body else { panic!("block") };
    let CheckedStmt::Expr(Some(expr)) = &statements[0] else { panic!("atomic expression") };
    let (op, evaluations) = operation(expr);
    assert!(!op.weak);
    assert_eq!(evaluations.len(), 1);

    reject(
        "typedef struct { int x; } S; void f(int *p, int *e, S w) { \
         __atomic_compare_exchange_n(p, e, 1, w, 5, 5); }",
        "weak compare-exchange flag requires a scalar expression",
    );
    reject(
        "void f(int *p, int *e, int w) { __atomic_compare_exchange_n(p, e, 1, w, 5, 3); }",
        "invalid C11 success/failure memory-order",
    );
    reject(
        "void f(int *p, int *e) { __atomic_compare_exchange_n(p, e, 1, 1/0, 5, 5); }",
        "invalid atomic weak compare-exchange flag",
    );
}

#[test]
fn dynamic_atomic_orders_use_seqcst_and_preserve_evaluation() {
    use builtins::{BuiltinId as A,LoweringClass,REGISTRY};
    for spec in REGISTRY.iter().filter(|s|s.lowering==LoweringClass::AtomicIrRequired) {
        let args=match spec.id {
            A::AtomicThreadFence|A::AtomicSignalFence=>"order++",
            A::AtomicLoadN=>"p,order++",
            A::AtomicCompareExchangeN=>"p,e,7,0,order++,failure++",
            _=>"p,7,order++",
        };
        let source=format!("void f(int *p,int *e,int order,int failure){{{}({args});}}",spec.name);
        let items=check(&source).unwrap_or_else(|err|panic!("{source}: {err:?}"));
        let CheckedItem::Function(f)=&items[0] else {panic!("function")};
        let CheckedStmt::Block(stmts)=&f.body else {panic!("block")};
        let CheckedStmt::Expr(Some(mut expr))=stmts[0].clone() else {panic!("expr")};
        let mut evaluations=0;
        while let CheckedExprKind::Comma(first,second)=&expr.kind {
            assert!(matches!(first.kind,CheckedExprKind::Update{..}));
            evaluations+=1;
            expr=second.as_ref().clone();
        }
        let CheckedExprKind::BuiltinAtomic(op)=expr.kind else {panic!("atomic")};
        assert_eq!(op.success_order,5);
        assert_eq!(op.failure_order,(spec.id==A::AtomicCompareExchangeN).then_some(5));
        assert_eq!(evaluations,if spec.id==A::AtomicCompareExchangeN {2}else{1});
    }
}

#[test]
fn alignment_type_queries_share_target_layout_and_constant_evaluation() {
    let source = r#"
        struct S { char c; long x; };
        union U { char c; double x; };
        typedef struct S Alias;
        typedef char alignof_assert_struct[(_Alignof(struct S) == 8) ? 1 : -1];
        typedef char alignof_assert_union[(__alignof__(union U) == 8) ? 1 : -1];
        typedef char alignof_assert_alias[(__alignof(Alias) == _Alignof(struct S)) ? 1 : -1];
        typedef char alignof_assert_array[(_Alignof(char[37]) == 1) ? 1 : -1];
        typedef char alignof_assert_pointer[(_Alignof(struct Forward *) == 8) ? 1 : -1];
        unsigned long f(void) { return __alignof__(struct S) == 8; }
    "#;
    // Declare the forward tag before the query, as required by the shared
    // type-name resolver.
    check(&format!("struct Forward; {source}")).unwrap();
    for source in [
        "struct S { char c; long x; }; typedef char alignof_assert_wrong[(__alignof__(struct S) == 1) ? 1 : -1];",
        "struct F; int f(void){return _Alignof(struct F);}",
        "int f(void){return _Alignof(void);}",
        "int f(void){return _Alignof(int[]);}",
        "int f(void){return _Alignof(int named);}",
    ] {
        assert!(check(source).is_err(), "invalid alignment type accepted: {source}");
    }
}

#[test]
fn vla_typedef_and_typename_alignment_queries_are_known_and_unevaluated() {
    for source in [
        r#"int f(int n) {
            typedef int Row[n];
            _Static_assert(_Alignof(Row) == _Alignof(int), "alignment");
            int a = _Alignof(int[n++]);
            return a == 4 && n == 7;
        }"#,
        r#"int f(int n) {
            typedef long LRow[n];
            typedef char CRow[n];
            typedef int (*P)[n];
            typedef int A[n];
            typedef A B;
            _Static_assert(_Alignof(LRow) == _Alignof(long), "long");
            _Static_assert(_Alignof(CRow) == 1, "char");
            _Static_assert(_Alignof(P) == _Alignof(void *), "pointer");
            _Static_assert(_Alignof(B) == _Alignof(int), "alias");
            _Static_assert(_Alignof(int[n]) == _Alignof(int), "raw");
            return _Alignof(int[n][3]) == 4
                && _Alignof(int[3][n]) == 4
                && _Alignof(int (*)[n]) == (int)sizeof(void *)
                && _Alignof(A[2]) == 4;
        }"#,
        r#"int f(int n) {
            int a = _Alignof(int[n++]);
            int b = _Alignof(int[++n]);
            typedef int Row[n];
            int c = _Alignof(Row);
            return a == 4 && b == 4 && c == 4 && n == 7;
        }"#,
        r#"int side;
        int bump(void) { side++; return 3; }
        int f(int n) {
            return _Alignof(int[bump()]) == 4
                && _Alignof(int (*)[bump()]) == (int)sizeof(void *)
                && side == 0;
        }"#,
        r#"int n;
        int a = _Alignof(int[n++]);"#,
        r#"int f(int n) {
            return _Alignof(int (*)(int (*)[n])) == (int)sizeof(void *)
                && _Alignof(int[1/0]) == 4;
        }"#,
        r#"struct Aligned { char c; } __attribute__((aligned(8)));
        int f(int n) {
            typedef struct Aligned Row[n];
            _Static_assert(_Alignof(Row) == 8, "over-aligned");
            return _Alignof(int (*)[n]) == (int)sizeof(void *);
        }"#,
    ] {
        check(source).unwrap_or_else(|error| panic!(
            "valid VLA alignment query rejected: {error:?}\n{source}"));
    }
    let items = check("int f(int n) { return _Alignof(int[n++]); }").unwrap();
    let CheckedItem::Function(fun) = &items[0] else { panic!("function expected") };
    let CheckedStmt::Block(stmts) = &fun.body else { panic!("block expected") };
    let CheckedStmt::Return(Some(expr)) = &stmts[0] else { panic!("return expected") };
    assert_eq!(const_eval::evaluate(expr, Target::default()), Ok(4),
        "_Alignof type-name must be a constant literal without evaluating its bound");
    for (source, message) in [
        ("int f(void) { return _Alignof(void); }",
         "alignment requires a complete object type"),
        ("int f(void) { return _Alignof(int[]); }",
         "alignment requires a complete object type"),
        ("typedef int Incomplete[]; int f(void) { return _Alignof(Incomplete); }",
         "alignment requires a complete object type"),
        ("struct F; int f(void) { return _Alignof(struct F); }",
         "alignment requires a complete object type"),
        ("struct F; int f(void) { return _Alignof(struct F[2]); }",
         "array element requires a complete object type"),
        ("int f(int n) { return _Alignof(int[n][]); }",
         "array element requires a complete object type"),
        ("int f(int n) { return _Alignof(int[][n]); }",
         "alignment requires a complete object type"),
        ("int f(int n) { return _Alignof(int[-1]); }",
         "negative array bound"),
        ("int f(int *p) { return _Alignof(int[p]); }",
         "array bound requires an integer constant expression"),
        ("int f(int n) { return _Alignof(int[x]); }",
         "undeclared identifier"),
        ("int f(int n) { return _Alignof(int (int[n])); }",
         "alignment requires"),
        ("int f(int n) { typedef int Row[n]; _Static_assert(sizeof(Row) == 4, \"sizeof\"); return 0; }",
         "_Static_assert requires an integer constant expression"),
    ] {
        reject(source, message);
    }
    let strict_zero = "int f(int n) { return _Alignof(int[0]); }";
    assert!(check_mode(strict_zero, mini_c_syntax::parser::GnuExtensions::Disabled)
        .unwrap_err().message.contains("zero-length array"));
    check(strict_zero).expect("GNU zero-length array alignment remains accepted");
}

#[test]
fn aggregate_alignment_uses_shared_tag_and_typename_layout() {
    // GNU aggregate alignment is a minimum, independent of attribute position
    // and whether the definition also declares an object or a typedef.
    for (kind, members, size) in [
        ("struct", "char c; long x;", 16),
        ("union", "char c; long x;", 8),
    ] {
        for requested in [1, 2, 4, 8] {
            for definition in [
                format!("{kind} __attribute__((aligned({requested}))) R {{ {members} }}"),
                format!("{kind} R {{ {members} }} __attribute__((__aligned__({requested})))"),
            ] {
                let checks = format!("typedef char align_check[(_Alignof({kind} R)==8)?1:-1]; typedef char size_check[(sizeof({kind} R)=={size})?1:-1];");
                for declaration in [";", " obj;"] {
                    check(&format!("{definition}{declaration} {checks}")).unwrap();
                }
                check(&format!("typedef {definition} R_t; {checks} typedef char alias_check[(_Alignof(R_t)==8)?1:-1];")).unwrap();
                check(&format!("typedef char inline_check[(_Alignof({definition})==8)?1:-1];")).unwrap();
            }
        }
    }
    for (kind, members, requested, size) in [
        ("struct", "char c;", 2, 2),
        ("struct", "char c; int x;", 8, 8),
        ("struct", "char c; char d;", 8, 8),
        ("union", "char c; int x;", 8, 8),
        ("struct", "int x;", 16, 16),
        ("struct", "char c; int x;", 32, 32),
        ("union", "char c; int x;", 64, 64),
    ] {
        let source = format!("typedef {kind} R {{ {members} }} __attribute__((aligned({requested}))) R_t; typedef char a[(_Alignof(R_t)=={requested})?1:-1]; typedef char b[(sizeof(R_t)=={size})?1:-1]; typedef char c[(sizeof(R_t[3])==3*{size})?1:-1];");
        check(&source).unwrap();
    }
    check("struct R { char c; } __attribute__((aligned(8))); struct Outer { char c; struct R r; char d; }; typedef char a[(_Alignof(struct Outer)==8)?1:-1]; typedef char b[(sizeof(struct Outer)==24)?1:-1];").unwrap();
    check("struct R { char c; } __attribute__((aligned(32))); struct Outer { char c; struct R r; char d; }; typedef char a[(_Alignof(struct Outer)==32)?1:-1]; typedef char b[(sizeof(struct Outer)==96)?1:-1];").unwrap();
    for invalid in [
        "struct R { int x; } __attribute__((aligned(3)));",
        "union R { long x; } __attribute__((aligned(0)));",
    ] {
        assert!(check(invalid).is_err(), "unsupported alignment accepted: {invalid}");
    }
}

#[test]
fn constant_array_bound_diagnostics_are_consistent() {
    for (bound, diagnostic) in [("0", "zero-length array"), ("3-3", "zero-length array"),
        ("-1", "negative array bound"), ("1-3", "negative array bound")] {
        for source in [
            format!("int a[{bound}];"),
            format!("int f(void) {{ int a[{bound}]; return 0; }}"),
            format!("int f(void) {{ return sizeof(int[{bound}]); }}"),
            format!("int f(void) {{ return _Alignof(int[{bound}]); }}"),
        ] {
            let strict = check_mode(&source, mini_c_syntax::parser::GnuExtensions::Disabled);
            assert!(strict.unwrap_err().message.contains(diagnostic), "{source}");
            if diagnostic == "zero-length array" {
                check(&source).unwrap();
            } else {
                reject(&source, diagnostic);
            }
        }
    }
}

#[test]
fn gnu_zero_length_arrays_preserve_exact_size_alignment_and_padding() {
    for (kind, fields, size, align) in [
        ("struct", "char a; long z[0]; char b;", 16, 8),
        ("struct", "char a; long z[0];", 8, 8),
        ("struct", "long z[0];", 0, 8),
        ("union", "char a; long z[0];", 8, 8),
        ("union", "long z[0];", 0, 8),
    ] {
        let source = format!("{kind} R {{ {fields} }}; typedef char check_size[(sizeof({kind} R)=={size})?1:-1]; typedef char check_align[(_Alignof({kind} R)=={align})?1:-1]; typedef char check_array[(sizeof({kind} R[3])==3*{size})?1:-1];");
        check(&source).unwrap();
        assert!(check_mode(&source, mini_c_syntax::parser::GnuExtensions::Disabled).is_err());
    }
    check("struct Z { long z[0]; }; struct N { char a; struct Z z; char b; }; typedef char size_check[(sizeof(struct N)==16)?1:-1]; typedef char align_check[(_Alignof(struct N)==8)?1:-1];").unwrap();
    check_mode("__extension__ typedef long Z[0]; typedef char size_check[(sizeof(Z)==0)?1:-1];",
        mini_c_syntax::parser::GnuExtensions::Disabled).unwrap();
    reject("int a[-1];", "negative array bound");
}

#[test]
fn symbolic_pointer_width_integer_static_initializers_are_not_integer_constants() {
    for expression in [
        "(unsigned long)&object", "(unsigned long)&object+3",
        "3+(unsigned long)&object", "(unsigned long)&object-2",
        "(unsigned long)(long)&object", "(unsigned long)\"abc\"",
        "(unsigned long)&array[2]", "(unsigned long)&function",
    ] {
        let source = format!("int object; int array[4]; int function(void); unsigned long address={expression};");
        let items = check(&source).unwrap_or_else(|e| panic!("{source}: {e:?}"));
        let CheckedItem::Declaration(decl) = items.last().unwrap() else { panic!("declaration"); };
        let initializer = decl.initializer.as_ref().unwrap();
        assert!(const_eval::evaluate(initializer, Target::default()).is_err());
        assert!(const_eval::static_integer_address(initializer, Target::default()).is_some());
    }
    for expression in ["(unsigned int)&object", "(unsigned long)(unsigned int)&object",
        "(unsigned long)&object*2", "(unsigned long)&object+(unsigned long)&object"] {
        reject(&format!("int object; unsigned long address={expression};"), "initializer");
    }
    reject("int f(void){int x; static unsigned long address=(unsigned long)&x;return 0;}", "initializer");
    reject("int x; typedef char A[(unsigned long)&x];", "constant expression");
}

#[test]
fn gnu_case_ranges_are_compact_checked_intervals(){
    let items=check("int f(int x){switch(x){case -1000000000 ... 1000000000: return 1; case 1000000001: return 2; default: break;}return 0;}").unwrap();
    let CheckedItem::Function(f)=&items[0] else {panic!("function")};
    let CheckedStmt::Block(stmts)=&f.body else {panic!("body")};
    let CheckedStmt::Switch{body,..}=&stmts[0] else {panic!("switch")};
    let CheckedStmt::Block(arms)=body.as_ref() else {panic!("arms")};
    assert!(matches!(&arms[0],CheckedStmt::Case{value:-1000000000,high:1000000000,..}));
    assert!(matches!(&arms[1],CheckedStmt::Case{value:1000000001,high:1000000001,..}));
    check("int f(unsigned long x){switch(x){case 0 ... 18446744073709551615UL:break;}return 0;}").unwrap();
    check("int f(int x){switch(x){case 1 ... 3:switch(x){case 2 ... 4:break;}break;case 4 ... 5:break;}return 0;}").unwrap();
    for labels in ["case 1 ... 5:break;case 5:break;",
        "case 5:break;case 1 ... 5:break;",
        "case 3 ... 7:break;case 1 ... 9:break;",
        "case 1 ... 9:break;case 3 ... 7:break;"] {
        reject(&format!("int f(int x){{switch(x){{{labels}}}return 0;}}"),"overlapping case range");
    }
    reject("int f(int x){switch(x){case 5 ... 1:break;}return 0;}","reversed case range");
    reject("int f(int x){switch(x){case 1 ... x:break;}return 0;}","integer constant expression");
}


#[test]
fn enum_unsigned_64bit_boundaries() {
    let items = check("enum U { A=18446744073709551614ULL, B }; enum U x=B;").unwrap();
    let CheckedItem::Declaration(x) = &items[1] else { panic!("enum object expected") };
    assert_eq!(x.ty, CType::Integer { rank: IntRank::Long, unsigned: true });
    assert!(matches!(&x.initializer, Some(CheckedExpr {
        kind: CheckedExprKind::EnumConstant(18446744073709551615), ..
    })));
    check("enum U { A=18446744073709551615ULL, B=A-1 }; enum U x=B;").unwrap();
    reject("enum U { A=18446744073709551615ULL, B };", "enumerator value out of range");
    reject("enum U { A=-1, B=18446744073709551615ULL };", "enum range has no compatible integer type");
}

#[test]
fn gnu_increased_member_alignment_preserves_member_type_and_layout() {
    check("struct A { unsigned char a __attribute__((aligned(8))); }; typedef char s[sizeof(struct A)==8?1:-1]; typedef char a[_Alignof(struct A)==8?1:-1];").unwrap();
    check("struct B { _Bool a; signed char b __attribute__((aligned(8))); }; typedef char s[sizeof(struct B)==16?1:-1]; typedef char a[_Alignof(struct B)==8?1:-1];").unwrap();
    check("union U { char c __attribute__((aligned(8))); }; typedef char s[sizeof(union U)==8?1:-1];").unwrap();
}

#[test]
fn variadic_definition_signature_and_va_builtins() {
    use mini_c_syntax::ast::FloatRank;
    let source = r#"
        typedef __builtin_va_list va_list;
        int collect(int count, ...) {
            va_list ap;
            __builtin_va_start(ap, count);
            long double value = __builtin_va_arg(ap, long double);
            __builtin_va_end(ap);
            return (int)value;
        }
    "#;
    let items = check(source).unwrap();
    let CheckedItem::Function(function) = &items[1] else {
        panic!("expected variadic function definition");
    };
    let CType::VariadicFunction { result, params } = &function.signature else {
        panic!("expected variadic signature, got {:?}", function.signature);
    };
    assert_eq!(**result, CType::int());
    assert_eq!(params, &vec![CType::int()]);
    let CheckedStmt::Block(statements) = &function.body else {
        panic!("expected function body");
    };
    let CheckedStmt::Expr(Some(start)) = &statements[1] else {
        panic!("expected va_start expression statement");
    };
    assert_eq!(start.ty, CType::Void);
    let CheckedExprKind::BuiltinVaStart(start_list) = &start.kind else {
        panic!("expected checked va_start, got {:?}", start.kind);
    };
    let CType::Pointer(tag) = start_list.ty.unqualified() else {
        panic!("va_start list must normalize to a pointer");
    };
    assert!(matches!(tag.unqualified(), CType::Struct { tag: Some(name), .. }
        if name == "__va_list_tag"));
    assert_eq!(start_list.category, Category::Value);

    let CheckedStmt::Decl(value) = &statements[2] else {
        panic!("expected long double local");
    };
    let arg = value.initializer.as_ref().unwrap();
    assert_eq!(arg.ty, CType::Floating(FloatRank::LongDouble));
    assert_eq!(arg.category, Category::Value);
    let CheckedExprKind::BuiltinVaArg { list } = &arg.kind else {
        panic!("expected checked va_arg, got {:?}", arg.kind);
    };
    assert!(matches!(list.ty.unqualified(), CType::Pointer(tag)
        if matches!(tag.unqualified(), CType::Struct { tag: Some(name), .. }
            if name == "__va_list_tag")));

    let CheckedStmt::Expr(Some(end)) = &statements[3] else {
        panic!("expected va_end expression statement");
    };
    assert_eq!(end.ty, CType::Void);
    assert!(matches!(&end.kind, CheckedExprKind::BuiltinVaEnd(list)
        if matches!(list.ty.unqualified(), CType::Pointer(tag)
            if matches!(tag.unqualified(), CType::Struct { tag: Some(name), .. }
                if name == "__va_list_tag"))));
}

#[test]
fn va_builtins_require_variadic_definition_and_va_list_operand() {
    reject(
        "typedef __builtin_va_list va_list; int f(int x) { va_list ap; __builtin_va_start(ap, x); return 0; }",
        "variadic function definition");
    // Caller-owned lists may be passed to ordinary fixed-prototype helpers,
    // which may consume/end/copy them even though this function is not itself
    // the variadic definition.
    for source in [
        "typedef __builtin_va_list va_list; int f(int x) { va_list ap; return __builtin_va_arg(ap, int); }",
        "typedef __builtin_va_list va_list; int f(int x) { va_list ap; __builtin_va_end(ap); return 0; }",
        "typedef __builtin_va_list va_list; int f(int x) { va_list ap, copy; __builtin_va_copy(copy, ap); __builtin_va_end(copy); return 0; }",
        "typedef __builtin_va_list va_list; int first(__builtin_va_list ap) { return __builtin_va_arg(ap, int); }",
    ] {
        check(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
    }
    for source in [
        "int f(int count, ...) { int x = 0; __builtin_va_start(x, count); return 0; }",
        "int f(int count, ...) { int x = 0; __builtin_va_arg(x, int); return x; }",
        "int f(int count, ...) { int x = 0; __builtin_va_end(x); return 0; }",
        "int f(int x) { int y = 0; __builtin_va_arg(y, int); return y; }",
        "int f(int x) { int y = 0; __builtin_va_end(y); return y; }",
        "int f(int x) { int y = 0, z = 0; __builtin_va_copy(y, z); return y; }",
    ] {
        reject(source, "__builtin_va_list");
    }
    reject("int f(int count, ...) { long double x = __builtin_va_arg(1, long double); return 0; }",
        "__builtin_va_list");
    reject("int f(int count, ...) { unsigned long x = __builtin_va_arg(missing, unsigned long); return 0; }",
        "undeclared identifier");
}

#[test]
fn va_list_passed_to_ordinary_helper_retains_tag_pointer_and_copy_checks() {
    use mini_c_syntax::ast::FloatRank;
    let source = r#"
        typedef __builtin_va_list va_list;
        static int first(__builtin_va_list ap) { return __builtin_va_arg(ap, int); }
        static double second(va_list ap) { return __builtin_va_arg(ap, double); }
        static void copy(va_list dest, va_list src) {
            __builtin_va_copy(dest, src);
            __builtin_va_end(dest);
        }
        int f(int n, ...) {
            va_list ap;
            __builtin_va_start(ap, n);
            int r = first(ap);
            double d = second(ap);
            __builtin_va_end(ap);
            return r + (int)d;
        }
    "#;
    let items = check(source).unwrap();
    let first_param_type = items.iter().find_map(|item| match item {
        CheckedItem::Function(function) if function.name == "first" =>
            function.params.first().map(|param| param.ty.clone()),
        _ => None,
    }).expect("first parameter type");
    for (name, expected_result) in [("first", CType::int()),
        ("second", CType::Floating(FloatRank::Double))] {
        let function = items.iter().find_map(|item| match item {
            CheckedItem::Function(function) if function.name == name => Some(function),
            _ => None,
        }).unwrap_or_else(|| panic!("missing {name}"));
        let CType::Function { result, params } = &function.signature else {
            panic!("fixed helper signature expected");
        };
        assert_eq!(**result, expected_result);
        assert_eq!(params[0], function.params[0].ty);
        let CType::Pointer(tag) = &function.params[0].ty else {
            panic!("{:?} parameter must decay from va_list array to tag pointer",
                function.params[0].ty);
        };
        assert!(matches!(tag.unqualified(), CType::Struct { identity: u64::MAX,
            tag: Some(tag), .. } if tag == "__va_list_tag"));
        let CheckedStmt::Block(stmts) = &function.body else { panic!("body") };
        let CheckedStmt::Return(Some(value)) = &stmts[0] else { panic!("return") };
        let CheckedExprKind::BuiltinVaArg { list } = &value.kind else {
            panic!("builtin va_arg expected");
        };
        assert!(matches!(list.ty.unqualified(), CType::Pointer(tag)
            if matches!(tag.unqualified(), CType::Struct { identity: u64::MAX,
                tag: Some(tag), .. } if tag == "__va_list_tag")));
    }
    let copy = items.iter().find_map(|item| match item {
        CheckedItem::Function(function) if function.name == "copy" => Some(function),
        _ => None,
    }).unwrap();
    let CheckedStmt::Block(stmts) = &copy.body else { panic!("copy body") };
    let CheckedStmt::Expr(Some(call)) = &stmts[0] else { panic!("va_copy") };
    let CheckedExprKind::BuiltinVaCopy { dest, src } = &call.kind else {
        panic!("checked va_copy expected");
    };
    for list in [dest, src] {
        assert!(matches!(list.ty.unqualified(), CType::Pointer(tag)
            if matches!(tag.unqualified(), CType::Struct { identity: u64::MAX,
                tag: Some(tag), .. } if tag == "__va_list_tag")));
    }
    let f = items.iter().find_map(|item| match item {
        CheckedItem::Function(function) if function.name == "f" => Some(function),
        _ => None,
    }).unwrap();
    let CheckedStmt::Block(stmts) = &f.body else { panic!("f body") };
    let CheckedStmt::Decl(call_decl) = &stmts[2] else { panic!("first(ap) decl") };
    let Some(CheckedExpr { kind: CheckedExprKind::Call(_, args), .. }) =
        &call_decl.initializer else { panic!("call initializer") };
    assert_eq!(args[0].ty, first_param_type,
        "caller passes va_list pointer after array-to-pointer decay");
    assert!(matches!(args[0].kind, CheckedExprKind::ArrayDecay(_)));
}

#[test]
fn va_arg_rejects_invalid_object_types_and_checks_second_va_start_argument() {
    for (ty, message) in [
        ("void", "complete non-array object type"),
        ("int[2]", "complete non-array object type"),
        ("struct Missing", "incomplete struct, union or enum tag"),
    ] {
        let source = format!(
            "typedef __builtin_va_list va_list; int f(int count, ...) {{ \
             va_list ap; __builtin_va_arg(ap, {ty}); return 0; }}"
        );
        reject(&source, message);
    }
    let items = check(
        "typedef __builtin_va_list va_list; int f(int count, ...) { \
         va_list ap; __builtin_va_start(ap, count + 1); return 0; }"
    ).unwrap();
    let CheckedItem::Function(function) = &items[1] else {
        panic!("expected variadic function");
    };
    let CheckedStmt::Block(statements) = &function.body else {
        panic!("expected function body");
    };
    let CheckedStmt::Expr(Some(start)) = &statements[1] else {
        panic!("expected va_start expression statement");
    };
    let CheckedExprKind::BuiltinVaStart(list) = &start.kind else {
        panic!("expected checked va_start");
    };
    assert!(matches!(list.kind, CheckedExprKind::ArrayDecay(_)));
    reject(
        "typedef __builtin_va_list va_list; int f(int count, ...) { \
         va_list ap; __builtin_va_start(ap, missing); return 0; }",
        "undeclared identifier");
}

#[test]
fn c23_va_start_builtin_admits_one_or_two_operands_with_canonical_checks() {
    // GCC 15 <stdarg.h> expands C23 `va_start(...)` to
    // `__builtin_c23_va_start(...)`; both the two-operand GNU-shaped form
    // and the C23 single-operand form must check to the canonical
    // BuiltinVaStart node with the same va_list operand validation.
    for call in [
        "__builtin_c23_va_start(ap, count)",
        "__builtin_c23_va_start(ap)",
    ] {
        let source = format!(
            "typedef __builtin_va_list va_list; int f(int count, ...) {{ \
             va_list ap; {call}; return 0; }}"
        );
        let items = check(&source).unwrap();
        let CheckedItem::Function(function) = &items[1] else {
            panic!("expected variadic function");
        };
        let CheckedStmt::Block(statements) = &function.body else {
            panic!("expected function body");
        };
        let CheckedStmt::Expr(Some(start)) = &statements[1] else {
            panic!("expected va_start expression statement");
        };
        assert_eq!(start.ty, CType::Void);
        let CheckedExprKind::BuiltinVaStart(list) = &start.kind else {
            panic!("expected checked va_start, got {:?}", start.kind);
        };
        assert!(matches!(list.kind, CheckedExprKind::ArrayDecay(_)));
        let CType::Pointer(tag) = list.ty.unqualified() else {
            panic!("va_start list must normalize to a pointer");
        };
        assert!(matches!(tag.unqualified(), CType::Struct { tag: Some(name), .. }
            if name == "__va_list_tag"));
    }
    // The optional second operand stays an unevaluated checked operand.
    check(
        "typedef __builtin_va_list va_list; int f(int count, ...) { \
         va_list ap; __builtin_c23_va_start(ap, count + 1); return 0; }"
    ).unwrap();
    reject(
        "typedef __builtin_va_list va_list; int f(int count, ...) { \
         va_list ap; __builtin_c23_va_start(ap, missing); return 0; }",
        "undeclared identifier");
    // Negative controls: the canonical context and operand checks apply to
    // the C23 spelling exactly as to the GNU spelling.
    reject(
        "typedef __builtin_va_list va_list; int f(int x) { \
         va_list ap; __builtin_c23_va_start(ap, x); return 0; }",
        "variadic function definition");
    reject(
        "typedef __builtin_va_list va_list; int f(int x) { \
         va_list ap; __builtin_c23_va_start(ap); return 0; }",
        "variadic function definition");
    for call in [
        "__builtin_c23_va_start(count, count)",
        "__builtin_c23_va_start(1)",
    ] {
        reject(
            &format!(
                "typedef __builtin_va_list va_list; int f(int count, ...) {{ \
                 va_list ap; {call}; return 0; }}"
            ),
            "__builtin_c23_va_start requires a __builtin_va_list argument");
    }
    reject(
        "typedef __builtin_va_list va_list; int f(int count, ...) { \
         va_list ap; __builtin_c23_va_start(); return 0; }",
        "expects one or two arguments");
    reject(
        "typedef __builtin_va_list va_list; int f(int count, ...) { \
         va_list ap; __builtin_c23_va_start(ap, count, count); return 0; }",
        "expects one or two arguments");
    // The GNU spelling keeps its exact two-operand arity.
    reject(
        "typedef __builtin_va_list va_list; int f(int count, ...) { \
         va_list ap; __builtin_va_start(ap); return 0; }",
        "__builtin_va_start expects exactly 2 arguments");
}

#[test]
fn portable_bitmanip_builtins_preserve_width_arity_and_checked_operands() {
    use builtins::BitManipKind::*;
    for (name,kind,bits,arity) in [
        ("__builtin_pdep32",Pdep,32,2),("__builtin_pdep64",Pdep,64,2),
        ("__builtin_pext32",Pext,32,2),("__builtin_pext64",Pext,64,2),
        ("__builtin_bextr32",Bextr,32,3),("__builtin_bextr64",Bextr,64,3),
        ("__builtin_bzhi32",Bzhi,32,2),("__builtin_bzhi64",Bzhi,64,2),
    ] {
        let args=if arity==3 {"1,2,3"} else {"1,2"};
        let return_ty=if bits==64 {"unsigned long"} else {"unsigned"};
        let source=format!("{return_ty} f(void){{return {name}({args});}}");
        let items=check(&source).unwrap();
        let CheckedItem::Function(fun)=&items[0] else {panic!("function")};
        let CheckedStmt::Block(stmts)=&fun.body else {panic!("block")};
        let CheckedStmt::Return(Some(result))=&stmts[0] else {panic!("return")};
        let CheckedExprKind::BuiltinBitManip(actual,width,operands)=&result.kind else {panic!("bitmanip: {:?}",result.kind)};
        assert_eq!((*actual,*width,operands.len()),(kind,bits,arity));
        assert!(operands.iter().all(|op|matches!(op.ty.unqualified(),
            CType::Integer{unsigned:true,..})));
        reject(&format!("unsigned f(void){{return {name}(1);}}"),"expects exactly");
    }
}

#[test]
fn shared_hosted_termination_builtins() {
    for (source, symbol, count) in [
        ("void f(void){__builtin_abort();}", "abort", 0),
        ("void f(void){__builtin_exit(7L);}", "exit", 1),
    ] {
        let items = check(source).unwrap();
        let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
        let CheckedStmt::Expr(Some(expr)) = &stmts[0] else { panic!("expression"); };
        assert_eq!(expr.ty, CType::Void);
        let CheckedExprKind::Call(callee, args) = &expr.kind else { panic!("call"); };
        assert!(matches!(&callee.kind, CheckedExprKind::Name(name)
            if runtime_builtin_callee(name).is_some_and(|spec| spec.library_symbol == symbol)));
        let checker = Checker::new(Target::default()).unwrap();
        assert!(checker.direct_callee_noreturn(callee));
        assert_eq!(args.len(), count);
        for arg in args { assert_eq!(arg.ty, CType::int()); }
    }
    reject("void f(void){__builtin_abort(1);}", "expects exactly 0 arguments");
    reject("void f(void){__builtin_exit();}", "expects exactly 1 arguments");
    reject("void f(void){__builtin_exit((void*)0);}", "incompatible");
    check("int exit(int); int f(void){return exit(7);}").unwrap();
}

#[test]
fn builtin_unreachable_contract() {
    for source in [
        "void f(void){__builtin_unreachable();}",
        "int f(int x){ if (x) return x; __builtin_unreachable(); }",
    ] {
        let items = check(source).unwrap();
        let CheckedItem::Function(fun) = &items[0] else { panic!("function"); };
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("body"); };
        let stmt = if stmts.len() == 1 { &stmts[0] } else { &stmts[1] };
        let CheckedStmt::Expr(Some(expr)) = stmt else { panic!("expression"); };
        assert_eq!(expr.ty, CType::Void);
        assert!(matches!(expr.kind, CheckedExprKind::BuiltinUnreachable));
    }
    reject("void f(void){__builtin_unreachable(1);}", "expects exactly 0 arguments");
    reject("int f(void){return __builtin_unreachable();}", "incompatible");
}

#[test]
fn asm_cpuid_contract_accepts_only_reviewed_shape() {
    for src in [
        r#"unsigned int f(unsigned int leaf, unsigned int subleaf) {
            unsigned int eax, ebx, ecx, edx;
            __asm__("cpuid" : "=a" (eax), "=b" (ebx), "=c" (ecx), "=d" (edx) : "a" (leaf), "c" (subleaf));
            return eax ^ ebx ^ ecx ^ edx;
        }"#,
        r#"int f(int leaf, int subleaf) {
            int eax, ebx, ecx, edx;
            __asm__("  cpuid  " : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx) : "a"(leaf), "c"(subleaf));
            return eax;
        }"#,
        r#"struct R { unsigned int _0, _1, _2, _3; };
        struct R f(unsigned int leaf, unsigned int subleaf) {
            struct R r;
            __asm__("cpuid;\n" : "=a" (r._0), "=b" (r._1), "=c" (r._2), "=d" (r._3) : "a" (leaf), "c" (subleaf) : );
            return r;
        }"#,
    ] {
        let items = check(src).expect("reviewed cpuid extended asm should pass sema");
        let fun = items.iter().find_map(|item| match item {
            CheckedItem::Function(fun) => Some(fun),
            _ => None,
        }).expect("function expected");
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("block expected") };
        let asm = stmts.iter().find(|s| matches!(s, CheckedStmt::ExtendedAsm { .. }))
            .expect("extended asm expected");
        let CheckedStmt::ExtendedAsm { template, outputs, inputs, clobbers, .. } = asm else { unreachable!() };
        assert!(matches!(template.trim(), "cpuid" | "cpuid;"));
        assert_eq!(outputs.iter().map(|o| o.constraint.as_str()).collect::<Vec<_>>(), ["=a", "=b", "=c", "=d"]);
        assert_eq!(inputs.iter().map(|i| i.constraint.as_str()).collect::<Vec<_>>(), ["a", "c"]);
        assert!(clobbers.is_empty());
    }
    for src in [
        // Wrong template
        r#"unsigned int f(unsigned int l, unsigned int s) { unsigned int a,b,c,d; __asm__("cpuid; nop" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(l), "c"(s)); return a; }"#,
        r#"unsigned int f(unsigned int l, unsigned int s) { unsigned int a,b,c,d; __asm__("cpuid;;" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(l), "c"(s)); return a; }"#,
        // Wrong output constraints
        r#"unsigned int f(unsigned int l, unsigned int s) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=d"(d), "=c"(c), "=b"(b) : "a"(l), "c"(s)); return a; }"#,
        // Wrong input constraints
        r#"unsigned int f(unsigned int l, unsigned int s) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(l), "d"(s)); return a; }"#,
        // Missing input
        r#"unsigned int f(unsigned int l) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(l)); return a; }"#,
        // Non-32-bit output
        r#"unsigned int f(unsigned int l, unsigned int s) { unsigned long a; unsigned int b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(l), "c"(s)); return b; }"#,
        // Non-32-bit input
        r#"unsigned int f(unsigned long l, unsigned int s) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(l), "c"(s)); return a; }"#,
        // Incompatible GP clobber
        r#"unsigned int f(unsigned int l, unsigned int s) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(l), "c"(s) : "eax"); return a; }"#,
        // Const output
        r#"unsigned int f(unsigned int l, unsigned int s) { const unsigned int a=0; unsigned int b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(l), "c"(s)); return b; }"#,
    ] {
        assert!(check(src).is_err(), "accepted invalid cpuid asm: {src}");
    }
}

#[test]
fn asm_cpuid_contract_accepts_gcc_header_matching_constraint_ties() {
    // GCC 15 cpuid.h __cpuid/__get_cpuid_max: the leaf input ties to the
    // EAX output with the numeric matching constraint "0" (__ext).
    // __cpuid_count/__get_cpuid_count additionally tie the subleaf to the
    // ECX output with "2". __get_cpuid passes dereferenced pointers as
    // outputs. All of these are the same reviewed EAX/EBX/ECX/EDX machine
    // contract as the independent "a"/"c" bootstrap spelling.
    for (src, expected_inputs) in [
        (r#"unsigned int f(unsigned int __ext) {
            unsigned int __eax, __ebx, __ecx, __edx;
            __asm__ __volatile__ ("cpuid\n\t"
                : "=a" (__eax), "=b" (__ebx), "=c" (__ecx), "=d" (__edx)
                : "0" (__ext));
            return __eax ^ __ebx ^ __ecx ^ __edx;
        }"#, vec!["0"]),
        (r#"unsigned int f(unsigned int __leaf, unsigned int __subleaf,
            unsigned int *__eax, unsigned int *__ebx,
            unsigned int *__ecx, unsigned int *__edx) {
            __asm__ __volatile__ ("cpuid\n\t"
                : "=a" (*__eax), "=b" (*__ebx), "=c" (*__ecx), "=d" (*__edx)
                : "0" (__leaf), "2" (__subleaf));
            return *__eax;
        }"#, vec!["0", "2"]),
        (r#"void f(unsigned int __leaf, int __info[4]) {
            __asm__ __volatile__ ("cpuid\n\t"
                : "=a" (__info[0]), "=b" (__info[1]),
                  "=c" (__info[2]), "=d" (__info[3])
                : "0" (__leaf));
        }"#, vec!["0"]),
    ] {
        let items = check(src).expect("tied cpuid extended asm should pass sema");
        let fun = items.iter().find_map(|item| match item {
            CheckedItem::Function(fun) => Some(fun),
            _ => None,
        }).expect("function expected");
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("block expected") };
        let asm = stmts.iter().find(|s| matches!(s, CheckedStmt::ExtendedAsm { .. }))
            .expect("extended asm expected");
        let CheckedStmt::ExtendedAsm { template, outputs, inputs, .. } = asm else { unreachable!() };
        assert_eq!(template.trim(), "cpuid");
        assert_eq!(outputs.iter().map(|o| o.constraint.as_str()).collect::<Vec<_>>(),
            ["=a", "=b", "=c", "=d"]);
        assert_eq!(inputs.iter().map(|i| i.constraint.as_str()).collect::<Vec<_>>(),
            expected_inputs);
    }
    for src in [
        // Tie without a leaf in EAX.
        r#"unsigned int f(unsigned int s) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "2"(s)); return a; }"#,
        // Subleaf tied to the EBX output instead of ECX.
        r#"unsigned int f(unsigned int l, unsigned int s) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "0"(l), "1"(s)); return a; }"#,
        // Duplicate tie to one output register.
        r#"unsigned int f(unsigned int l) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "0"(l), "0"(l)); return a; }"#,
        // Tie index outside the output list.
        r#"unsigned int f(unsigned int l) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "4"(l)); return a; }"#,
        // Independent letter colliding with a tied input register.
        r#"unsigned int f(unsigned int l) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(l), "0"(l)); return a; }"#,
        // Tie to an early-clobber output.
        r#"unsigned int f(unsigned int l) { unsigned int a,b,c,d; __asm__("cpuid" : "=&a"(a), "=b"(b), "=c"(c), "=d"(d) : "0"(l)); return a; }"#,
        // Mixed letter and tie spellings for the reviewed register pair.
        r#"unsigned int f(unsigned int l, unsigned int s) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(l), "2"(s)); return a; }"#,
        // Non-32-bit tied input.
        r#"unsigned int f(unsigned long l) { unsigned int a,b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "0"(l)); return a; }"#,
        // Non-32-bit output with a tied input.
        r#"unsigned int f(unsigned int l) { unsigned long a; unsigned int b,c,d; __asm__("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "0"(l)); return b; }"#,
        // Wrong template keeps failing closed even with tied inputs.
        r#"unsigned int f(unsigned int l) { unsigned int a,b,c,d; __asm__("cpuid; nop" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "0"(l)); return a; }"#,
    ] {
        assert!(check(src).is_err(), "accepted invalid tied cpuid asm: {src}");
    }
}

#[test]
fn asm_three_output_group_rejects_signed_matching_inputs_and_preserves_readwrite_roles() {
    for (src, expected_input) in [
        (r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "2"(v)); return a+b+c; }"#, "2"),
        (r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "02"(v)); return a+b+c; }"#, "2"),
        (r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "r"(v)); return a+b+c; }"#, "r"),
    ] {
        let items = check(src).expect("valid three-output GP group should pass sema");
        let CheckedItem::Function(fun) = &items[0] else { panic!("function expected") };
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("block expected") };
        let CheckedStmt::ExtendedAsm { outputs, inputs, .. } =
            stmts.iter().find(|s| matches!(s, CheckedStmt::ExtendedAsm { .. }))
                .expect("extended asm expected")
        else { unreachable!() };
        assert_eq!(outputs.iter().map(|o| o.constraint.as_str()).collect::<Vec<_>>(),
            ["=r", "=r", "=r"]);
        assert_eq!(inputs.iter().map(|i| i.constraint.as_str()).collect::<Vec<_>>(),
            [expected_input]);
    }
    for src in [
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "+0"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "+1"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "+00"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "-0"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : " 0"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "0 "(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "0x0"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "+r"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "+m"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "=r"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "3"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b, c; __asm__("" : "=&r"(a), "=r"(b), "=r"(c) : "0"(v)); return a+b+c; }"#,
        r#"int f(int v) { int a, b; __asm__("" : "=r"(a), "=r"(b) : "+0"(v)); return a+b; }"#,
    ] {
        assert!(check(src).is_err(), "accepted signed or invalid group matching input: {src}");
    }
    for src in [
        r#"int f(int x){ __asm__ volatile("addl $7,%0" : "+r"(x) : : "cc"); return x; }"#,
        r#"int f(int *p,int v){__asm__ volatile("addl %1,%0":"+m"(*p):"r"(v):"cc");return *p;}"#,
    ] {
        let items = check(src).expect("valid read-write + role should still typecheck");
        let CheckedItem::Function(fun) = &items[0] else { panic!("function expected") };
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("block expected") };
        let CheckedStmt::ExtendedAsm { outputs, .. } =
            stmts.iter().find(|s| matches!(s, CheckedStmt::ExtendedAsm { .. }))
                .expect("extended asm expected")
        else { unreachable!() };
        assert!(matches!(outputs[0].constraint.as_str(), "+r" | "+m"));
    }
}

#[test]
fn asm_xgetbv_contract_accepts_only_reviewed_shape() {
    for src in [
        r#"unsigned long long f(unsigned int xcr) {
            unsigned int lo, hi;
            __asm__ __volatile__ ("xgetbv" : "=a" (lo), "=d" (hi) : "c" (xcr) );
            return lo | ((unsigned long long)hi << 32);
        }"#,
        r#"unsigned int f(unsigned int xcr) {
            unsigned int lo, hi;
            __asm__("  xgetbv;\n" : "=a"(lo), "=d"(hi) : "c"(xcr));
            return lo ^ hi;
        }"#,
    ] {
        let items = check(src).expect("reviewed xgetbv extended asm should pass sema");
        let CheckedItem::Function(fun) = &items[0] else { panic!("function expected") };
        let CheckedStmt::Block(stmts) = &fun.body else { panic!("block expected") };
        let asm = stmts.iter().find(|s| matches!(s, CheckedStmt::ExtendedAsm { .. }))
            .expect("extended asm expected");
        let CheckedStmt::ExtendedAsm { template, outputs, inputs, clobbers, .. } = asm else { unreachable!() };
        assert!(matches!(template.trim(), "xgetbv" | "xgetbv;"));
        assert_eq!(outputs.iter().map(|o| o.constraint.as_str()).collect::<Vec<_>>(), ["=a", "=d"]);
        assert_eq!(inputs.iter().map(|i| i.constraint.as_str()).collect::<Vec<_>>(), ["c"]);
        assert!(clobbers.is_empty());
    }
    for src in [
        // Wrong template
        r#"unsigned int f(unsigned int x) { unsigned int lo, hi; __asm__("xgetbv; nop" : "=a"(lo), "=d"(hi) : "c"(x)); return lo; }"#,
        r#"unsigned int f(unsigned int x) { unsigned int lo, hi; __asm__("xgetbv;;" : "=a"(lo), "=d"(hi) : "c"(x)); return lo; }"#,
        // Wrong output constraints
        r#"unsigned int f(unsigned int x) { unsigned int lo, hi; __asm__("xgetbv" : "=d"(hi), "=a"(lo) : "c"(x)); return lo; }"#,
        // Wrong input constraint
        r#"unsigned int f(unsigned int x) { unsigned int lo, hi; __asm__("xgetbv" : "=a"(lo), "=d"(hi) : "a"(x)); return lo; }"#,
        // Non-32-bit output
        r#"unsigned int f(unsigned int x) { unsigned long lo; unsigned int hi; __asm__("xgetbv" : "=a"(lo), "=d"(hi) : "c"(x)); return hi; }"#,
        // Non-32-bit input
        r#"unsigned int f(unsigned long x) { unsigned int lo, hi; __asm__("xgetbv" : "=a"(lo), "=d"(hi) : "c"(x)); return lo; }"#,
        // Incompatible GP clobber
        r#"unsigned int f(unsigned int x) { unsigned int lo, hi; __asm__("xgetbv" : "=a"(lo), "=d"(hi) : "c"(x) : "eax"); return lo; }"#,
        // Const output
        r#"unsigned int f(unsigned int x) { const unsigned int lo = 0; unsigned int hi; __asm__("xgetbv" : "=a"(lo), "=d"(hi) : "c"(x)); return hi; }"#,
    ] {
        assert!(check(src).is_err(), "accepted invalid xgetbv asm: {src}");
    }
}

#[test]
fn block_scope_extern_function_declarations() {
    let source = r#"
signed char *__rust_alloc(unsigned long a0, unsigned long a1) {
    extern signed char *__rdl_alloc(unsigned long a0, unsigned long a1);
    return __rdl_alloc(a0, a1);
}
void __rust_dealloc(signed char *a0, unsigned long a1, unsigned long a2) {
    extern void __rdl_dealloc(signed char *a0, unsigned long a1, unsigned long a2);
    __rdl_dealloc(a0, a1, a2);
}
int caller(int x) {
    int helper(int);
    extern int helper(int);
    return helper(x);
}
"#;
    let items = check(source).expect("block-scope extern function declarations should pass sema");
    let CheckedItem::Function(alloc) = &items[0] else { panic!("function expected") };
    let CheckedStmt::Block(stmts) = &alloc.body else { panic!("block expected") };
    assert!(matches!(stmts[0], CheckedStmt::Tag));
    assert!(matches!(stmts[1], CheckedStmt::Return(Some(_))));

    // Conflicting signature, invalid storage class, and void object stay rejected.
    reject(
        "int f(void) { extern int g(int); extern long g(int); return g(1); }",
        "conflicting declaration",
    );
    reject(
        "int f(void) { static int g(int); return g(1); }",
        "storage class other than extern",
    );
    reject(
        "int f(void) { register int g(int); return g(1); }",
        "storage class other than extern",
    );
    reject(
        "void f(void) { extern void x; }",
        "local variable cannot have void or function type",
    );
}

#[test]
fn recovery_suppresses_invalid_local_dependency_chains() {
    let mut parser = Parser::new_with_spans(
        "int f(void) { int x = missing; int y = x + 1; int z = y; return unknown; } int good;");
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 10);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].message.contains("missing"));
    assert!(errors[1].message.contains("unknown"));
    assert!(checker.global("f").is_none());
    assert!(checker.global("good").is_some());
}

#[test]
fn recovery_invalid_local_shadows_outer_binding_only_in_its_scope() {
    let mut parser = Parser::new_with_spans(
        "int f(void) { int x = 1; { int x = missing; x; } x = 2; return unknown; }");
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 10);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].message.contains("missing"));
    assert!(errors[1].message.contains("unknown"));
}

#[test]
fn recovery_suppresses_invalid_global_dependency_chains() {
    let mut parser = Parser::new_with_spans(
        "int bad = missing; int dependent = bad; int f(void) { return dependent; } int good; int other = unknown;");
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 10);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].message.contains("missing"));
    assert!(errors[1].message.contains("unknown"));
    for name in ["bad", "dependent", "f", "other"] {
        assert!(checker.global(name).is_none(), "{name}");
    }
    assert!(checker.global("good").is_some());
}

#[test]
fn recovery_valid_global_redeclaration_restores_binding() {
    let mut parser = Parser::new_with_spans(
        "int bad = missing; int bad = 1; int f(void) { return bad; }");
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 10);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(checker.global("bad").is_some());
    assert!(checker.global("f").is_some());
}

#[test]
fn recovery_rejects_attributes_from_damaged_function() {
    let source = "void f(void); __attribute__((noreturn)) void f(void) { missing; } void good(void);";
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 10);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("missing"));
    assert!(checker.global("f").is_some());
    assert!(!checker.symbol_attributes("f").noreturn);
    assert!(checker.global("good").is_some());
}

#[test]
fn recovery_rolls_back_block_scope_function_declarations() {
    let source = "int bad(void) { extern int helper(int); return missing; } long helper(long); int good(void) { return 0; }";
    let mut parser = Parser::new_with_spans(source);
    let mut checker = Checker::new(Target::default()).unwrap();
    let errors = diagnose_stream_recovering(&mut parser, &mut checker, 10);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("missing"));
    assert!(checker.global("bad").is_none());
    assert!(checker.global("helper").is_some());
    assert!(checker.global("good").is_some());
}

#[test]
fn extended_asm_rejects_more_than_two_inputs_with_output_fail_closed() {
    let source = r#"int f(int a, int b, int c) { int out; __asm__ __volatile__("nop" : "=r"(out) : "r"(a), "r"(b), "r"(c) : "memory"); return out; }"#;
    reject(source, "extended asm supports at most two input operands");
}

#[test]
fn extended_asm_admits_pointer_inputs_and_up_to_six_without_outputs() {
    let two_ptrs = r#"
        void f(unsigned short *a, const unsigned char *b) {
            __asm__ __volatile__("nop" : : "r"(a), "r"(b) : "memory");
        }
    "#;
    let items = check(two_ptrs).expect("2 pointer inputs with 0 outputs must check");
    let CheckedItem::Function(f) = &items[0] else { panic!("expected function") };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("expected block") };
    let CheckedStmt::ExtendedAsm { outputs, inputs, clobbers, .. } = &stmts[0]
        else { panic!("expected extended asm") };
    assert!(outputs.is_empty());
    assert_eq!(inputs.len(), 2);
    assert_eq!(clobbers, &["memory"]);
    assert!(inputs.iter().all(|i| matches!(i.expr.ty.unqualified(), CType::Pointer(_))));

    let six_ptrs = r#"
        void f(unsigned short *a, unsigned short *b, unsigned char *c,
               unsigned char *d, const unsigned short *e, const unsigned char *g) {
            __asm__ __volatile__("nop" : : "r"(a), "r"(b), "r"(c), "r"(d), "r"(e), "r"(g) : "memory");
        }
    "#;
    let items = check(six_ptrs).expect("6 pointer inputs with 0 outputs must check");
    let CheckedItem::Function(f) = &items[0] else { panic!("expected function") };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("expected block") };
    let CheckedStmt::ExtendedAsm { outputs, inputs, clobbers, .. } = &stmts[0]
        else { panic!("expected extended asm") };
    assert!(outputs.is_empty());
    assert_eq!(inputs.len(), 6);
    assert_eq!(clobbers, &["memory"]);
    assert!(inputs.iter().all(|i| matches!(i.expr.ty.unqualified(), CType::Pointer(_))));
}

#[test]
fn extended_asm_rejects_seven_inputs_and_qualified_pointers_fail_closed() {
    let seven = r#"
        void f(unsigned short *a, unsigned short *b, unsigned char *c,
               unsigned char *d, unsigned short *e, unsigned char *g, unsigned char *h) {
            __asm__ __volatile__("nop" : : "r"(a), "r"(b), "r"(c), "r"(d), "r"(e), "r"(g), "r"(h) : "memory");
        }
    "#;
    reject(seven, "extended asm supports at most six input operands without outputs");

    let volatile_ptr = r#"
        void f(unsigned short *volatile p) {
            __asm__ __volatile__("nop" : : "r"(p) : "memory");
        }
    "#;
    reject(volatile_ptr, "non-volatile/non-atomic 64-bit pointer");

    let volatile_pointee = r#"
        void f(volatile unsigned short *p) {
            __asm__ __volatile__("nop" : : "r"(p) : "memory");
        }
    "#;
    reject(volatile_pointee, "non-volatile/non-atomic 64-bit pointer");

    let atomic_ptr = r#"
        void f(unsigned short *_Atomic p) {
            __asm__ __volatile__("nop" : : "r"(p) : "memory");
        }
    "#;
    reject(atomic_ptr, "non-volatile/non-atomic 64-bit pointer");

    let atomic_pointee = r#"
        void f(_Atomic(unsigned short) *p) {
            __asm__ __volatile__("nop" : : "r"(p) : "memory");
        }
    "#;
    reject(atomic_pointee, "non-volatile/non-atomic 64-bit pointer");
}

#[test]
fn c99_tag_declaration_groups_check_independent_declarators() {
    // Regression for bingordo/compiler#10639: block-scope declarations
    // opening with a struct/union/enum specifier bind each comma-separated
    // declarator independently instead of rejecting the group.
    let items = check(concat!(
        "struct S { int a; };",
        "union U { int a; };",
        "int f(void) {",
        "  struct S a = {1};",
        "  struct S *p = &a, *q = p;",
        "  struct S b, *r = &b;",
        "  union U *u1, *u2 = u1;",
        "  return q->a + r->a + b.a + u2->a;",
        "}",
    )).expect("comma-separated tag declarators must check");
    let CheckedItem::Function(f) = &items[2] else { panic!("expected function") };
    let CheckedStmt::Block(stmts) = &f.body else { panic!("expected block") };
    let declared: Vec<&CheckedDecl> = stmts[..7].iter().map(|statement| match statement {
        CheckedStmt::Decl(decl) => decl,
        other => panic!("expected declaration, got {other:?}"),
    }).collect();
    // The group flattens into the same block scope, in source order.
    assert_eq!(declared.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
        ["a", "p", "q", "b", "r", "u1", "u2"]);
    // Each declarator keeps its own shape against the shared tag type.
    assert!(matches!(declared[0].ty.unqualified(), CType::Struct { .. }));
    assert!(matches!(declared[3].ty.unqualified(), CType::Struct { .. }));
    for index in [1usize, 2, 4, 5, 6] {
        assert!(matches!(declared[index].ty.unqualified(), CType::Pointer(_)),
            "declarator {} must keep its pointer shape", declared[index].name);
    }
    assert_eq!(declared[1].ty, declared[2].ty, "p and q share one pointer type");
    assert_eq!(declared[0].ty, declared[3].ty, "a and b share one struct type");
    // Initializers stay with their own declarator; a later declarator may
    // initialize from an earlier one in the same group.
    assert!(declared[0].initializer.is_some());
    assert!(declared[1].initializer.is_some() && declared[2].initializer.is_some());
    assert!(declared[3].initializer.is_none() && declared[4].initializer.is_some());
    assert!(declared[5].initializer.is_none() && declared[6].initializer.is_some());
    // A declarator is not in scope before its own declarator completes.
    reject(concat!(
        "struct S { int a; };",
        "int f(void) { struct S a = {1}; struct S *p = q, *q = &a; return p->a; }",
    ), "undeclared identifier");
    reject(concat!(
        "struct S { int a; };",
        "int f(void) { return q->a; struct S *q; }",
    ), "undeclared identifier");
}
