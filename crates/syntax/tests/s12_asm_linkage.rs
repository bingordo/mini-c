use mini_c_syntax::{ast::Type, parser::Parser, stream::{ExternalItem, ItemSource}};

fn parse_decl(src: &str) -> mini_c_syntax::ast::Decl {
    let mut p = Parser::new(src);
    let Some(ExternalItem::Declaration(decl)) = p.next_item().unwrap()
    else { panic!("expected a declaration"); };
    assert!(p.next_item().unwrap().is_none());
    decl
}

#[test]
fn glibc_fscanf_alias_uses_concatenated_string_fragments() {
    let plain = parse_decl("extern int fscanf(void *stream, const char *fmt, ...);");
    assert!(matches!(plain.ty, Type::VariadicFunction { .. }));
    assert!(plain.asm_label.is_none());
    let d = parse_decl(concat!(
        "extern int fscanf(void *stream, const char *fmt, ...) ",
        "__asm__(\"\" \"__isoc23_fscanf\") __attribute__((__nonnull__(1)));"
    ));
    assert_eq!(d.name, "fscanf");
    assert_eq!(d.asm_label.as_deref(), Some("__isoc23_fscanf"));
    assert!(matches!(d.ty, Type::VariadicFunction { .. }));
    let d = parse_decl("extern int putsvia(const char *) __asm__(\"puts\");");
    assert_eq!(d.asm_label.as_deref(), Some("puts"));
}

#[test]
fn malformed_asm_labels_rejected_instead_of_ignored() {
    for source in [
        "extern int f(void) __asm__();",
        "extern int f(void) __asm__(\"\");",
        "extern int f(void) __asm__(42);",
        "extern int f(void) __asm__(\"puts\", \"extra\");",
        "extern int f(void) __asm__(\"puts\"",
        "extern int f(void) __asm__(\"bad\\0name\");",
        "extern int f(void) __asm__(puts);",
        "typedef int t __asm__(\"other\");",
        "int x __asm__(\"other\");",
        "static int x __asm__(\"other\");",
    ] {
        assert!(Parser::new(source).next_item().is_err(), "{source}");
    }
}

#[test]
fn extern_object_asm_label_is_preserved() {
    let d = parse_decl("extern int environ_alias __asm__(\"environ\");");
    assert_eq!(d.name, "environ_alias");
    assert_eq!(d.asm_label.as_deref(), Some("environ"));
    assert_eq!(d.storage, mini_c_syntax::ast::StorageClass::Extern);
}

#[test]
fn asm_label_on_function_definition_is_rejected_while_declaration_form_survives() {
    let error = Parser::new("int f(void) __asm__(\"renamed\") { return 7; }")
        .next_item().unwrap_err();
    assert!(error.message.contains("asm linker label"), "{error:?}");
    for source in [
        "extern int f(void) __asm__(\"renamed\") { return 7; }",
        "static int f(void) __asm__(\"renamed\") { return 7; }",
        "int f(void) __asm(\"renamed\") { return 7; }",
        "int f(void) asm(\"renamed\") { return 7; }",
        "int f() __asm__(\"renamed\") { return 7; }",
        "int f(a) __asm__(\"renamed\") int a; { return a; }",
    ] {
        assert!(Parser::new(source).next_item().is_err(),
            "asm label on definition must be rejected: {source}");
    }

    let mut parser = Parser::new(concat!(
        "extern int f(void) __asm__(\"renamed\"); ",
        "int f(void) { return 7; }"
    ));
    let Some(ExternalItem::Declaration(declaration)) = parser.next_item().unwrap()
    else { panic!("declaration expected"); };
    assert_eq!(declaration.name, "f");
    assert_eq!(declaration.asm_label.as_deref(), Some("renamed"));
    let Some(ExternalItem::Function(function)) = parser.next_item().unwrap()
    else { panic!("function expected"); };
    assert_eq!(function.name, "f");
    assert!(parser.next_item().unwrap().is_none());
}
