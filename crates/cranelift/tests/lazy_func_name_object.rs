//! C99 `__func__` backing arrays must be emitted lazily only for functions
//! whose predefined name object is actually addressed or statically relocated.
use mini_c_cranelift::compile_source;
use object::{Object, ObjectSection, ObjectSymbol};
use std::{fs, path::PathBuf, process::Command};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "minic-func-name-{label}-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn link_and_run(dir: &PathBuf, object: &[u8]) {
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(dir)
        .args(["native.o", "-o", "native"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("native")).output().unwrap();
    assert!(run.status.success(), "native fixture exited {:?}", run.status);
}

#[test]
fn unreferenced_functions_emit_no_func_name_objects_or_sections() {
    let mut source = String::from("int main(void) { return 0; }\n");
    for index in 0..64 {
        source.push_str(&format!("int empty_{index}(void) {{ return {index}; }}\n"));
    }
    source.push_str("int sizeof_only(void) { return sizeof __func__ == 12; }\n");
    let object = compile_source(&source).expect("unreferenced functions compile");
    let elf = object::File::parse(object.as_slice()).expect("valid ELF");
    let func_name_symbols: Vec<_> = elf.symbols()
        .filter_map(|symbol| symbol.name().ok())
        .filter(|name| name.starts_with(".Lmini_c_funcname_"))
        .collect();
    assert!(func_name_symbols.is_empty(),
        "unreferenced functions emitted __func__ objects: {func_name_symbols:?}");
    assert!(elf.section_by_name(".rodata").is_none_or(|section| section.size() == 0),
        "no read-only __func__ payload should be emitted");

    let dir = temp_dir("unref");
    fs::write(dir.join("native.o"), &object).unwrap();
    if Command::new("readelf").arg("--version").output().is_ok() {
        let readelf = Command::new("readelf")
            .args(["-sW", dir.join("native.o").to_str().unwrap()])
            .output().unwrap();
        assert!(readelf.status.success());
        let symbols = String::from_utf8_lossy(&readelf.stdout);
        assert!(!symbols.contains(".Lmini_c_funcname_"), "{symbols}");
    }
    link_and_run(&dir, &object);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn referenced_func_name_objects_are_local_exact_and_link_run() {
    let source = r#"
struct Box { const char *tag; int n; };
int silent(void) { return 7; }
int sizeof_only(void) { return sizeof __func__ == 12; }
const char *speaks(void) { return __func__; }
int pretty(void) {
    return __PRETTY_FUNCTION__ == __func__ && __PRETTY_FUNCTION__[0] == 'p';
}
const char *cached(void) { static const char *p = __func__; return p; }
const char *aggregate(void) {
    static struct Box box = { __func__, 3 };
    return box.n == 3 ? box.tag : 0;
}
const char *distinct_a(void) { return __func__; }
const char *distinct_b(void) { return __func__; }
const char (*whole(void))[6] { return &__func__; }
const char *element(void) { return &__func__[0]; }
int nested(void) {
    const char *outer = __func__;
    { const char *inner = __func__; if (outer != inner) return 0; }
    return outer[0] == 'n' && outer[6] == 0;
}
int main(void) {
    if (silent() != 7 || !sizeof_only()) return 1;
    const char *p = cached();
    if (p[0] != 'c' || p[6] != 0 || cached() != p) return 2;
    const char *a = distinct_a();
    const char *b = distinct_b();
    if (a == b || a[0] != 'd' || b[0] != 'd'
        || a[9] != 'a' || b[9] != 'b' || a[10] != 0 || b[10] != 0) return 3;
    const char (*w)[6] = whole();
    if ((*w)[0] != 'w' || (*w)[5] != 0) return 4;
    if (element()[0] != 'e' || element()[7] != 0) return 5;
    if (speaks()[0] != 's' || speaks()[6] != 0) return 6;
    if (!pretty() || !nested()) return 7;
    const char *g = aggregate();
    if (!g || g[0] != 'a' || g[9] != 0 || aggregate() != g) return 8;
    return 0;
}
"#;
    let object = compile_source(source).expect("referenced __func__ fixture compiles");
    let elf = object::File::parse(object.as_slice()).expect("valid ELF");
    let expected = [
        ("speaks", "speaks"),
        ("pretty", "pretty"),
        ("cached", "cached"),
        ("aggregate", "aggregate"),
        ("distinct_a", "distinct_a"),
        ("distinct_b", "distinct_b"),
        ("whole", "whole"),
        ("element", "element"),
        ("nested", "nested"),
    ];
    let actual: Vec<_> = elf.symbols()
        .filter_map(|symbol| symbol.name().ok()
            .and_then(|name| name.strip_prefix(".Lmini_c_funcname_")))
        .collect();
    let mut expected_names: Vec<_> = expected.iter().map(|(name, _)| *name).collect();
    let mut actual_names = actual.clone();
    expected_names.sort_unstable();
    actual_names.sort_unstable();
    assert_eq!(actual_names, expected_names,
        "only addressed or relocated functions may emit __func__ data");

    for (symbol_name, function_name) in expected {
        let symbol = elf.symbols()
            .find(|symbol| symbol.name().ok() == Some(&format!(".Lmini_c_funcname_{symbol_name}")))
            .unwrap_or_else(|| panic!("missing __func__ symbol for {function_name}"));
        assert!(!symbol.is_global(), "{symbol_name} must stay local");
        assert!(!symbol.is_undefined(), "{symbol_name} must be defined");
        let section = elf.section_by_index(symbol.section_index().unwrap()).unwrap();
        assert_eq!(section.name().ok(), Some(".rodata"), "{symbol_name}");
        let offset = (symbol.address() - section.address()) as usize;
        let size = symbol.size() as usize;
        let mut expected_bytes = function_name.as_bytes().to_vec();
        expected_bytes.push(0);
        assert_eq!(size, expected_bytes.len(), "{symbol_name}");
        assert_eq!(&section.data().unwrap()[offset..offset + size], expected_bytes,
            "{symbol_name}");
    }
    let data_relocations: Vec<_> = elf.sections()
        .flat_map(|section| section.relocations())
        .filter_map(|(_, relocation)| match relocation.target() {
            object::RelocationTarget::Symbol(index) =>
                elf.symbol_by_index(index).ok().and_then(|symbol| symbol.name().ok())
                    .map(str::to_owned),
            _ => None,
        })
        .collect();
    assert!(data_relocations.contains(&".Lmini_c_funcname_cached".to_owned()),
        "{data_relocations:?}");
    assert!(data_relocations.contains(&".Lmini_c_funcname_aggregate".to_owned()),
        "{data_relocations:?}");

    let dir = temp_dir("ref");
    link_and_run(&dir, &object);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(feature = "internal-cpp")]
#[test]
fn macro_expanded_func_name_is_materialized_and_runs() {
    let dir = temp_dir("macro");
    let source_path = dir.join("macro.c");
    fs::write(&source_path, concat!(
        "#define CURRENT __func__\n",
        "#define ALIAS CURRENT\n",
        "const char *from_macro(void) { return ALIAS; }\n",
        "int main(void) {\n",
        "    const char *p = from_macro();\n",
        "    return p[0] != 'f' || p[9] != 'o' || p[10] != 0;\n",
        "}\n",
    )).unwrap();
    let config = mini_c_preprocess::Config {
        executable: "internal".into(),
        args: vec![
            std::ffi::OsString::from("-E"),
            std::ffi::OsString::from("-nostdinc"),
        ],
    };
    let preprocessed = mini_c_preprocess::file(&source_path, &config)
        .expect("internal CPP macro expansion");
    let object = compile_source(&preprocessed).expect("macro-expanded __func__ compiles");
    let elf = object::File::parse(object.as_slice()).expect("valid ELF");
    let symbol = elf.symbols()
        .find(|symbol| symbol.name().ok() == Some(".Lmini_c_funcname_from_macro"))
        .expect("macro-expanded __func__ backing object");
    assert!(!symbol.is_global() && !symbol.is_undefined());
    assert_eq!(symbol.size(), 11);
    link_and_run(&dir, &object);
    fs::remove_dir_all(dir).unwrap();
}
