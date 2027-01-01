//! `sizeof` grouped and compound-literal operands include postfix expressions
//! and keep the full operand unevaluated.
use mini_c_cranelift::compile_source;
use std::{fs, process::Command};

#[test]
fn sizeof_grouped_and_compound_literal_postfix_executes() {
    let source = r#"
struct S { long a; char c; };
int a[4];
int main(void) {
    int side = 0;
    int indexed = sizeof (a)[side++];
    int member = sizeof (struct S){0}.c;
    int long_member = sizeof (struct S){0}.a;
    int element = sizeof (int[3]){1,2,3}[1];
    if (side != 0) return 10;
    if (indexed != 4) return 11;
    if (member != 1) return 12;
    if (long_member != 8) return 13;
    if (element != 4) return 14;
    return 0;
}
"#;
    let object = compile_source(source).expect("sizeof postfix operands compile");
    let dir = std::env::temp_dir().join(format!(
        "minic-sizeof-postfix-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "check"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let status = Command::new(dir.join("check")).status().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(status.success(), "sizeof postfix executable returned {status}");
}
