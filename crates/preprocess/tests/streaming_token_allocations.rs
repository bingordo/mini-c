//! Deterministic main-thread allocation guard for the streaming CPP adapter:
//! single-token spellings must move their received Arc instead of allocating
//! a second copy proportional to the spelling length.
#![cfg(feature = "internal-rcc")]
use mini_c_preprocess::internal_rcc::{stream, CppTokens};
use mini_c_preprocess::token_origins::TokenOrigins;
use mini_c_syntax::lexer::ParserTokenSource;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

struct TrackingAllocator;

thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATED_BYTES: Cell<usize> = const { Cell::new(0) };
    static ALLOCATION_CALLS: Cell<usize> = const { Cell::new(0) };
}

fn record_allocation(size: usize) {
    let _ = TRACKING.try_with(|tracking| {
        if tracking.get() {
            let _ = ALLOCATED_BYTES.try_with(|total| total.set(total.get() + size));
            let _ = ALLOCATION_CALLS.try_with(|calls| calls.set(calls.get() + 1));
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

fn measure_main_thread_allocations(label: &str, source: &str, identifier_bytes: usize)
    -> (usize, usize, usize)
{
    let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mini-c-streaming-alloc-{label}-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("input.c");
    std::fs::write(&root, source).unwrap();
    let args = [OsString::from("-E"), OsString::from("-nostdinc")];
    // Start and wrap the worker before tracking: the subject is the consumer
    // adapter's main-thread allocation path, not worker source reading.
    let stream = stream::start(&root, &args).expect("start streaming internal CPP");
    let origins = Rc::new(RefCell::new(TokenOrigins::default()));
    let mut tokens = CppTokens::new(stream, origins);

    TRACKING.with(|_| {});
    ALLOCATED_BYTES.with(|_| {});
    ALLOCATION_CALLS.with(|_| {});
    ALLOCATED_BYTES.with(|total| total.set(0));
    ALLOCATION_CALLS.with(|calls| calls.set(0));
    TRACKING.with(|tracking| tracking.set(true));
    let mut count = 0usize;
    while let Some(token) = tokens.next_parser_token(None).expect("streaming parser token") {
        assert_eq!(token.text.len(), identifier_bytes);
        count += 1;
    }
    TRACKING.with(|tracking| tracking.set(false));
    let allocated = ALLOCATED_BYTES.with(|total| total.get());
    let calls = ALLOCATION_CALLS.with(|calls| calls.get());

    drop(tokens);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(count, 2000, "token shape for {label}");
    (allocated, calls, count)
}

#[test]
fn ordinary_identifier_length_does_not_add_consumer_allocations() {
    const TOKENS: usize = 2000;
    let short_source = "a\n".repeat(TOKENS);
    let long_identifier = "a".repeat(512);
    let long_source = format!("{long_identifier}\n").repeat(TOKENS);

    let (short_allocated, short_calls, short_count) =
        measure_main_thread_allocations("short", &short_source, 1);
    let (long_allocated, long_calls, long_count) =
        measure_main_thread_allocations("long", &long_source, 512);
    assert_eq!((short_count, long_count), (TOKENS, TOKENS));
    let byte_difference = short_allocated.abs_diff(long_allocated);
    assert!(byte_difference <= 64 * 1024,
        "spelling length changed main-thread allocations by {byte_difference} bytes \
         (1-byte={short_allocated}, 512-byte={long_allocated}); \
         a second Arc copy per token would add about {} bytes", TOKENS * 512);
    let call_difference = short_calls.abs_diff(long_calls);
    assert!(call_difference <= 8,
        "spelling length changed main-thread allocation calls by {call_difference} \
         (1-byte={short_calls}, 512-byte={long_calls}); \
         a second Arc copy per token would add {TOKENS} calls");
}
