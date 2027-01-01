//! Native Cranelift remains LP64: a 4 GiB sizeof literal is valid there,
//! while extents beyond 64-bit size_t still reject before code emission.
use mini_c_cranelift::{compile_source, compile_source_diagnostic};
use std::{fs, process::Command};

#[test]
fn lp64_cranelift_keeps_four_gib_sizeof_literal() {
    let source = concat!(
        "unsigned long f(void) { return sizeof(int [1073741824]); }\n",
        "int main(void) { return f() != 4294967296UL; }\n"
    );
    let object = compile_source(source).expect("LP64 4 GiB sizeof must compile");
    assert!(object.starts_with(b"\x7fELF"));
    let dir = std::env::temp_dir().join(format!(
        "minic-wasm32-sizeof-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "check"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let status = Command::new(dir.join("check")).status().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(status.success(), "4 GiB sizeof executable returned {status}");
}

#[test]
fn lp64_cranelift_rejects_sizeof_overflow_before_lowering() {
    let error = compile_source_diagnostic(
        "unsigned long f(void) { return sizeof(int [4611686018427387904]); }"
    ).expect_err("extent above u64 must reject");
    assert!(error.to_string().contains("exceeds"), "{error}");
}
