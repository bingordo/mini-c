//! GNU over-aligned register aggregates use SysV eightbyte classes for only
//! occupied chunks and interoperate with GCC in both directions. Aligned
//! stack-argument transport remains fail-closed.
use mini_c_cranelift::compile_source;
use std::{fs, process::Command};

#[test]
fn gnu_aligned_register_aggregates_interoperate_with_gcc_both_directions() {
    let native_source = r#"
        struct One { long x; } __attribute__((aligned(16)));
        struct PairPad { char c; } __attribute__((aligned(16)));
        struct Two { long x; long y; } __attribute__((aligned(16)));
        struct DMix { double d; } __attribute__((aligned(16)));
        struct Big { long x; long y; long z; } __attribute__((aligned(16)));

        extern long ref_second(struct One, long);
        extern long ref_use_one(struct One);
        extern struct One ref_make_one(long);
        extern long ref_use_pairpad(struct PairPad, long);
        extern struct Two ref_id_two(struct Two);
        extern struct Two ref_make_two(long, long);
        extern double ref_use_dmix(struct DMix, long);
        extern struct Big ref_make_big(long, long, long);
        extern long ref_near_one(long, long, long, long, long, struct One);

        long second(struct One a, long y) { return y; }
        long use_one(struct One a) { return a.x; }
        struct One make_one(long x) { struct One a = {x}; return a; }
        long use_pairpad(struct PairPad p, long y) { return p.c + y; }
        struct Two id_two(struct Two a) { return a; }
        struct Two make_two(long x, long y) { struct Two a = {x, y}; return a; }
        long use_two(struct Two a, long y) { return a.x + a.y + y; }
        double use_dmix(struct DMix p, long y) { return p.d + y; }
        struct Big make_big(long x, long y, long z) {
            struct Big b = {x, y, z};
            return b;
        }
        long near_one(long a, long b, long c, long d, long e, struct One s) {
            return a + b + c + d + e + s.x;
        }

        long native_call_ref_second(long x, long y) {
            struct One a = {x};
            return ref_second(a, y);
        }
        long native_call_ref_use_one(long x) {
            struct One a = {x};
            return ref_use_one(a);
        }
        long native_call_ref_make_one(long x) {
            struct One a = ref_make_one(x);
            return a.x;
        }
        long native_call_ref_use_pairpad(long c, long y) {
            struct PairPad p = {(char)c};
            return ref_use_pairpad(p, y);
        }
        long native_call_ref_id_two(long x, long y) {
            struct Two a = {x, y};
            struct Two b = ref_id_two(a);
            return b.x * 1000 + b.y;
        }
        long native_call_ref_make_two(long x, long y) {
            struct Two b = ref_make_two(x, y);
            return b.x * 1000 + b.y;
        }
        double native_call_ref_use_dmix(double d, long y) {
            struct DMix p = {d};
            return ref_use_dmix(p, y);
        }
        long native_call_ref_make_big(long x, long y, long z) {
            struct Big b = ref_make_big(x, y, z);
            return b.x + b.y * 10 + b.z * 100;
        }
        long native_call_ref_near_one(long x) {
            struct One a = {x};
            return ref_near_one(1, 2, 3, 4, 5, a);
        }
    "#;
    let object = compile_source(native_source)
        .expect("aligned register aggregates emit native ELF");
    assert_eq!(&object[..4], b"\x7fELF");
    let oracle_source = r#"
        struct One { long x; } __attribute__((aligned(16)));
        struct PairPad { char c; } __attribute__((aligned(16)));
        struct Two { long x; long y; } __attribute__((aligned(16)));
        struct DMix { double d; } __attribute__((aligned(16)));
        struct Big { long x; long y; long z; } __attribute__((aligned(16)));

        extern long second(struct One, long);
        extern long use_one(struct One);
        extern struct One make_one(long);
        extern long use_pairpad(struct PairPad, long);
        extern struct Two id_two(struct Two);
        extern struct Two make_two(long, long);
        extern long use_two(struct Two, long);
        extern double use_dmix(struct DMix, long);
        extern struct Big make_big(long, long, long);
        extern long native_call_ref_second(long, long);
        extern long native_call_ref_use_one(long);
        extern long native_call_ref_make_one(long);
        extern long native_call_ref_use_pairpad(long, long);
        extern long native_call_ref_id_two(long, long);
        extern long native_call_ref_make_two(long, long);
        extern double native_call_ref_use_dmix(double, long);
        extern long native_call_ref_make_big(long, long, long);
        extern long native_call_ref_near_one(long);
        extern long near_one(long, long, long, long, long, struct One);

        long ref_second(struct One a, long y) { return a.x + y; }
        long ref_use_one(struct One a) { return a.x; }
        struct One ref_make_one(long x) { struct One a = {x}; return a; }
        long ref_use_pairpad(struct PairPad p, long y) { return p.c + y; }
        struct Two ref_id_two(struct Two a) { return a; }
        struct Two ref_make_two(long x, long y) { struct Two a = {x, y}; return a; }
        double ref_use_dmix(struct DMix p, long y) { return p.d + y; }
        struct Big ref_make_big(long x, long y, long z) {
            struct Big b = {x, y, z};
            return b;
        }
        long ref_near_one(long a, long b, long c, long d, long e, struct One s) {
            return a + b + c + d + e + s.x;
        }

        int main(void) {
            struct One one = {11};
            struct PairPad pad = {7};
            struct Two two = {13, 29};
            struct DMix dmix = {2.5};
            if (second(one, 37) != 37) return 1;
            if (use_one(one) != 11) return 2;
            struct One made = make_one(41);
            if (made.x != 41) return 3;
            if (use_pairpad(pad, 5) != 12) return 4;
            struct Two echoed = id_two(two);
            if (echoed.x != 13 || echoed.y != 29) return 5;
            struct Two made2 = make_two(17, 23);
            if (made2.x != 17 || made2.y != 23) return 6;
            if (use_two(two, 7) != 49) return 7;
            if (use_dmix(dmix, 4) != 6.5) return 8;
            struct Big big = make_big(2, 3, 5);
            if (big.x != 2 || big.y != 3 || big.z != 5) return 9;
            if (native_call_ref_second(11, 37) != 48) return 10;
            if (native_call_ref_use_one(43) != 43) return 11;
            if (native_call_ref_make_one(47) != 47) return 12;
            if (native_call_ref_use_pairpad(7, 5) != 12) return 13;
            if (native_call_ref_id_two(19, 31) != 19031) return 14;
            if (native_call_ref_make_two(23, 41) != 23041) return 15;
            if (native_call_ref_use_dmix(2.5, 4) != 6.5) return 16;
            if (native_call_ref_make_big(2, 3, 5) != 532) return 17;
            if (near_one(1, 2, 3, 4, 5, one) != 26) return 18;
            if (native_call_ref_near_one(11) != 26) return 19;
            return 0;
        }
    "#;
    let dir = std::env::temp_dir().join(format!(
        "minic-aligned-aggregate-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    fs::write(dir.join("oracle.c"), oracle_source).unwrap();
    for opt in ["-O0", "-O2"] {
        let link = Command::new("cc").current_dir(&dir)
            .args(["-std=gnu11", opt, "oracle.c", "native.o", "-o", "oracle"])
            .output().unwrap();
        assert!(link.status.success(), "{opt}: {}",
            String::from_utf8_lossy(&link.stderr));
        let run = Command::new(dir.join("oracle")).output().unwrap();
        assert!(run.status.success(), "{opt}: oracle returned {}",
            run.status);
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn gnu_aligned_stack_argument_transports_remain_fail_closed() {
    for source in [
        "struct Big { long x; long y; long z; } __attribute__((aligned(16))); \
         long take(struct Big b) { return b.x; }",
        "struct One { long x; } __attribute__((aligned(16))); \
         long take(long a, long b, long c, long d, long e, long f, struct One s) { return s.x; }",
        "struct Pair { long x; long y; } __attribute__((aligned(16))); \
         long take(long a, long b, long c, long d, long e, struct Pair s) { return s.x; }",
        "struct D { double d; } __attribute__((aligned(16))); \
         double take(double a, double b, double c, double d, double e, double f, \
                     double g, double h, struct D x) { return x.d; }",
    ] {
        let error = compile_source(source).unwrap_err();
        assert!(error.contains("over-aligned stack transport"), "{source}: {error}");
    }
}
