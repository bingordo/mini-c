//! Deterministic main-thread allocation guard for narrow escape decoding:
//! escapes must decode in place without per-escape temporary buffers.
use mini_c_syntax::string_literal::decode_narrow_string;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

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

fn measure_decode(label: &str, text: &str) -> (usize, usize, Vec<u8>) {
    TRACKING.with(|_| {});
    ALLOCATED_BYTES.with(|_| {});
    ALLOCATION_CALLS.with(|_| {});
    ALLOCATED_BYTES.with(|total| total.set(0));
    ALLOCATION_CALLS.with(|calls| calls.set(0));
    TRACKING.with(|tracking| tracking.set(true));
    let decoded = decode_narrow_string(text)
        .unwrap_or_else(|error| panic!("{label}: {error}"));
    TRACKING.with(|tracking| tracking.set(false));
    let allocated = ALLOCATED_BYTES.with(|total| total.get());
    let calls = ALLOCATION_CALLS.with(|calls| calls.get());
    (allocated, calls, decoded)
}

#[test]
fn escape_decoding_does_not_allocate_per_escape_or_per_spelling_byte() {
    const COUNT: usize = 4096;
    let plain = format!("\"{}\"", "a".repeat(COUNT));
    let escaped = format!("\"{}\"", "\\n".repeat(COUNT));
    let (plain_bytes, plain_calls, plain_output) = measure_decode("plain", &plain);
    let (escaped_bytes, escaped_calls, escaped_output) = measure_decode("escaped", &escaped);
    assert_eq!(plain_output.len(), COUNT + 1);
    assert_eq!(escaped_output.len(), COUNT + 1);
    assert!(escaped_output[..COUNT].iter().all(|&byte| byte == b'\n'));
    assert_eq!(escaped_output[COUNT], 0);
    let byte_difference = plain_bytes.abs_diff(escaped_bytes);
    assert!(byte_difference <= 4096,
        "escapes changed allocations by {byte_difference} bytes \
         (plain={plain_bytes}, escaped={escaped_bytes}); a temporary buffer per escape \
         would add at least {COUNT} allocations");
    let call_difference = plain_calls.abs_diff(escaped_calls);
    assert!(call_difference <= 8,
        "escapes changed allocation calls by {call_difference} \
         (plain={plain_calls}, escaped={escaped_calls}); a temporary buffer per escape \
         would add {COUNT} calls");

    let short_hex = "\"\\x1\"";
    let long_hex = format!("\"\\x{}1\"", "0".repeat(COUNT));
    let (short_bytes, short_calls, short_output) = measure_decode("short-hex", short_hex);
    let (long_bytes, long_calls, long_output) = measure_decode("long-hex", &long_hex);
    assert_eq!(short_output, vec![1, 0]);
    assert_eq!(long_output, vec![1, 0]);
    let byte_difference = short_bytes.abs_diff(long_bytes);
    assert!(byte_difference <= 512,
        "hex spelling length changed allocations by {byte_difference} bytes \
         (short={short_bytes}, long={long_bytes}); duplicating the spelling would add \
         at least {COUNT} bytes");
    let call_difference = short_calls.abs_diff(long_calls);
    assert!(call_difference <= 2,
        "hex spelling length changed allocation calls by {call_difference} \
         (short={short_calls}, long={long_calls})");
}
