//! va_list values passed to ordinary helpers must lower under the x86-64 SysV
//! ABI (GP/SSE registers and overflow stack) and match GCC/Clang references.
use mini_c_cranelift::compile_source;
use std::{fs, path::PathBuf, process::Command};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "minic-va-list-{label}-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn compiler_available(name: &str) -> bool {
    Command::new(name).arg("--version").output().is_ok()
}

fn compile_and_run(label: &str, object: &[u8], extra: &[&std::path::Path]) {
    let dir = temp_dir(label);
    fs::write(dir.join("native.o"), object).unwrap();
    let output = dir.join("native");
    let mut link = Command::new("cc");
    link.current_dir(&dir).arg("native.o");
    for file in extra { link.arg(file); }
    let link = link.arg("-o").arg(&output).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(&output).output().unwrap();
    assert!(run.status.success(), "{label} exited {:?}", run.status);
    fs::remove_dir_all(&dir).unwrap();
}

fn compile_source_file(name: &str, source: &str) -> PathBuf {
    let dir = temp_dir(name);
    let path = dir.join(format!("{name}.c"));
    fs::write(&path, source).unwrap();
    path
}

#[test]
fn va_list_helpers_and_variadic_calls_match_gcc_and_clang() {
    let source = r#"
typedef __builtin_va_list va_list;
struct M { double x; long y; };
struct B { long x[3]; };
struct F { float a; float b; };
static int first(__builtin_va_list ap) { return __builtin_va_arg(ap, int); }
static double first_double(va_list ap) { return __builtin_va_arg(ap, double); }
static int sum_two(va_list ap) {
    return __builtin_va_arg(ap, int) + __builtin_va_arg(ap, int);
}
static int via_ptr(__builtin_va_list *ap) { return __builtin_va_arg(*ap, int); }
static int call_first(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int result = first(ap);
    __builtin_va_end(ap);
    return result;
}
static double call_first_double(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    double result = first_double(ap);
    __builtin_va_end(ap);
    return result;
}
static int call_sum_two(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int result = sum_two(ap);
    __builtin_va_end(ap);
    return result;
}
static int call_via_ptr(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int result = via_ptr(&ap);
    __builtin_va_end(ap);
    return result;
}
static int mixed(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int a = __builtin_va_arg(ap, int);
    double d = __builtin_va_arg(ap, double);
    int b = __builtin_va_arg(ap, int);
    __builtin_va_end(ap);
    return a == 11 && d == 2.5 && b == 33;
}
static int stack_gp(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int sum = n;
    for (int i = 0; i < 7; i++) sum += __builtin_va_arg(ap, int);
    __builtin_va_end(ap);
    return sum == 1 + 10 + 20 + 30 + 40 + 50 + 60 + 70;
}
static int stack_fp(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    double sum = n;
    for (int i = 0; i < 10; i++) sum += __builtin_va_arg(ap, double);
    __builtin_va_end(ap);
    return sum == 1 + 2.0 + 3.0 + 4.0 + 5.0 + 6.0 + 7.0 + 8.0 + 9.0 + 10.0 + 11.0;
}
static int copy_test(int n, ...) {
    va_list ap, copy;
    __builtin_va_start(ap, n);
    __builtin_va_copy(copy, ap);
    int a = __builtin_va_arg(ap, int);
    int b = __builtin_va_arg(copy, int);
    int c = __builtin_va_arg(copy, int);
    __builtin_va_end(ap);
    __builtin_va_end(copy);
    return a == 7 && b == 7 && c == 9;
}
static double fixed_fp(double base, ...) {
    va_list ap;
    __builtin_va_start(ap, base);
    int i = __builtin_va_arg(ap, int);
    double d = __builtin_va_arg(ap, double);
    __builtin_va_end(ap);
    return base + i + d;
}
static int mixed_aggregate(va_list ap) {
    struct M m = __builtin_va_arg(ap, struct M);
    double d = __builtin_va_arg(ap, double);
    return m.x == 1.5 && m.y == 42 && d == 2.25;
}
static int call_mixed_aggregate(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int result = mixed_aggregate(ap);
    __builtin_va_end(ap);
    return result;
}
static int stack_aggregate_helper(va_list ap) {
    int i1 = __builtin_va_arg(ap, int);
    int i2 = __builtin_va_arg(ap, int);
    struct B b = __builtin_va_arg(ap, struct B);
    int tail = __builtin_va_arg(ap, int);
    return i1 == 7 && i2 == 8 && b.x[0] == 11 && b.x[1] == 22 && b.x[2] == 33 && tail == 99;
}
static int call_stack_aggregate(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int result = stack_aggregate_helper(ap);
    __builtin_va_end(ap);
    return result;
}
static int float_pair(va_list ap) {
    struct F f = __builtin_va_arg(ap, struct F);
    return f.a == 1.25f && f.b == 2.5f;
}
static int call_float_pair(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int result = float_pair(ap);
    __builtin_va_end(ap);
    return result;
}
static int gp_exhaust_helper(va_list ap) {
    int sum = 0;
    for (int i = 0; i < 5; i++) sum += __builtin_va_arg(ap, int);
    struct M m = __builtin_va_arg(ap, struct M);
    double d = __builtin_va_arg(ap, double);
    return sum == 15 && m.x == 1.5 && m.y == 42 && d == 2.25;
}
static int call_gp_exhaust(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int result = gp_exhaust_helper(ap);
    __builtin_va_end(ap);
    return result;
}
static int sse_exhaust_helper(va_list ap) {
    double sum = 0;
    for (int i = 0; i < 8; i++) sum += __builtin_va_arg(ap, double);
    struct F f = __builtin_va_arg(ap, struct F);
    double d = __builtin_va_arg(ap, double);
    return sum == 36.0 && f.a == 1.25f && f.b == 2.5f && d == 9.5;
}
static int call_sse_exhaust(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int result = sse_exhaust_helper(ap);
    __builtin_va_end(ap);
    return result;
}
int main(void) {
    if (call_first(1, 37) != 37) return 1;
    if (call_first_double(0, 2.5) != 2.5) return 2;
    if (call_sum_two(0, 5, 6) != 11) return 3;
    if (call_via_ptr(0, 42) != 42) return 4;
    if (!mixed(99, 11, 2.5, 33)) return 5;
    if (!stack_gp(1, 10, 20, 30, 40, 50, 60, 70)) return 6;
    if (!stack_fp(1, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0)) return 7;
    if (!copy_test(0, 7, 9)) return 8;
    if (fixed_fp(1.5, 2, 3.5) != 7.0) return 9;
    struct M m = {1.5, 42};
    if (!call_mixed_aggregate(0, m, 2.25)) return 10;
    struct B b = {{11, 22, 33}};
    if (!call_stack_aggregate(0, 7, 8, b, 99)) return 11;
    if (!call_float_pair(0, (struct F){1.25f, 2.5f})) return 12;
    if (!call_gp_exhaust(0, 1, 2, 3, 4, 5, m, 2.25)) return 13;
    if (!call_sse_exhaust(0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0,
        (struct F){1.25f, 2.5f}, 9.5)) return 14;
    return 0;
}
"#;
    let object = compile_source(source).expect("Mini-C va_list fixture compiles");
    compile_and_run("native", &object, &[]);

    let gcc = compile_source_file("gcc-oracle", source);
    let gcc_output = gcc.with_file_name("gcc-oracle");
    let gcc_compile = Command::new("cc")
        .args(["-std=gnu11", "-Wall", "-Werror"])
        .arg(&gcc).arg("-o").arg(&gcc_output)
        .output().unwrap();
    assert!(gcc_compile.status.success(), "GCC oracle rejected fixture: {}",
        String::from_utf8_lossy(&gcc_compile.stderr));
    assert!(Command::new(&gcc_output).status().unwrap().success(), "GCC oracle runtime failed");
    if compiler_available("clang") {
        let clang_output = gcc.with_file_name("clang-oracle");
        let clang_compile = Command::new("clang")
            .args(["-std=gnu11", "-Wall", "-Werror", "-Wno-gcc-install-dir-libstdcxx"])
            .arg(&gcc).arg("-o").arg(&clang_output)
            .output().unwrap();
        assert!(clang_compile.status.success(), "Clang oracle rejected fixture: {}",
            String::from_utf8_lossy(&clang_compile.stderr));
        assert!(Command::new(&clang_output).status().unwrap().success(),
            "Clang oracle runtime failed");
    }
    if let Some(parent) = gcc.parent() { let _ = fs::remove_dir_all(parent); }
}

#[test]
fn va_list_helper_context_acceptance_matches_gcc_and_clang() {
    let cases = [
        (concat!(
            "typedef __builtin_va_list va_list; ",
            "static int first(__builtin_va_list ap) { return __builtin_va_arg(ap, int); }"),
         true),
        (concat!(
            "typedef __builtin_va_list va_list; ",
            "static void copy(va_list dest, va_list src) { va_list tmp; ",
            "__builtin_va_copy(tmp, src); __builtin_va_end(tmp); }"),
         true),
        (concat!(
            "typedef __builtin_va_list va_list; ",
            "int f(int x) { va_list ap; __builtin_va_start(ap, x); return 0; }"),
         false),
        (concat!(
            "typedef __builtin_va_list va_list; ",
            "int f(int x) { int y = 0; return __builtin_va_arg(y, int); }"),
         false),
    ];
    for (index, (source, expected)) in cases.iter().enumerate() {
        assert_eq!(compile_source(source).is_ok(), *expected,
            "Mini-C case {index}: {source}");
        let file = compile_source_file(&format!("oracle-case-{index}"), source);
        let object = file.with_extension("o");
        if compiler_available("cc") {
            let gcc = Command::new("cc")
                .args(["-std=gnu11", "-c"])
                .arg(&file).arg("-o").arg(&object).output().unwrap();
            assert_eq!(gcc.status.success(), *expected, "GCC case {index}: {}",
                String::from_utf8_lossy(&gcc.stderr));
        }
        if compiler_available("clang") {
            let clang = Command::new("clang")
                .args(["-std=gnu11", "-c"])
                .arg(&file).arg("-o").arg(&object).output().unwrap();
            assert_eq!(clang.status.success(), *expected, "Clang case {index}: {}",
                String::from_utf8_lossy(&clang.stderr));
        }
        if let Some(parent) = file.parent() { let _ = fs::remove_dir_all(parent); }
    }
}

#[test]
fn va_list_cross_object_gcc_and_minic_helpers_agree() {
    let helper_source = r#"
typedef __builtin_va_list va_list;
int minic_int(va_list ap) { return __builtin_va_arg(ap, int); }
double minic_double(va_list ap) { return __builtin_va_arg(ap, double); }
"#;
    let helper_object = compile_source(helper_source).expect("Mini-C helper object");
    let helper_path = compile_source_file("minic-helper", helper_source);
    let caller_source = r#"
typedef __builtin_va_list va_list;
int minic_int(va_list);
double minic_double(va_list);
int call(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int a = minic_int(ap);
    double d = minic_double(ap);
    int b = minic_int(ap);
    __builtin_va_end(ap);
    return a == 11 && d == 2.5 && b == 33;
}
int main(void) { return call(1, 11, 2.5, 33) ? 0 : 1; }
"#;
    let caller_path = compile_source_file("gcc-caller", caller_source);
    let caller_exe = caller_path.with_file_name("gcc-caller");
    let minic_helper_object = helper_path.with_file_name("minic-helper.o");
    fs::write(&minic_helper_object, &helper_object).unwrap();
    let compile_caller = Command::new("cc")
        .args(["-std=gnu11", "-Wall", "-Werror"])
        .arg(&caller_path).arg(&minic_helper_object)
        .arg("-o").arg(&caller_exe).output().unwrap();
    assert!(compile_caller.status.success(), "{}", String::from_utf8_lossy(&compile_caller.stderr));
    assert!(Command::new(&caller_exe).status().unwrap().success(),
        "GCC caller + Mini-C va_arg helper failed");
    fs::remove_dir_all(helper_path.parent().unwrap()).unwrap();
    fs::remove_dir_all(caller_path.parent().unwrap()).unwrap();

    let gcc_helper_source = r#"
typedef __builtin_va_list va_list;
int gcc_int(va_list ap) { return __builtin_va_arg(ap, int); }
double gcc_double(va_list ap) { return __builtin_va_arg(ap, double); }
"#;
    let gcc_helper_path = compile_source_file("gcc-helper", gcc_helper_source);
    let gcc_helper_obj = gcc_helper_path.with_file_name("gcc-helper.o");
    let compile_helper = Command::new("cc")
        .args(["-std=gnu11", "-Wall", "-Werror", "-c"])
        .arg(&gcc_helper_path).arg("-o").arg(&gcc_helper_obj)
        .output().unwrap();
    assert!(compile_helper.status.success(), "{}", String::from_utf8_lossy(&compile_helper.stderr));
    let minic_caller_source = r#"
typedef __builtin_va_list va_list;
int gcc_int(va_list);
double gcc_double(va_list);
int call(int n, ...) {
    va_list ap;
    __builtin_va_start(ap, n);
    int a = gcc_int(ap);
    double d = gcc_double(ap);
    int b = gcc_int(ap);
    __builtin_va_end(ap);
    return a == 11 && d == 2.5 && b == 33;
}
int main(void) { return call(1, 11, 2.5, 33) ? 0 : 1; }
"#;
    let caller_object = compile_source(minic_caller_source).expect("Mini-C variadic caller");
    compile_and_run("minic-caller-gcc-helper", &caller_object, &[&gcc_helper_obj]);
    fs::remove_dir_all(gcc_helper_path.parent().unwrap()).unwrap();
}
