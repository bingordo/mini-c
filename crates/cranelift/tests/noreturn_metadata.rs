use mini_c_cranelift::compile_source;

#[test]
fn declaration_noreturn_does_not_require_elf_annotations() {
    let source = concat!(
        "extern _Noreturn void terminate(void);",
        "extern void terminate(void);",
        "extern void fatal(void) __attribute__((__noreturn__));",
        "void f(int n) { if (n) terminate(); else fatal(); }",
        "int unrelated(void) { return 42; }",
    );
    let object = compile_source(source).expect("declaration metadata is not an ELF attribute");
    assert!(object.starts_with(b"\x7fELF"));
}
