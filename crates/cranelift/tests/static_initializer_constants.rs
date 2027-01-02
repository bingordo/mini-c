//! Static initializer constants must match GCC's C11 constant-expression
//! boundaries and emit the same numeric values at runtime.
use mini_c_cranelift::compile_source;
use std::{fs, path::PathBuf, process::Command};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "minic-static-initializer-{label}-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn static_initializer_constants_match_gcc_and_execute() {
    let cases = [
        ("extern double runtime(void); double bad = runtime();\n", false),
        ("struct S { int x; }; extern struct S get(void); struct S also_bad = get();\n", false),
        ("struct S { double x; }; extern double runtime(void); static struct S bad = { runtime() };\n", false),
        ("static int ok = 1.75; int main(void) { return ok; }\n", true),
        ("static int ok = 1.75 + 0.25; int main(void) { return ok; }\n", true),
        ("static int ok = (int)(1.5f + 0.5f); int main(void) { return ok; }\n", true),
        ("struct S { int x; }; static struct S s = { 1.75 }; int main(void) { return s.x; }\n", true),
        ("struct S { int x; }; extern struct S get(void); int main(void) { struct S local = get(); return local.x; }\n", true),
    ];
    let dir = temp_dir("oracle");
    let cc_available = Command::new("cc").arg("--version").output().is_ok();
    for (index, (source, accepted)) in cases.iter().enumerate() {
        let native_accepted = compile_source(source).is_ok();
        assert_eq!(native_accepted, *accepted, "native case {index}: {source}");
        if cc_available {
            let file = dir.join(format!("case{index}.c"));
            fs::write(&file, source).unwrap();
            let gcc = Command::new("cc")
                .args(["-std=c11", "-pedantic-errors", "-fsyntax-only"])
                .arg(&file)
                .output().unwrap();
            assert_eq!(gcc.status.success(), *accepted,
                "GCC oracle case {index}: {source}\n{}",
                String::from_utf8_lossy(&gcc.stderr));
        }
    }
    fs::remove_dir_all(&dir).unwrap();

    let source = r#"
struct S { int x; double y; };
static int ok = 1.75;
static int ok_expr = 1.75 + 0.25;
static int ok_cast = (int)(1.5f + 0.5f);
static double widened = 1 + 2;
static double half = 1.0 / 2.0;
static _Bool flag = 0.5;
static struct S record = { 1.75, 2 };
int main(void) {
    return ok != 1 || ok_expr != 2 || ok_cast != 2 || widened != 3.0
        || half != 0.5 || flag != 1 || record.x != 1 || record.y != 2.0;
}
"#;
    let object = compile_source(source).expect("static conversion fixture compiles");
    let dir = temp_dir("run");
    let source_path = dir.join("fixture.c");
    fs::write(&source_path, source).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "native"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("native")).output().unwrap();
    assert!(run.status.success(),
        "native static initializer fixture failed: {:?}",
        run.status);

    let gcc_exe = dir.join("gcc_oracle");
    let gcc = Command::new("cc")
        .args(["-std=c11", "-pedantic-errors"])
        .arg(&source_path).arg("-o").arg(&gcc_exe)
        .output().unwrap();
    assert!(gcc.status.success(), "GCC executable oracle: {}",
        String::from_utf8_lossy(&gcc.stderr));
    let gcc_run = Command::new(&gcc_exe).output().unwrap();
    assert!(gcc_run.status.success(), "GCC executable oracle exited {:?}", gcc_run.status);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn escapes_many_sites_and_signed_char_bytes_match_gcc_runtime() {
    let escaped = "\\n".repeat(1024);
    let source = format!(concat!(
        "char many[] = \"{}\";\n",
        "int main(void) {{\n",
        "  char c = '\\377';\n",
        "  unsigned char u = '\\377';\n",
        "  char s[] = \"\\377\\0\\x000000000000000041\\101\\0\\08\";\n",
        "  unsigned char bytes[] = \"\\377\\0\\x000000000000000001\\101\";\n",
        "  if (c != -1) return 1;\n",
        "  if (u != 255) return 2;\n",
        "  if (s[0] != -1) return 3;\n",
        "  if (s[1] != 0 || s[2] != 65 || s[3] != 65 || s[4] != 0\n",
        "      || s[5] != 0 || s[6] != '8' || s[7] != 0) return 4;\n",
        "  if (bytes[0] != 255 || bytes[1] != 0 || bytes[2] != 1\n",
        "      || bytes[3] != 65 || bytes[4] != 0) return 5;\n",
        "  if (('\\x000041' != 65) || ('\\101' != 65) || ('\\0' != 0)) return 6;\n",
        "  if (sizeof(many) != 1025 || many[0] != 10 || many[1023] != 10\n",
        "      || many[1024] != 0) return 7;\n",
        "  return 0;\n",
        "}}\n",
    ), escaped);
    let object = compile_source(&source).expect("escape fixture compiles");
    let dir = temp_dir("escapes-run");
    let source_path = dir.join("fixture.c");
    fs::write(&source_path, &source).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "native"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("native")).output().unwrap();
    assert!(run.status.success(), "native escape fixture exited {:?}", run.status);

    let gcc_exe = dir.join("gcc_oracle");
    let gcc = Command::new("cc")
        .args(["-std=c11", "-pedantic-errors"])
        .arg(&source_path).arg("-o").arg(&gcc_exe)
        .output().unwrap();
    assert!(gcc.status.success(), "GCC oracle: {}",
        String::from_utf8_lossy(&gcc.stderr));
    let gcc_run = Command::new(&gcc_exe).output().unwrap();
    assert!(gcc_run.status.success(), "GCC oracle exited {:?}", gcc_run.status);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn dense_nested_and_repeated_initializers_execute_with_final_values() {
    let mut dense = String::new();
    for i in 0..4096 {
        if i > 0 { dense.push(','); }
        dense.push_str(&(i % 257).to_string());
    }
    let mut matrix = String::new();
    for i in 0..16 * 16 {
        if i > 0 { matrix.push(','); }
        matrix.push_str(&(i * 3 % 251).to_string());
    }
    let source = format!(concat!(
        "int dense[4096] = {{ {} }};\n",
        "int matrix[16][16] = {{ {} }};\n",
        "int repeated[64] = {{ [0]=1, [1]=2, [63]=3, [0]=4, [31]=5, [63]=6, [0]=7 }};\n",
        "struct P {{ int x; int y; }};\n",
        "union U {{ int a; int b; struct P p; }};\n",
        "union U u = {{ .a=5, .b=9, .p.x=11, .a=12 }};\n",
        "struct S {{ struct P p[2]; int tail; }};\n",
        "struct S s = {{ .p[0].x=1, .p[1].y=2, .p[0].x=3, .tail=4 }};\n",
        "int main(void) {{\n",
        "  for (int i=0;i<4096;i++) if (dense[i] != i % 257) return 1;\n",
        "  for (int r=0;r<16;r++) for (int c=0;c<16;c++)\n",
        "    if (matrix[r][c] != ((r * 16 + c) * 3) % 251) return 2;\n",
        "  if (repeated[0] != 7 || repeated[1] != 2 || repeated[2] != 0\n",
        "      || repeated[31] != 5 || repeated[63] != 6) return 3;\n",
        "  if (u.a != 12) return 4;\n",
        "  if (s.p[0].x != 3 || s.p[0].y != 0 || s.p[1].y != 2 || s.tail != 4) return 5;\n",
        "  return 0;\n",
        "}}\n"
    ), dense, matrix);
    let object = compile_source(&source).expect("dense initializer fixture compiles");
    let dir = temp_dir("dense-run");
    let source_path = dir.join("fixture.c");
    fs::write(&source_path, &source).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "native"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("native")).output().unwrap();
    assert!(run.status.success(), "native dense initializer fixture exited {:?}", run.status);
    let gcc_exe = dir.join("gcc_oracle");
    let gcc = Command::new("cc")
        .args(["-std=c11", "-pedantic-errors"])
        .arg(&source_path).arg("-o").arg(&gcc_exe)
        .output().unwrap();
    assert!(gcc.status.success(), "GCC oracle: {}",
        String::from_utf8_lossy(&gcc.stderr));
    let gcc_run = Command::new(&gcc_exe).output().unwrap();
    assert!(gcc_run.status.success(), "GCC oracle exited {:?}", gcc_run.status);
    fs::remove_dir_all(&dir).unwrap();
}
