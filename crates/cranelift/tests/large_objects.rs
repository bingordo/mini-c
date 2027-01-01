//! Large aggregates must lower through bounded helper calls, not unbounded
//! inline instruction expansion.
use mini_c_cranelift::compile_source;
use object::{Object, ObjectSymbol};

#[test]
fn large_aggregate_assignments_and_zero_initializers_emit_objects() {
    let bytes = compile_source(concat!(
        "struct Big { char data[1000]; }; ",
        "int main(void) { struct Big a; struct Big b = {0}; a = b; ",
        "  return a.data[0] + b.data[0]; }"
    )).unwrap();
    assert!(bytes.starts_with(b"\x7fELF"));
}

#[test]
fn local_string_zero_tail_object_code_growth_is_bounded() {
    let compile = |size: usize| {
        compile_source(&format!(
            "extern void use(char *); void f(void){{ char buf[{size}]=\"x\"; use(buf); }}"
        )).unwrap()
    };
    let small = compile(3);
    let boundary_256 = compile(256);
    let boundary_257 = compile(257);
    let large = compile(4096);
    for object in [&small, &boundary_256, &boundary_257, &large] {
        assert_eq!(&object[..4], b"\x7fELF");
    }
    // Padding after a short literal must not expand object code with the
    // declared array size; only the 256-byte inline zero path grows modestly.
    assert!(large.len() <= small.len() + 256,
        "small={} large={}", small.len(), large.len());
    assert!(boundary_256.len() <= small.len() + 512,
        "small={} boundary_256={}", small.len(), boundary_256.len());
    assert!(boundary_257.len() <= boundary_256.len() + 64,
        "boundary_256={} boundary_257={}", boundary_256.len(), boundary_257.len());
    let large_file = object::File::parse(large.as_slice()).unwrap();
    assert!(large_file.symbols().any(|symbol|
        symbol.name().ok() == Some("memset") && symbol.is_undefined()));
}

#[test]
fn zero_stride_array_abi_classification_is_bounded() {
    // The outer array has zero-sized elements, so the aggregate is tiny.
    let bytes = compile_source(concat!(
        "struct S { int a[18446744073709551615ULL][0]; int x; }; ",
        "long consume(struct S); ",
        "int main(void) { struct S s; return consume(s); }"
    )).unwrap();
    assert!(bytes.starts_with(b"\x7fELF"));
}
