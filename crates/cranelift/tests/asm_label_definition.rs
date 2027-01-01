//! GNU asm-labelled function definitions must define the linker symbol that
//! calls already reference, including after a caller materialized the import.
use mini_c_cranelift::compile_source;
use object::{Object, ObjectSection, ObjectSymbol};
use std::{fs, process::Command};

fn check_asm_labelled_definition(source: &str, label: &str, value: i32) {
    let object = compile_source(source).unwrap_or_else(|error| panic!("{source}: {error}"));
    let elf = object::File::parse(object.as_slice()).expect("valid ELF object");
    let symbols = elf.symbols().collect::<Vec<_>>();
    let symbol = symbols.iter().find(|symbol| symbol.name().ok() == Some(label))
        .unwrap_or_else(|| panic!("definition must emit the asm linker label '{label}'"));
    assert!(!symbol.is_undefined(), "asm linker label '{label}' must be defined");
    assert!(symbol.is_global(), "asm linker label '{label}' must be externally visible");
    assert!(!symbols.iter().any(|symbol| symbol.name().ok() == Some("f")),
        "source identifier 'f' must not be emitted as an ELF symbol");
    assert!(elf.sections().flat_map(|section| section.relocations()).any(|(_, relocation)| {
        match relocation.target() {
            object::RelocationTarget::Symbol(index) =>
                elf.symbol_by_index(index).ok().and_then(|symbol| symbol.name().ok())
                    == Some(label),
            _ => false,
        }
    }), "call must relocate to the asm linker label '{label}'");

    let dir = std::env::temp_dir().join(format!(
        "minic-asm-label-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    fs::write(dir.join("oracle.c"), format!(
        "extern int {label}(void);\nextern int g(void);\nint main(void) {{ return {label}() != {value} || g() != {value}; }}\n"
    )).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["oracle.c", "native.o", "-o", "oracle"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("oracle")).output().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
}

#[test]
fn asm_labelled_definition_without_intervening_caller_keeps_symbol_identity() {
    check_asm_labelled_definition(concat!(
        "extern int f(void) __asm__(\"actual\");\n",
        "int f(void) { return 17; }\n",
        "int g(void) { return f(); }\n"
    ), "actual", 17);
}

#[test]
fn asm_labelled_definition_after_materialized_call_keeps_symbol_identity() {
    check_asm_labelled_definition(concat!(
        "extern int f(void) __asm__(\"actual\");\n",
        "int g(void) { return f(); }\n",
        "int f(void) { return 17; }\n"
    ), "actual", 17);
}

#[test]
fn asm_labelled_declaration_before_definition_keeps_declared_symbol() {
    check_asm_labelled_definition(concat!(
        "extern int f(void) __asm__(\"renamed\");\n",
        "int f(void) { return 7; }\n",
        "int g(void) { return f(); }\n"
    ), "renamed", 7);
}
