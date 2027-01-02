//! Compare each GNU bit-count family independently with independently
//! compiled GCC, including even, zero-popcount, power-of-two, and high-bit
//! inputs. A table of exact inputs keeps CTZ expectations nonzero where legal.
use mini_c_cranelift::compile_source;
use std::{fs, path::PathBuf, process::Command};

const BIT_COUNT_FUNCTIONS: [(&str, &str, &str); 9] = [
    ("ctz32", "unsigned int x", "__builtin_ctz(x)"),
    ("ctzl", "unsigned long x", "__builtin_ctzl(x)"),
    ("ctzll", "unsigned long long x", "__builtin_ctzll(x)"),
    ("clz32", "unsigned int x", "__builtin_clz(x)"),
    ("clzl", "unsigned long x", "__builtin_clzl(x)"),
    ("clzll", "unsigned long long x", "__builtin_clzll(x)"),
    ("pop32", "unsigned int x", "__builtin_popcount(x)"),
    ("popl", "unsigned long x", "__builtin_popcountl(x)"),
    ("popll", "unsigned long long x", "__builtin_popcountll(x)"),
];

fn bit_count_source(prefix: &str, broken_ctz: bool) -> String {
    let mut source = String::new();
    for (name, params, call) in BIT_COUNT_FUNCTIONS {
        let body = if broken_ctz && name.starts_with("ctz") { "0" } else { call };
        source.push_str(&format!("int {prefix}{name}({params}) {{ return {body}; }}\n"));
    }
    source.push_str(&format!(
        "int {prefix}once_clz(unsigned long *p) {{ return __builtin_clzl((*p)++); }}\n"
    ));
    source.push_str(&format!(
        "int {prefix}once_ctz(unsigned long *p) {{ return __builtin_ctzl((*p)++); }}\n"
    ));
    source
}

fn oracle_source() -> String {
    let mut source = String::from("#include <assert.h>\n#include <stdint.h>\n");
    for (name, params, _) in BIT_COUNT_FUNCTIONS {
        source.push_str(&format!("int {name}({params}), ref_{name}({params});\n"));
    }
    source.push_str("int once_clz(unsigned long *p), ref_once_clz(unsigned long *p);\n");
    source.push_str("int once_ctz(unsigned long *p), ref_once_ctz(unsigned long *p);\n");
    source.push_str(r#"
    static uint32_t guard32(uint32_t x) {
        return x != 0 ? x : UINT32_C(0x80000000);
    }
    static uint64_t guard64(uint64_t x) {
        return x != 0 ? x : UINT64_C(0x8000000000000000);
    }
    static void check32(uint32_t x) {
        assert(pop32(x) == ref_pop32(x));
        uint32_t nz = guard32(x);
        assert(ctz32(nz) == ref_ctz32(nz));
        assert(clz32(nz) == ref_clz32(nz));
    }
    static void check64(uint64_t x) {
        assert(popl((unsigned long)x) == ref_popl((unsigned long)x));
        assert(popll((unsigned long long)x) == ref_popll((unsigned long long)x));
        uint64_t nz = guard64(x);
        assert(ctzl((unsigned long)nz) == ref_ctzl((unsigned long)nz));
        assert(ctzll((unsigned long long)nz) == ref_ctzll((unsigned long long)nz));
        assert(clzl((unsigned long)nz) == ref_clzl((unsigned long)nz));
        assert(clzll((unsigned long long)nz) == ref_clzll((unsigned long long)nz));
    }
    int main(void) {
        // Zero is defined for popcount and must be guarded for clz/ctz.
        check32(0);
        check64(0);
        assert(pop32(0) == 0 && ref_pop32(0) == 0);
        assert(popl(0) == 0 && ref_popl(0) == 0);
        assert(popll(0) == 0 && ref_popll(0) == 0);

        // Every power of two exercises each width and bit position.
        for (unsigned bit = 0; bit < 32; bit++) {
            uint32_t v = UINT32_C(1) << bit;
            check32(v);
            assert(ctz32(v) == (int)bit);
            assert(clz32(v) == 31 - (int)bit);
            assert(pop32(v) == 1);
        }
        for (unsigned bit = 0; bit < 64; bit++) {
            uint64_t v = UINT64_C(1) << bit;
            check64(v);
            assert(ctzl((unsigned long)v) == (int)bit);
            assert(ctzll((unsigned long long)v) == (int)bit);
            assert(clzl((unsigned long)v) == 63 - (int)bit);
            assert(clzll((unsigned long long)v) == 63 - (int)bit);
            assert(popl((unsigned long)v) == 1);
            assert(popll((unsigned long long)v) == 1);
        }

        // High-bit-only cases: CTZ=31/63, CLZ=0, popcount=1.
        check32(UINT32_C(0x80000000));
        assert(ctz32(UINT32_C(0x80000000)) == 31);
        assert(clz32(UINT32_C(0x80000000)) == 0);
        assert(pop32(UINT32_C(0x80000000)) == 1);
        check64(UINT64_C(0x8000000000000000));
        assert(ctzl((unsigned long)UINT64_C(0x8000000000000000)) == 63);
        assert(ctzll((unsigned long long)UINT64_C(0x8000000000000000)) == 63);
        assert(clzl((unsigned long)UINT64_C(0x8000000000000000)) == 0);
        assert(clzll((unsigned long long)UINT64_C(0x8000000000000000)) == 0);
        assert(popl((unsigned long)UINT64_C(0x8000000000000000)) == 1);
        assert(popll((unsigned long long)UINT64_C(0x8000000000000000)) == 1);

        // Selected even non-powers: never force the low bit to one.
        uint32_t even32[] = {
            2u, 6u, 12u, 24u, 0x30u, 0xf0u, 0x55555556u, 0xaaaaaaaaU,
            0xffff0000u, 0x7ffffffeu, 0xfffffffeu, 0x80000002u, 0x10000000u
        };
        for (unsigned i = 0; i < sizeof(even32)/sizeof(even32[0]); i++) {
            uint32_t v = even32[i];
            check32(v);
            assert((v & 1u) == 0);
            assert(ref_ctz32(v) != 0);
            assert(ctz32(v) == ref_ctz32(v));
        }
        uint64_t even64[] = {
            2ul, 6ul, 12ul, 24ul, 0x30ul, 0xf0ul,
            0x5555555555555556ul, 0xaaaaaaaaaaaaaaaaul,
            0xffff0000ffff0000ul, 0x7ffffffffffffffeul,
            0xfffffffffffffffeul, 0x8000000000000002ul, 0x0000000100000000ul
        };
        for (unsigned i = 0; i < sizeof(even64)/sizeof(even64[0]); i++) {
            uint64_t v = even64[i];
            check64(v);
            assert((v & 1ul) == 0);
            assert(ref_ctzl((unsigned long)v) != 0);
            assert(ref_ctzll((unsigned long long)v) != 0);
        }

        // Pseudo-random values retain both parities; zero samples are
        // replaced only inside the helper, never forced odd by generation.
        uint64_t x = 1;
        for (unsigned i = 0; i < 4096; i++) {
            x = x * 6364136223846793005ULL + 1442695040888963407ULL;
            uint32_t lo = (uint32_t)x;
            uint32_t hi = (uint32_t)(x >> 32);
            uint64_t mixed = x ^ (x >> 17) ^ (x << 13);
            check32(lo);
            check32(hi);
            check32(lo & ~UINT32_C(1));
            check64(mixed);
            check64(x >> 1);
            check64(mixed & ~UINT64_C(1));
        }

        // Operand side effects still happen exactly once in both families.
        unsigned long a = 2ul, b = a;
        assert(once_clz(&a) == ref_once_clz(&b) && a == b && a == 3ul);
        a = b = 0x8000000000000002ul;
        assert(once_ctz(&a) == ref_once_ctz(&b) && a == b && a == 0x8000000000000003ul);
        return 0;
    }
    "#);
    source
}

fn temp_case(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "minic-count-{label}-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    dir
}

#[test]
fn bit_count_widths_and_single_evaluation_match_gcc() {
    let source = bit_count_source("", false);
    let object = compile_source(&source).unwrap();
    let dir = temp_case("native");
    fs::write(dir.join("native.o"), object).unwrap();
    fs::write(dir.join("ref.c"), bit_count_source("ref_", false)).unwrap();
    fs::write(dir.join("oracle.c"), oracle_source()).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["-O2", "ref.c", "oracle.c", "native.o", "-o", "oracle"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("oracle")).output().unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn always_zero_ctz_candidate_is_rejected_by_bit_count_oracle() {
    let dir = temp_case("broken");
    fs::write(dir.join("ref.c"), bit_count_source("ref_", false)).unwrap();
    fs::write(dir.join("broken.c"), bit_count_source("", true)).unwrap();
    fs::write(dir.join("oracle.c"), oracle_source()).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["-O2", "ref.c", "broken.c", "oracle.c", "-o", "broken-oracle"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("broken-oracle")).output().unwrap();
    assert!(!run.status.success(),
        "an always-zero CTZ candidate must not pass the differential oracle");
    assert!(String::from_utf8_lossy(&run.stderr).contains("ctz32"),
        "unexpected broken-candidate failure: {}", String::from_utf8_lossy(&run.stderr));
    fs::remove_dir_all(dir).unwrap();
}
