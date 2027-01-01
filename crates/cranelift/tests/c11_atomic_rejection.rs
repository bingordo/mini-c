//! C11 atomic-qualified integer objects may be source checked, but this
//! Cranelift reference path does not yet lower their memory effects to TypeId.
//! Never emit ordinary loads/stores or a linkable ELF as an accidental fallback.
//! Opaque pointers to atomic objects stay ordinary pointer storage and
//! comparison, just like their pointees remain off-limits until materialized.

use mini_c_cranelift::compile_source;
use std::{fs, process::Command};

#[test]
fn checked_c11_atomic_objects_reject_before_native_elf() {
    for source in [
        "_Atomic int x;",
        "const _Atomic int x=3;",
        "_Atomic(short) x;",
        "_Atomic(long long) x;",
        "int f(void){_Atomic int x; return 0;}",
        "int f(_Atomic int *p){return *p;}",
        "void f(_Atomic int *p){*p=3;}",
        "typedef _Atomic(int) AI; AI x;",
        "struct S {_Atomic int state;}; int f(struct S *p){return p->state;}",
    ] {
        let error=compile_source(source)
            .expect_err("atomic-qualified source must not emit ordinary ELF");
        assert!(error.contains("C11 _Atomic object requires native TypeId atomic lowering"),
            "unexpected error for {source}: {error}");
    }
}

#[test]
fn non_atomic_scalar_objects_still_emit_elf() {
    let object=compile_source("int f(int *p){*p=9; return *p;}").unwrap();
    assert_eq!(&object[..4],b"\x7fELF");
}

#[test]
fn atomic_and_volatile_typedefs_without_storage_or_access_emit_elf() {
    for source in [
        "typedef _Atomic(int) AI; int f(void){return 42;}",
        "typedef volatile int VI; int f(void){return 42;}",
        "typedef struct { _Atomic int state; } S; int f(void){return 42;}",
    ] {
        let object = compile_source(source).expect("type-only declaration has no runtime effect");
        assert_eq!(&object[..4], b"\x7fELF");
    }
}

#[test]
fn typedef_does_not_hide_atomic_access() {
    for source in [
        "typedef _Atomic(int) AI; int f(AI *p){return *p;}",
        "typedef _Atomic(int) AI; void f(AI *p){*p=3;}",
    ] {
        assert!(compile_source(source).is_err(), "unsupported effect must reject: {source}");
    }
}

#[test]
fn volatile_scalar_typedef_access_emits_elf() {
    let object = compile_source("typedef volatile int VI; int f(VI *p){return *p;}").unwrap();
    assert_eq!(&object[..4], b"\x7fELF");
}

#[test]
fn atomic_aggregate_type_only_header_and_pointer_transport() {
    let prefix = "typedef _Atomic struct { _Bool value; } Flag; extern _Bool test(volatile Flag *);";
    let object = compile_source(&format!("{prefix} int f(void){{return sizeof(Flag);}}")).unwrap();
    assert_eq!(&object[..4], b"\x7fELF");
    assert!(compile_source(&format!("{prefix} Flag object;")).is_err());
    for source in [
        format!("{prefix} int f(void){{return test(0);}}"),
        "extern int test(_Atomic int *); int f(void){return test(0);}".to_owned(),
    ] {
        let object = compile_source(&source)
            .unwrap_or_else(|error| panic!("pointer transport rejected: {source}: {error}"));
        assert_eq!(&object[..4], b"\x7fELF");
    }
}

#[test]
fn atomic_aggregate_value_storage_and_access_reject_before_native_elf() {
    let prefix = "typedef struct { unsigned char n; } S; typedef _Atomic(S) AS;";
    for source in [
        format!("{prefix} AS object;"),
        format!("{prefix} void f(void){{AS object;}}"),
        format!("{prefix} void f(AS *p){{*p;}}"),
        format!("{prefix} void f(AS *p){{*p=*p;}}"),
        format!("{prefix} int f(AS *p){{return p->n;}}"),
        format!("{prefix} struct W {{ AS value; }}; struct W object;"),
    ] {
        let error = compile_source(&source)
            .expect_err("atomic aggregate value storage/access must not emit ELF");
        assert!(error.contains("atomic aggregate"), "unexpected error for {source}: {error}");
    }
}

#[test]
fn compare_exchange_runtime_weak_flag_reaches_native_atomic_gate() {
    for source in [
        "int f(int *p,int *e,int w){return __atomic_compare_exchange_n(p,e,1,w,5,5);}",
        "int g(int *p,int *e){return __atomic_compare_exchange_n(p,e,1,2,5,5);}",
        "int h(int *p,int *e,int *d,int w){return __atomic_compare_exchange(p,e,d,w,5,5);}",
    ] {
        let error = compile_source(source)
            .expect_err("unsupported native atomic builtin must reject before ELF");
        assert!(
            error.contains("GNU atomic builtin requires native TypeId atomic legalization"),
            "unexpected error for {source}: {error}",
        );
    }
    let error = compile_source(
        "typedef struct { int x; } S; int f(int *p,int *e,S w){return __atomic_compare_exchange_n(p,e,1,w,5,5);}",
    ).expect_err("non-scalar weak flag must reject");
    assert!(error.contains("weak compare-exchange flag requires a scalar expression"), "{error}");
}

#[test]
fn atomic_aggregate_pointer_transport_executes_without_atomic_lowering() {
    let source = r#"
typedef struct { unsigned char n; } S;
typedef _Atomic(S) AS;
AS *p;
AS *selected;
int equal(AS *q) { return p == q; }
void store(AS **slot, AS *value) { *slot = value; }
int main(void) {
    store(&selected, p);
    AS *q = selected;
    return equal(q) && equal(p) && equal(0) ? 0 : 1;
}
"#;
    let object = compile_source(source).expect("pointer transport emits ordinary ELF");
    assert_eq!(&object[..4], b"\x7fELF");
    let dir = std::env::temp_dir().join(format!(
        "minic-atomic-aggregate-pointers-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "check"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let status = Command::new(dir.join("check")).status().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(status.success(), "atomic aggregate pointer program returned {status}");
}
