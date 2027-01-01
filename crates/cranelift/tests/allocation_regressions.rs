//! Allocation-path guard: moving an initialized global into DataDescription
//! must not duplicate its complete byte buffer during finalization.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use mini_c_cranelift::compile_source;

struct TrackingAllocator;

thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATED_BYTES: Cell<usize> = const { Cell::new(0) };
}

fn record_allocation(size: usize) {
    let _ = TRACKING.try_with(|tracking| {
        if tracking.get() {
            let _ = ALLOCATED_BYTES.try_with(|total| total.set(total.get() + size));
        }
    });
}

unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc(layout);
        if !pointer.is_null() {
            record_allocation(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc_zeroed(layout);
        if !pointer.is_null() {
            record_allocation(layout.size());
        }
        pointer
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let result = System.realloc(pointer, layout, new_size);
        if !result.is_null() && new_size > layout.size() {
            record_allocation(new_size - layout.size());
        }
        result
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        System.dealloc(pointer, layout)
    }
}

#[global_allocator]
static GLOBAL_ALLOCATOR: TrackingAllocator = TrackingAllocator;

#[test]
fn initialized_global_finalization_does_not_clone_payload() {
    use object::{Object, ObjectSection, ObjectSymbol};
    const PAYLOAD: usize = 4 * 1024 * 1024;
    let source = format!(
        "unsigned char big[{PAYLOAD}] = {{1}}; int main(void) {{ return big[0]; }}"
    );
    // Initialize the tracking thread-locals before recording starts.
    TRACKING.with(|_| {});
    ALLOCATED_BYTES.with(|_| {});
    ALLOCATED_BYTES.with(|total| total.set(0));
    TRACKING.with(|tracking| tracking.set(true));
    let object = compile_source(&source).expect("compile large initialized global");
    TRACKING.with(|tracking| tracking.set(false));
    let allocated = ALLOCATED_BYTES.with(|total| total.get());

    assert_eq!(&object[..4], b"\x7fELF");
    let elf = object::File::parse(object.as_slice()).expect("valid ELF");
    let big = elf.symbols()
        .find(|symbol| symbol.name().ok() == Some("big"))
        .expect("big symbol");
    assert_eq!(big.size(), PAYLOAD as u64);
    let section = elf.section_by_index(big.section_index().unwrap()).expect("big section");
    assert_eq!(section.name().unwrap(), ".data");

    // One payload allocation for packing plus object section/output storage;
    // a clone during finalization would add another full PAYLOAD copy.
    let budget = PAYLOAD * 3 + PAYLOAD / 2;
    assert!(
        allocated <= budget,
        "initialized global finalization allocated {allocated} bytes for a \
         {PAYLOAD}-byte payload (budget {budget})"
    );
}

#[test]
fn initialized_data_forward_references_preserve_sections_and_relocations() {
    use object::{Object, ObjectSection, ObjectSymbol};
    let source = r#"
        extern int target;
        int *forward = &target;
        int target = 7;
        const char *lit = "hello";
        const char * const clit = "world";
        struct Rec { int *p; const char *s; };
        struct Rec rec = { &target, "xy" };
        const struct Rec crec = { &target, "zz" };
        int main(void) {
            return *forward + target + lit[0] + clit[0] + *rec.p + *crec.p;
        }
    "#;
    let object = compile_source(source).expect("compile forward-reference fixture");
    let elf = object::File::parse(object.as_slice()).expect("valid ELF");
    let section_of = |name: &str| {
        let symbol = elf.symbols()
            .find(|symbol| symbol.name().ok() == Some(name))
            .unwrap_or_else(|| panic!("missing symbol '{name}'"));
        let section = elf.section_by_index(symbol.section_index().unwrap())
            .unwrap_or_else(|_| panic!("missing section for '{name}'"));
        section.name().unwrap().to_owned()
    };
    for name in ["forward", "target", "lit", "rec"] {
        assert_eq!(section_of(name), ".data", "symbol '{name}'");
    }
    for name in ["clit", "crec"] {
        assert_eq!(section_of(name), ".data.rel.ro", "symbol '{name}'");
    }
    assert!(elf.section_by_name(".rela.data").is_some_and(|section| section.size() > 0));
    assert!(elf.section_by_name(".rela.data.rel.ro").is_some_and(|section| section.size() > 0));
}
