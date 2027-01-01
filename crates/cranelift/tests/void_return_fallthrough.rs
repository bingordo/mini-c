//! Implicit void returns and C main fallthrough must terminate synthetic
//! goto/case exits without traps while preserving reachable return behavior.
use mini_c_cranelift::compile_source;
use std::{fs, process::Command};

fn run_native(source: &str, expected_exit: Option<i32>) {
    let object = compile_source(source).unwrap_or_else(|error| panic!("{source}: {error}"));
    assert_eq!(&object[..4], b"\x7fELF");
    let dir = std::env::temp_dir().join(format!(
        "minic-void-return-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "program"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let status = Command::new(dir.join("program")).status().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert_eq!(status.code(), expected_exit, "{source}");
}

#[test]
fn void_fallthrough_and_dead_goto_switch_paths_execute() {
    run_native(r#"
        static int total;
        static int sink;
        static void add(int x) { total += x; }
        void empty(void) {}
        void branch(int x) { if (x) add(x); }
        void loop_fall(int n) { while (n > 0) { n = n - 1; } }
        void complex_loop(int x) {
            int y = x;
            goto inside;
            while (x) {
                inside:
                if (x > 1) { y = y + x; } else { break; }
                x = x - 1;
            }
            sink = y;
        }
        void switch_fall(int x) {
            switch (x) {
            case 0: add(1); break;
            case 1: add(2); break;
            default: add(3);
            }
        }
        void dead_goto(void) { goto inside; if (0) { inside: return; } }
        void dead_switch(void) { goto inside; switch (0) { case 0: inside: return; } }
        void dead_loop(void) { goto inside; while (0) { inside: return; } }
        int main(void) {
            empty();
            branch(0);
            branch(4);
            loop_fall(3);
            complex_loop(3);
            switch_fall(0);
            switch_fall(1);
            dead_goto();
            dead_switch();
            dead_loop();
            return total != 7 || sink != 8;
        }
    "#, Some(0));
}

#[test]
fn main_implicit_return_and_dead_goto_switch_returns_execute() {
    run_native("int main(void) { int x = 3; if (x) { x += 2; } }", Some(0));
    run_native("int main(void) { goto inside; if (0) { inside: return 11; } }", Some(11));
    run_native("int main(void) { goto inside; switch (0) { case 0: inside: return 12; } }", Some(12));
    run_native("int main(void) { goto inside; while (0) { inside: return 13; } }", Some(13));
}
