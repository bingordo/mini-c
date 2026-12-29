//! Regression coverage for bingordo/compiler#10643: explicit casts to
//! pointer-to-function types in type-names, as used by the LLVM Shootout
//! objinst.c/methcall.c benchmarks:
//!   this->activate = (Toggle *(*)(Toggle *))nth_toggle_activate;
//! Function type-names must resolve through the same result/parameter
//! constraints as ordinary declarators while keeping type-name tag lookup
//! read-only.
use mini_c_sema::{CheckedItem, Checker, Target};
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

#[test]
fn compatible_pointer_to_function_cast_and_indirect_call() {
    check(concat!(
        "struct Toggle { int value; };",
        "typedef struct Toggle Toggle;",
        "Toggle *nth_toggle_activate(Toggle *t) { return t; }",
        "int f(Toggle *t) {",
        "  Toggle *(*fp)(Toggle *) = (Toggle *(*)(Toggle *))nth_toggle_activate;",
        "  return fp(t) != 0;",
        "}"
    ))
    .unwrap();
}

#[test]
fn explicit_incompatible_function_pointer_cast_is_accepted() {
    // LLVM Shootout objinst.c: the cast converts an NthToggle* function to a
    // Toggle*(*)(Toggle *) member type. The explicit cast is legal even
    // though the function types are incompatible; the store type-checks
    // against the member's declared type.
    check(concat!(
        "struct Toggle { int value; struct Toggle *(*activate)(struct Toggle *); };",
        "typedef struct Toggle Toggle;",
        "typedef struct NthToggle { Toggle base; int count; } NthToggle;",
        "NthToggle *nth_toggle_activate(NthToggle *t) { return t; }",
        "NthToggle *init_NthToggle(NthToggle *t) {",
        "  t->base.activate = (Toggle *(*)(Toggle *))nth_toggle_activate;",
        "  return t;",
        "}",
        "int g(NthToggle *t) { return t->base.activate(&t->base) != 0; }"
    ))
    .unwrap();
}

#[test]
fn implicit_incompatible_function_pointer_assignment_is_still_rejected() {
    // The explicit cast is what makes the Shootout store legal; the same
    // conversion without a cast must remain a constraint violation.
    let error = check(concat!(
        "struct Toggle { int value; struct Toggle *(*activate)(struct Toggle *); };",
        "typedef struct Toggle Toggle;",
        "typedef struct NthToggle { Toggle base; int count; } NthToggle;",
        "NthToggle *nth_toggle_activate(NthToggle *t) { return t; }",
        "void f(NthToggle *t) { t->base.activate = nth_toggle_activate; }"
    ))
    .unwrap_err();
    assert!(!error.contains("unsupported type-name"), "{error}");
}

#[test]
fn nested_return_and_parameter_declarators_in_cast_type_names() {
    check(concat!(
        "int inner(int x) { return x; }",
        "int (*factory(int (*cb)(int)))(int) { return cb; }",
        "int f(int x) {",
        "  int (*(*fp)(int (*)(int)))(int) =",
        "      (int (*(*)(int (*)(int)))(int))factory;",
        "  int (*g)(int) = fp(inner);",
        "  return g(x);",
        "}"
    ))
    .unwrap();
}

#[test]
fn unprototyped_and_variadic_function_pointer_casts() {
    check(concat!(
        "int puts(const char *s);",
        "int f(void) {",
        "  int (*p)(const char *) = (int (*)(const char *))puts;",
        "  int (*q)() = (int (*)())puts;",
        "  int (*v)(const char *, ...) = (int (*)(const char *, ...))puts;",
        "  return p(\"x\") + q(\"y\") + v(\"z\");",
        "}"
    ))
    .unwrap();
}

#[test]
fn sizeof_pointer_to_function_matches_typedef() {
    // bingordo/mini-c#502: sizeof(int (*)(int)) must equal the sizeof the
    // same pointer spelled through a typedef.
    check(concat!(
        "typedef int (*Callback)(int);",
        "int f(int);",
        "int sizes(void) { return sizeof(int (*)(int)) == sizeof(Callback); }"
    ))
    .unwrap();
}

#[test]
fn cast_then_immediate_indirect_call() {
    // bingordo/mini-c#502: ((int (*)(int))f)(3) casts and calls at once.
    check(concat!(
        "int f(int x) { return x; }",
        "int g(void) { return ((int (*)(int))f)(3); }"
    ))
    .unwrap();
    // Fixed and variadic signatures both resolve in sizeof and casts.
    check(concat!(
        "int printf(const char *, ...);",
        "int h(void) {",
        "  return sizeof(int (*)(const char *, ...)) == sizeof(&printf)",
        "      ? ((int (*)(const char *, ...))printf)(\"x\") : 0;",
        "}"
    ))
    .unwrap();
}

#[test]
fn function_type_name_constraints_are_preserved() {
    // sizeof on a bare function type remains a constraint violation, now
    // reported as an object-size error rather than an unknown type-name.
    let error = check("int n = sizeof(int (void));").unwrap_err();
    assert!(!error.contains("unsupported type-name"), "{error}");
    // A void parameter list is still rejected inside a cast type-name.
    let error = check("int f(void) { return (int (*)(void, int))0; }").unwrap_err();
    assert!(!error.contains("unsupported type-name"), "{error}");
}
