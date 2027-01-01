//! Dead-entry lowering must preserve nested goto labels and nested switch
//! case ownership after subtree facts are planned once.
use mini_c_cranelift::compile_source;
use std::{fs, process::Command};

#[test]
fn nested_compound_goto_and_nested_switch_entries_execute() {
    let mut nested = String::from("L: return x + 41;");
    for _ in 0..16 {
        nested = format!("{{ {nested} }}");
    }
    let mut source = String::from("int deep_goto(int x) { goto L; ");
    source.push_str(&nested);
    source.push_str(" }\n");
    source.push_str(r#"
        int nested_switch(int x, int y) {
            switch (x) {
            case 0:
                switch (y) {
                case 1: return 3;
                case 2: return 5;
                default: return 7;
                }
            case 1: return 9;
            default: return 13;
            }
        }
        int goto_nested_switch(int x) {
            goto L;
            switch (x) {
            case 0:
                switch (x) { case 1: return 3; default: return 5; }
                L: return 21;
            default: return 23;
            }
        }
        int main(void) {
            if (deep_goto(1) != 42) return 1;
            if (deep_goto(0) != 41) return 2;
            if (nested_switch(0, 1) != 3) return 3;
            if (nested_switch(0, 2) != 5) return 4;
            if (nested_switch(0, 3) != 7) return 5;
            if (nested_switch(1, 2) != 9) return 6;
            if (nested_switch(2, 1) != 13) return 7;
            if (goto_nested_switch(0) != 21) return 8;
            if (goto_nested_switch(5) != 21) return 9;
            return 0;
        }
    "#);
    let object = compile_source(&source).expect("nested goto/switch emits ELF");
    assert_eq!(&object[..4], b"\x7fELF");
    let dir = std::env::temp_dir().join(format!(
        "minic-nested-goto-switch-{}-{}", std::process::id(),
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
    assert!(status.success(), "nested goto/switch program returned {status}");
}
