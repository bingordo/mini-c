//! C and GNU keyword spellings are not identifiers, except contextual GNU
//! spellings that become keywords only in the GNU dialect.
use mini_c_syntax::{
    parser::{GnuExtensions, Parser},
    stream::ItemSource,
};

fn parse_ok(source: &str, mode: GnuExtensions) {
    let mut parser = Parser::new(source).with_gnu_extensions(mode);
    loop {
        let item = parser.next_item().unwrap_or_else(|error|
            panic!("rejected valid source {source:?}: {error:?}"));
        if item.is_none() { break; }
    }
}

fn parse_fails(source: &str, mode: GnuExtensions) -> bool {
    let mut parser = Parser::new(source).with_gnu_extensions(mode);
    loop {
        match parser.next_item() {
            Ok(Some(_)) => {}
            Ok(None) => return false,
            Err(_) => return true,
        }
    }
}

#[test]
fn c11_and_gnu_keywords_are_rejected_as_declarator_names() {
    let keywords = [
        "auto", "break", "case", "char", "const", "continue", "default", "do",
        "double", "else", "enum", "extern", "float", "for", "goto", "if",
        "inline", "int", "long", "register", "restrict", "return", "short",
        "signed", "sizeof", "static", "struct", "switch", "typedef", "union",
        "unsigned", "void", "volatile", "while", "_Alignas", "_Alignof",
        "_Atomic", "_Bool", "_Complex", "_Generic", "_Imaginary", "_Noreturn",
        "_Static_assert", "_Thread_local",
    ];
    for keyword in keywords {
        for mode in [GnuExtensions::Disabled, GnuExtensions::Enabled] {
            let source = format!("int {keyword};");
            assert!(parse_fails(&source, mode), "accepted keyword declarator: {source}");
        }
    }
    for keyword in [
        "__asm", "__asm__", "__typeof", "__typeof__", "__inline", "__inline__",
        "__restrict", "__restrict__", "__volatile__", "__const__", "__signed__",
        "__thread", "__attribute", "__attribute__", "__extension__",
        "__auto_type", "__builtin_va_list", "_Float128", "__int128",
        "__label__", "__bf16", "__float128",
    ] {
        for mode in [GnuExtensions::Disabled, GnuExtensions::Enabled] {
            let source = format!("int {keyword};");
            assert!(parse_fails(&source, mode), "accepted GNU keyword declarator: {source}");
        }
    }
}

#[test]
fn gnu_contextual_keywords_are_strict_mode_identifiers() {
    for source in [
        "int asm;",
        "int f(void) { int asm = 1; return asm; }",
        "int f(void) { int asm = 1; asm = 2; return asm; }",
        "int typeof;",
        "int f(void) { int typeof = 1; return typeof; }",
        "int f(void) { int typeof = 1; typeof = 2; return typeof; }",
        "struct S { int asm; int typeof; };",
        "typedef int asm; typedef int typeof;",
        "int f(void) { asm: goto asm; }",
        "int f(void) { typeof: goto typeof; }",
    ] {
        parse_ok(source, GnuExtensions::Disabled);
        assert!(parse_fails(source, GnuExtensions::Enabled),
            "GNU mode should reserve contextual keyword in {source:?}");
    }
    parse_ok("int f(void) { asm(\"nop\"); return 0; }", GnuExtensions::Enabled);
    assert!(parse_fails("int f(void) { asm(\"nop\"); return 0; }",
        GnuExtensions::Disabled));
    parse_ok("int f(void) { __extension__ asm(\"nop\"); return 0; }",
        GnuExtensions::Disabled);
}

#[test]
fn keywords_are_rejected_in_members_designators_tags_and_labels() {
    for source in [
        "struct S { int goto; };",
        "struct S { int sizeof; };",
        "struct S { int x; }; int f(void) { struct S s = {0}; return s.goto; }",
        "struct S { int x; }; int f(void) { struct S s = {0}; return s.sizeof; }",
        "struct S { int x; }; int f(void) { struct S s = {.goto = 1}; return s.x; }",
        "struct S { int x; }; int f(void) { struct S s = {.sizeof = 1}; return s.x; }",
        "struct goto { int x; };",
        "union sizeof { int x; };",
        "enum E { goto };",
        "enum E { sizeof };",
        "enum goto { A };",
        "int f(void) { goto goto; }",
        "int f(void) { goto sizeof; }",
        "int f(void) { goto: return 0; }",
        "int f(void) { sizeof: return 0; }",
        "int goto(void);",
        "int (*goto)(void);",
        "int f(int goto) { return 0; }",
        "int f(goto) int goto; { return 0; }",
        "int f(void) { int goto = 0; return goto; }",
    ] {
        assert!(parse_fails(source, GnuExtensions::Enabled), "accepted keyword position: {source}");
    }
}

#[test]
fn ordinary_identifiers_and_labels_remain_valid() {
    for source in [
        "int value; struct Entry { int member; }; int f(int x) { if (x) goto done; return value + sizeof(struct Entry); done: return 0; }",
        "typedef int T; int f(void) { goto T; T: return 1; }",
        "int token_goto; int sizeof_value; struct goto_member { int goto_field; };",
    ] {
        parse_ok(source, GnuExtensions::Enabled);
        parse_ok(source, GnuExtensions::Disabled);
    }
}
