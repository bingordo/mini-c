//! For-initializer declarations follow ordinary declaration grammar while
//! keeping every loop variable in one for-scope.
use mini_c_cranelift::compile_source;
use std::{fs, process::Command};

#[test]
fn for_initializer_declarations_execute_with_shared_scope() {
    let source = r#"
typedef int T;
int main(void) {
    int sum = 0;
    for (short i = 0; i < 3; ++i) sum += i;
    for (double x = 1.0; x > 0.0; x -= 0.25) sum += 1;
    for (float y = 0.0f; y < 1.0f; y += 0.5f) sum += 1;
    for (int i = 0, j = 3; i < j; ++i, --j) sum += i * 10 + j;
    int data[3] = {4, 5, 6};
    for (T *p = data, *q = data + 3; p < q; ++p) sum += *p;
    int outer = 70;
    for (int outer = 0, k = outer + 2; outer < k; ++outer) sum += 100;
    int old_i = 9;
    for (int old_i = 0, next = old_i + 3; old_i < next; ++old_i) sum += 1;
    for (register int r = 0, s = 2; r < s; ++r) sum += 1;
    if (outer != 70) return 10;
    if (old_i != 9) return 11;
    return sum == 244 ? 0 : 12;
}
"#;
    let object = compile_source(source).expect("for initializer declarations compile");
    let dir = std::env::temp_dir().join(format!(
        "minic-for-init-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "check"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let status = Command::new(dir.join("check")).status().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(status.success(), "for initializer executable returned {status}");
}

#[test]
fn invalid_for_initializer_declarations_reject_before_elf() {
    for source in [
        "int f(void){ for (static int i=0; i<2; ++i) {} return 0; }",
        "int f(void){ for (extern int i; i<2; ++i) {} return 0; }",
        "int f(void){ for (typedef int T; ; ) {} return 0; }",
        "int f(void){ for (struct New *p=0; ; ) {} return 0; }",
        "int f(void){ for (struct Tag; ; ) {} return 0; }",
        "int f(void){ for (int f(void); ; ) {} return 0; }",
    ] {
        assert!(compile_source(source).is_err(), "invalid for initializer admitted: {source}");
    }
}
