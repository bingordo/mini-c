//! SysV variadic tail thunks must be interned by complete lowered signature
//! and jump setup, while preserving local labels, .text placement, 16-byte
//! alignment, direct-target relocations and runtime ABI behavior.
use mini_c_cranelift::compile_source;
use object::{Object, ObjectSection, ObjectSymbol, RelocationEncoding, RelocationKind,
    RelocationTarget};
use std::{collections::BTreeMap, fs, path::{Path, PathBuf}, process::Command};

const PREFIX: &str = "__mini_c_sysv_gpvar_";

#[derive(Debug, Clone)]
struct Wrapper {
    name: String,
    address: u64,
    size: u64,
    section: Option<String>,
    defined: bool,
    global: bool,
}

#[derive(Debug, Clone)]
struct Reloc {
    section: Option<String>,
    offset: u64,
    target: String,
    kind: RelocationKind,
    encoding: RelocationEncoding,
    size: u8,
    addend: i64,
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "minic-vararg-thunk-{label}-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn wrapper_symbols(elf: &object::File<'_>) -> Vec<Wrapper> {
    let mut wrappers: Vec<_> = elf.symbols().filter_map(|symbol| {
        let name = symbol.name().ok()?.to_owned();
        if !name.starts_with(PREFIX) { return None; }
        let section = symbol.section_index()
            .and_then(|index| elf.section_by_index(index).ok())
            .and_then(|section| section.name().ok().map(str::to_owned));
        Some(Wrapper {
            name, address: symbol.address(), size: symbol.size(), section,
            defined: !symbol.is_undefined(), global: symbol.is_global(),
        })
    }).collect();
    wrappers.sort_by(|a, b| a.name.cmp(&b.name));
    wrappers
}

fn relocations(elf: &object::File<'_>) -> Vec<Reloc> {
    let mut relocs = Vec::new();
    for section in elf.sections() {
        let section_name = section.name().ok().map(str::to_owned);
        for (offset, relocation) in section.relocations() {
            let RelocationTarget::Symbol(index) = relocation.target() else { continue };
            let Some(target) = elf.symbol_by_index(index).ok()
                .and_then(|symbol| symbol.name().ok().map(str::to_owned)) else { continue };
            relocs.push(Reloc {
                section: section_name.clone(), offset, target,
                kind: relocation.kind(), encoding: relocation.encoding(),
                size: relocation.size(), addend: relocation.addend(),
            });
        }
    }
    relocs
}

fn text_bytes(elf: &object::File<'_>) -> Vec<u8> {
    elf.section_by_name(".text")
        .and_then(|section| section.data().ok())
        .map(|data| data.to_vec())
        .unwrap_or_default()
}

fn text_size(object: &[u8]) -> u64 {
    let elf = object::File::parse(object).expect("ELF");
    elf.section_by_name(".text").expect(".text section").size()
}

fn readelf(path: &Path, flag: &str) -> Option<String> {
    Command::new("readelf").arg("--version").output().ok()?;
    let output = Command::new("readelf").arg(flag).arg(path).output().ok()?;
    assert!(output.status.success(), "readelf {flag}: {}",
        String::from_utf8_lossy(&output.stderr));
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[test]
fn repeated_identical_variadic_callsites_emit_one_aligned_thunk_and_link_run() {
    const CALLS: usize = 1000;
    let mut source = String::from(
        "extern int event_gp(int tag, ...);\nint main(void) {\n int total = 0;\n");
    for _ in 0..CALLS {
        source.push_str(" total += event_gp(1, 2);\n");
    }
    source.push_str(" return total == 3000 ? 0 : 1;\n}\n");
    let object = compile_source(&source).expect("1000 identical variadic callsites compile");
    let elf = object::File::parse(object.as_slice()).expect("ELF");
    let wrappers = wrapper_symbols(&elf);
    assert_eq!(wrappers.len(), 1, "one thunk for identical callsites: {wrappers:?}");
    let wrapper = &wrappers[0];
    assert_eq!(wrapper.name, format!("{PREFIX}0"));
    assert!(wrapper.defined && !wrapper.global, "{wrapper:?}");
    assert_eq!(wrapper.section.as_deref(), Some(".text"), "{wrapper:?}");
    assert_eq!(wrapper.address % 16, 0, "thunk must remain 16-byte aligned: {wrapper:?}");
    assert_eq!(wrapper.size, 7, "xor eax,eax; jmp rel32 body: {wrapper:?}");

    let relocs = relocations(&elf);
    let destinations: Vec<_> = relocs.iter().filter(|reloc| reloc.target == "event_gp").collect();
    assert_eq!(destinations.len(), 1, "one destination relocation, not one per callsite");
    let in_wrapper: Vec<_> = relocs.iter().filter(|reloc| {
        reloc.section.as_deref() == Some(".text")
            && reloc.offset >= wrapper.address
            && reloc.offset < wrapper.address + wrapper.size
    }).collect();
    assert_eq!(in_wrapper.len(), 1, "{in_wrapper:?}");
    let destination = in_wrapper[0];
    assert_eq!(destination.offset, wrapper.address + 3);
    assert_eq!(destination.kind, RelocationKind::PltRelative);
    assert_eq!(destination.encoding, RelocationEncoding::X86Branch);
    assert_eq!(destination.size, 32);
    assert_eq!(destination.addend, -4);
    let call_relocs = relocs.iter().filter(|reloc| reloc.target == wrapper.name).count();
    assert_eq!(call_relocs, CALLS, "every callsite must reference the shared thunk");

    let fixed_source = source
        .replace("event_gp(int tag, ...)", "event_fixed(int tag, int arg)")
        .replace("event_gp(1, 2)", "event_fixed(1, 2)");
    let fixed = compile_source(&fixed_source).expect("fixed-call text baseline compiles");
    assert!(text_size(&object) <= text_size(&fixed) + 64,
        "variadic .text {} should not multiply sized thunk bodies over fixed .text {}",
        text_size(&object), text_size(&fixed));

    let dir = temp_dir("repeated");
    let object_path = dir.join("native.o");
    fs::write(&object_path, &object).unwrap();
    if let Some(symbols) = readelf(&object_path, "-sW") {
        assert_eq!(symbols.lines().filter(|line| line.contains(PREFIX)).count(), 1,
            "{symbols}");
    }
    if let Some(relocations) = readelf(&object_path, "-rW") {
        assert_eq!(relocations.lines().filter(|line| line.contains("event_gp")).count(), 1,
            "{relocations}");
        assert_eq!(relocations.lines().filter(|line| line.contains(PREFIX)).count(), CALLS,
            "readelf must show one caller reference per callsite");
    }
    fs::write(dir.join("oracle.c"), r#"
#include <stdarg.h>
int event_gp(int tag, ...) {
    va_list ap;
    va_start(ap, tag);
    int value = va_arg(ap, int);
    va_end(ap);
    return tag + value;
}
"#).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["-std=gnu11", "-Wall", "-Werror", "native.o", "oracle.c", "-o", "oracle"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("oracle")).output().unwrap();
    assert!(run.status.success(), "repeated-call oracle exited {:?}", run.status);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn mixed_signatures_and_indirect_targets_reuse_only_exact_abi_thunks() {
    let source = r#"
extern int direct_gp(int tag, ...);
extern int direct_sse(int tag, ...);
extern int other_gp(int tag, ...);
extern int second_gp(int tag, ...);
extern int direct_many(int a, int b, int c, int d, int e, int f, ...);
int helper_calls(void) { return direct_gp(1, 2); }
int main(void) {
    int total = 0;
    total += direct_gp(1, 2);
    total += direct_gp(1, 2);
    total += helper_calls();
    total += direct_gp(2, 4.5);
    total += direct_sse(2, 3.5);
    total += direct_gp(3, 4.5, 6);
    total += other_gp(1, 5);
    int (*p)(int, ...) = direct_gp;
    total += p(1, 7);
    int (*q)(int, ...) = second_gp;
    total += q(1, 8);
    int (*pd)(int, ...) = direct_gp;
    total += pd(2, 2.5);
    int (*many)(int, int, int, int, int, int, ...) = direct_many;
    total += many(1, 2, 3, 4, 5, 6);
    total += many(1, 2, 3, 4, 5, 6);
    total += direct_many(1, 2, 3, 4, 5, 6);
    return total == 854 ? 0 : 1;
}
"#;
    let oracle = r#"
#include <stdarg.h>
static int by_tag(int tag, va_list ap) {
    if (tag == 1) return tag + va_arg(ap, int);
    if (tag == 2) return tag + (int)(va_arg(ap, double) * 10.0);
    if (tag == 3) {
        double d = va_arg(ap, double);
        int b = va_arg(ap, int);
        return tag + (int)(d * 10.0) + b * 100;
    }
    return tag;
}
int direct_gp(int tag, ...) {
    va_list ap; va_start(ap, tag);
    int result = by_tag(tag, ap);
    va_end(ap);
    return result;
}
int direct_sse(int tag, ...) {
    va_list ap; va_start(ap, tag);
    int result = by_tag(tag, ap);
    va_end(ap);
    return result;
}
int other_gp(int tag, ...) {
    va_list ap; va_start(ap, tag);
    int result = by_tag(tag, ap);
    va_end(ap);
    return result;
}
int second_gp(int tag, ...) {
    va_list ap; va_start(ap, tag);
    int result = by_tag(tag, ap);
    va_end(ap);
    return result;
}
int direct_many(int a, int b, int c, int d, int e, int f, ...) {
    return a + b + c + d + e + f;
}
"#;
    let object = compile_source(source).expect("mixed variadic thunk fixture compiles");
    let elf = object::File::parse(object.as_slice()).expect("ELF");
    let wrappers = wrapper_symbols(&elf);
    assert_eq!(wrappers.len(), 9, "unique ABI signatures/targets: {wrappers:?}");
    for (index, wrapper) in wrappers.iter().enumerate() {
        assert_eq!(wrapper.name, format!("{PREFIX}{index}"), "{wrappers:?}");
        assert!(wrapper.defined && !wrapper.global, "{wrapper:?}");
        assert_eq!(wrapper.section.as_deref(), Some(".text"), "{wrapper:?}");
        assert_eq!(wrapper.address % 16, 0, "16-byte alignment: {wrapper:?}");
    }

    let text = text_bytes(&elf);
    let mut bodies = BTreeMap::<Vec<u8>, usize>::new();
    for wrapper in &wrappers {
        let start = usize::try_from(wrapper.address).unwrap();
        let end = start + usize::try_from(wrapper.size).unwrap();
        *bodies.entry(text[start..end].to_vec()).or_default() += 1;
    }
    let direct_gp_body = vec![0x31, 0xc0, 0xe9, 0, 0, 0, 0];
    let direct_sse_body = vec![0xb0, 0x01, 0xe9, 0, 0, 0, 0];
    assert_eq!(bodies.get(&direct_gp_body), Some(&3), "{bodies:?}");
    assert_eq!(bodies.get(&direct_sse_body), Some(&3), "{bodies:?}");
    assert_eq!(bodies.get(&vec![0x31, 0xc0, 0xff, 0xe2]), Some(&1), "{bodies:?}");
    assert_eq!(bodies.get(&vec![0xb0, 0x01, 0xff, 0xe6]), Some(&1), "{bodies:?}");
    assert_eq!(bodies.get(&vec![0x31, 0xc0, 0xff, 0xa4, 0x24, 8, 0, 0, 0]),
        Some(&1), "{bodies:?}");
    assert_eq!(bodies.len(), 5, "{bodies:?}");

    let relocs = relocations(&elf);
    let mut direct_destinations = BTreeMap::<String, usize>::new();
    for wrapper in &wrappers {
        let in_wrapper: Vec<_> = relocs.iter().filter(|reloc| {
            reloc.section.as_deref() == Some(".text")
                && reloc.offset >= wrapper.address
                && reloc.offset < wrapper.address + wrapper.size
        }).collect();
        if wrapper.size == 7 {
            assert_eq!(in_wrapper.len(), 1, "direct wrapper {}: {in_wrapper:?}", wrapper.name);
            let relocation = in_wrapper[0];
            assert_eq!(relocation.offset, wrapper.address + 3);
            assert_eq!(relocation.kind, RelocationKind::PltRelative);
            assert_eq!(relocation.encoding, RelocationEncoding::X86Branch);
            assert_eq!(relocation.size, 32);
            assert_eq!(relocation.addend, -4);
            *direct_destinations.entry(relocation.target.clone()).or_default() += 1;
        } else {
            assert!(in_wrapper.is_empty(),
                "indirect wrapper {} must not carry a destination relocation", wrapper.name);
        }
    }
    let expected_destinations = BTreeMap::from([
        ("direct_gp".to_owned(), 3), ("direct_sse".to_owned(), 1),
        ("other_gp".to_owned(), 1), ("direct_many".to_owned(), 1),
    ]);
    assert_eq!(direct_destinations, expected_destinations);

    let mut caller_counts = BTreeMap::<String, usize>::new();
    for relocation in &relocs {
        if relocation.target.starts_with(PREFIX) {
            *caller_counts.entry(relocation.target.clone()).or_default() += 1;
        }
    }
    let mut call_counts: Vec<_> = caller_counts.values().copied().collect();
    call_counts.sort();
    assert_eq!(call_counts, vec![1, 1, 1, 1, 1, 1, 2, 2, 3], "{caller_counts:?}");

    let dir = temp_dir("mixed");
    let object_path = dir.join("native.o");
    fs::write(&object_path, &object).unwrap();
    if let Some(symbols) = readelf(&object_path, "-sW") {
        assert_eq!(symbols.lines().filter(|line| line.contains(PREFIX)).count(), 9, "{symbols}");
    }
    if let Some(relocations) = readelf(&object_path, "-rW") {
        assert_eq!(relocations.lines().filter(|line| line.contains(PREFIX)).count(), 13,
            "{relocations}");
        for target in ["direct_gp", "direct_sse", "other_gp", "direct_many"] {
            assert!(relocations.lines().any(|line| line.contains(target)), "{relocations}");
        }
    }
    fs::write(dir.join("oracle.c"), oracle).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["-std=gnu11", "-Wall", "-Werror", "native.o", "oracle.c", "-o", "oracle"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("oracle")).output().unwrap();
    assert!(run.status.success(), "mixed-signature oracle exited {:?}", run.status);
    fs::remove_dir_all(&dir).unwrap();
}
