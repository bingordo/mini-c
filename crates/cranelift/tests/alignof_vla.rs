//! GNU `_Alignof` queries over VLA typedefs and type-names return a known
//! constant alignment and never evaluate a side-effecting array bound.
use mini_c_cranelift::compile_source;
use std::{fs, process::Command};

#[test]
fn vla_alignof_typedefs_and_type_names_execute_without_bound_side_effects() {
    let source = r#"
int gn;
int global_align = _Alignof(int[gn++]);
int side;
int bump(void) { side++; return 3; }
int f(int n) {
    typedef int Row[n];
    _Static_assert(_Alignof(Row) == _Alignof(int), "alignment");
    int a = _Alignof(int[n++]);
    int b = _Alignof(int[bump()]);
    int c = _Alignof(int (*)[bump()]);
    int d = _Alignof(int[3][n]);
    int e = _Alignof(int[n][3]);
    int g = _Alignof(Row);
    return a == 4 && b == 4 && c == (int)sizeof(void *)
        && d == 4 && e == 4 && g == 4 && n == 7 && side == 0;
}
int main(void) {
    if (global_align != 4 || gn != 0) return 1;
    if (!f(7)) return 2;
    if (f(6)) return 3;
    if (side != 0) return 4;
    return 0;
}
"#;
    let object = compile_source(source).expect("VLA alignof queries compile");
    let dir = std::env::temp_dir().join(format!(
        "minic-alignof-vla-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "check"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let status = Command::new(dir.join("check")).status().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(status.success(), "VLA alignof executable returned {status}");
}
