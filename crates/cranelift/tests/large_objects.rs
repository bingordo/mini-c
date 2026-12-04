//! Large aggregates must lower through bounded helper calls, not unbounded
//! inline instruction expansion.
use mini_c_cranelift::compile_source;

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
fn zero_stride_array_abi_classification_is_bounded() {
    // The outer array has zero-sized elements, so the aggregate is tiny.
    let bytes = compile_source(concat!(
        "struct S { int a[18446744073709551615ULL][0]; int x; }; ",
        "long consume(struct S); ",
        "int main(void) { struct S s; return consume(s); }"
    )).unwrap();
    assert!(bytes.starts_with(b"\x7fELF"));
}
