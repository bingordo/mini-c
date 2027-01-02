//! Frontend-neutral source builtin contracts for C-family compilers.
//!
//! Keep recognition, arity and required constant-argument positions independent
//! of individual expression checking branches. A registered builtin is never
//! converted into an ordinary external C call merely because its IR lowering
//! has not been implemented. Frontend adapters may consume the same stable IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IntRank { Bool, Char, Short, Int, Long, LongLong }

/// Exact unsigned operand bit-count operation; zero is undefined for clz/ctz.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitCountKind { LeadingZero, TrailingZero, Population }

/// Source spelling for portable fixed-width bit manipulation. The native
/// adapter lowers these to target-neutral TypeId operations, never ISA names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitManipKind { Pdep, Pext, Bextr, Bzhi }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinId {
    Ctz32,
    BitCount(BitCountKind, IntRank),
    ByteSwap(u8),
    BitManip(BitManipKind, u8),
    Nan(u8),
    IsNan,
    IsInfSign,
    BuiltinVaStart,
    /// C23 `__builtin_c23_va_start(list[, last])`: GCC 15 `<stdarg.h>`
    /// expands `va_start` to this spelling when preprocessing for C23.
    /// It accepts the list operand alone or with the optional unevaluated
    /// last-parameter operand and checks exactly like `BuiltinVaStart`.
    BuiltinC23VaStart,
    BuiltinVaEnd,
    /// GNU `__builtin_va_copy(dest, src)`: copies one SysV `__va_list_tag`
    /// state. Both operands are checked as va_list pointers in any function.
    BuiltinVaCopy,
    AtomicLoadN,
    AtomicStoreN,
    AtomicExchangeN,
    AtomicFetchAdd,
    AtomicFetchSub,
    AtomicFetchAnd,
    AtomicFetchOr,
    AtomicFetchXor,
    AtomicCompareExchangeN,
    AtomicThreadFence,
    AtomicSignalFence,
    AtomicIsLockFree,
    Unreachable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoweringClass {
    /// Checked and implemented in the existing expression/backend path.
    IntegerCtz,
    IntegerBitCount,
    IntegerByteSwap,
    IntegerBitManip,
    FloatNan,
    FloatClassify,
    /// Source contract is recognized, but must not use generic call lowering.
    AtomicIrRequired,
    /// Variadic-frame setup/teardown is checked but requires explicit lowering.
    VarArgsIrRequired,
    /// Checked native capability query, not a memory operation.
    AtomicCapabilityQuery,
    /// Noreturn/unreachable control-flow terminator requiring explicit lowering.
    NoReturnIrRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinSpec {
    pub id: BuiltinId,
    pub name: &'static str,
    pub argument_count: usize,
    /// Index of a GNU C11 integer memory-order expression, when present.
    pub memory_order_argument: Option<usize>,
    pub failure_order_argument: Option<usize>,
    pub weak_argument: Option<usize>,
    pub lowering: LoweringClass,
}

const fn atomic(id: BuiltinId, name: &'static str, count: usize, order: usize,
    failure: Option<usize>, weak: Option<usize>) -> BuiltinSpec
{
    BuiltinSpec {
        id, name, argument_count: count, memory_order_argument: Some(order),
        failure_order_argument: failure, weak_argument: weak,
        lowering: LoweringClass::AtomicIrRequired,
    }
}

/// Fixed scalar-value spellings and signatures. By-address GNU spellings
/// share the same canonical operation IDs in ADDRESS_REGISTRY below.
pub const REGISTRY: [BuiltinSpec; 43] = [
    BuiltinSpec {
        id: BuiltinId::Ctz32, name: "__builtin_ctz", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::IntegerCtz,
    },
    BuiltinSpec {
        id: BuiltinId::ByteSwap(16), name: "__builtin_bswap16", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::IntegerByteSwap,
    },
    BuiltinSpec {
        id: BuiltinId::ByteSwap(32), name: "__builtin_bswap32", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::IntegerByteSwap,
    },
    BuiltinSpec {
        id: BuiltinId::ByteSwap(64), name: "__builtin_bswap64", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::IntegerByteSwap,
    },
    BuiltinSpec { id: BuiltinId::BitCount(BitCountKind::LeadingZero, IntRank::Int), name: "__builtin_clz", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitCount },
    BuiltinSpec { id: BuiltinId::BitCount(BitCountKind::LeadingZero, IntRank::Long), name: "__builtin_clzl", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitCount },
    BuiltinSpec { id: BuiltinId::BitCount(BitCountKind::LeadingZero, IntRank::LongLong), name: "__builtin_clzll", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitCount },
    BuiltinSpec { id: BuiltinId::BitCount(BitCountKind::TrailingZero, IntRank::Long), name: "__builtin_ctzl", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitCount },
    BuiltinSpec { id: BuiltinId::BitCount(BitCountKind::TrailingZero, IntRank::LongLong), name: "__builtin_ctzll", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitCount },
    BuiltinSpec { id: BuiltinId::BitCount(BitCountKind::Population, IntRank::Int), name: "__builtin_popcount", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitCount },
    BuiltinSpec { id: BuiltinId::BitCount(BitCountKind::Population, IntRank::Long), name: "__builtin_popcountl", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitCount },
    BuiltinSpec { id: BuiltinId::BitCount(BitCountKind::Population, IntRank::LongLong), name: "__builtin_popcountll", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitCount },
    BuiltinSpec { id: BuiltinId::BitManip(BitManipKind::Pdep, 32), name: "__builtin_pdep32", argument_count: 2,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitManip },
    BuiltinSpec { id: BuiltinId::BitManip(BitManipKind::Pdep, 64), name: "__builtin_pdep64", argument_count: 2,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitManip },
    BuiltinSpec { id: BuiltinId::BitManip(BitManipKind::Pext, 32), name: "__builtin_pext32", argument_count: 2,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitManip },
    BuiltinSpec { id: BuiltinId::BitManip(BitManipKind::Pext, 64), name: "__builtin_pext64", argument_count: 2,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitManip },
    BuiltinSpec { id: BuiltinId::BitManip(BitManipKind::Bextr, 32), name: "__builtin_bextr32", argument_count: 3,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitManip },
    BuiltinSpec { id: BuiltinId::BitManip(BitManipKind::Bextr, 64), name: "__builtin_bextr64", argument_count: 3,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitManip },
    BuiltinSpec { id: BuiltinId::BitManip(BitManipKind::Bzhi, 32), name: "__builtin_bzhi32", argument_count: 2,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitManip },
    BuiltinSpec { id: BuiltinId::BitManip(BitManipKind::Bzhi, 64), name: "__builtin_bzhi64", argument_count: 2,
        memory_order_argument: None, failure_order_argument: None, weak_argument: None, lowering: LoweringClass::IntegerBitManip },
    BuiltinSpec {
        id: BuiltinId::Nan(32), name: "__builtin_nanf", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::FloatNan,
    },
    BuiltinSpec {
        id: BuiltinId::Nan(64), name: "__builtin_nan", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::FloatNan,
    },
    BuiltinSpec {
        id: BuiltinId::IsNan, name: "__builtin_isnan", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::FloatClassify,
    },
    BuiltinSpec {
        id: BuiltinId::IsInfSign, name: "__builtin_isinf_sign", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::FloatClassify,
    },
    BuiltinSpec {
        id: BuiltinId::BuiltinVaStart, name: "__builtin_va_start", argument_count: 2,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::VarArgsIrRequired,
    },
    // C23 variadic startup. `argument_count` is the maximum arity: the
    // checker admits one or two source arguments (see sema), where the
    // optional second operand stays unevaluated like the GNU spelling.
    BuiltinSpec {
        id: BuiltinId::BuiltinC23VaStart, name: "__builtin_c23_va_start", argument_count: 2,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::VarArgsIrRequired,
    },
    BuiltinSpec {
        id: BuiltinId::BuiltinVaEnd, name: "__builtin_va_end", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::VarArgsIrRequired,
    },
    BuiltinSpec {
        id: BuiltinId::BuiltinVaCopy, name: "__builtin_va_copy", argument_count: 2,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::VarArgsIrRequired,
    },
    BuiltinSpec {
        id: BuiltinId::Unreachable, name: "__builtin_unreachable", argument_count: 0,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::NoReturnIrRequired,
    },
    atomic(BuiltinId::AtomicLoadN, "__atomic_load_n", 2, 1, None, None),
    atomic(BuiltinId::AtomicStoreN, "__atomic_store_n", 3, 2, None, None),
    atomic(BuiltinId::AtomicExchangeN, "__atomic_exchange_n", 3, 2, None, None),
    atomic(BuiltinId::AtomicFetchAdd, "__atomic_fetch_add", 3, 2, None, None),
    atomic(BuiltinId::AtomicFetchSub, "__atomic_fetch_sub", 3, 2, None, None),
    atomic(BuiltinId::AtomicFetchAnd, "__atomic_fetch_and", 3, 2, None, None),
    atomic(BuiltinId::AtomicFetchOr, "__atomic_fetch_or", 3, 2, None, None),
    atomic(BuiltinId::AtomicFetchXor, "__atomic_fetch_xor", 3, 2, None, None),
    atomic(BuiltinId::AtomicCompareExchangeN, "__atomic_compare_exchange_n",
        6, 4, Some(5), Some(3)),
    atomic(BuiltinId::AtomicThreadFence, "__atomic_thread_fence", 1, 0, None, None),
    atomic(BuiltinId::AtomicSignalFence, "__atomic_signal_fence", 1, 0, None, None),
    BuiltinSpec { id: BuiltinId::AtomicIsLockFree, name: "__atomic_c11_is_lock_free", argument_count: 1,
        memory_order_argument: None, failure_order_argument: None,
        weak_argument: None, lowering: LoweringClass::AtomicCapabilityQuery },
    // C11 header aliases are canonicalized to the same checked raw operation.
    atomic(BuiltinId::AtomicFetchAdd, "__atomic_c11_fetch_add", 3, 2, None, None),
    atomic(BuiltinId::AtomicFetchSub, "__atomic_c11_fetch_sub", 3, 2, None, None),
];

/// Independent source C11 order oracle used before backend IR construction.
/// Validity deliberately does not depend on compiler-ir, preserving frontend
/// layering; compiler-ci tests the two registries against one another.
pub fn valid_atomic_orders(id: BuiltinId, success: u8, failure: Option<u8>) -> bool {
    if success > 5 { return false; }
    match id {
        BuiltinId::Ctz32 | BuiltinId::ByteSwap(_) | BuiltinId::BitCount(..) | BuiltinId::BitManip(..) | BuiltinId::Nan(_) | BuiltinId::IsNan | BuiltinId::IsInfSign | BuiltinId::BuiltinVaStart | BuiltinId::BuiltinC23VaStart | BuiltinId::BuiltinVaEnd | BuiltinId::BuiltinVaCopy | BuiltinId::Unreachable | BuiltinId::AtomicIsLockFree => false,
        BuiltinId::AtomicLoadN => failure.is_none() && matches!(success, 0|1|2|5),
        BuiltinId::AtomicStoreN => failure.is_none() && matches!(success, 0|3|5),
        BuiltinId::AtomicCompareExchangeN => {
            let Some(failure) = failure else { return false };
            match success {
                0 => failure == 0,
                1 => matches!(failure, 0|1),
                2 => matches!(failure, 0..=2),
                3 => failure == 0,
                4 => matches!(failure, 0..=2),
                5 => matches!(failure, 0|1|2|5),
                _ => false,
            }
        }
        _ => failure.is_none(),
    }
}

/// Scalar by-address forms have different source arity but identical atomic
/// memory semantics. The checker normalizes their ordinary input/output
/// accesses before constructing the canonical atomic operation.
pub const ADDRESS_REGISTRY: [BuiltinSpec; 4] = [
    atomic(BuiltinId::AtomicLoadN, "__atomic_load", 3, 2, None, None),
    atomic(BuiltinId::AtomicStoreN, "__atomic_store", 3, 2, None, None),
    atomic(BuiltinId::AtomicExchangeN, "__atomic_exchange", 4, 3, None, None),
    atomic(BuiltinId::AtomicCompareExchangeN, "__atomic_compare_exchange", 6, 4, Some(5), Some(3)),
];

pub fn lookup(name: &str) -> Option<&'static BuiltinSpec> {
    lookup_with(name, |_| {})
}

/// Registry lookup with a no-op probe in production. Keeping the probe
/// generic lets tests prove non-reserved names never inspect registry entries
/// without adding mutable global state or runtime overhead.
fn lookup_with<F: FnMut(&BuiltinSpec)>(
    name: &str,
    mut inspect: F,
) -> Option<&'static BuiltinSpec> {
    if !reserved_name(name) {
        return None;
    }
    for entry in REGISTRY.iter().chain(ADDRESS_REGISTRY.iter()) {
        inspect(entry);
        if entry.name == name {
            return Some(entry);
        }
    }
    None
}

/// Unknown compiler-reserved builtin spellings must be diagnosed rather than
/// routed to the ordinary unresolved/external function call path.
pub fn reserved_name(name: &str) -> bool {
    name.starts_with("__builtin_") || name.starts_with("__atomic_")
        || name.starts_with("__sync_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn memory_order_matrix_rejects_out_of_range_and_wrong_failure_shapes() {
        // The source checker must reject invalid order encodings before any
        // target-specific legalization or native code generation is attempted.
        for spec in REGISTRY.into_iter().chain(ADDRESS_REGISTRY) {
            if spec.lowering != LoweringClass::AtomicIrRequired {
                continue;
            }
            for success in 0..=u8::MAX {
                if success > 5 {
                    assert!(!valid_atomic_orders(spec.id, success, None),
                        "{} accepted invalid order {success}", spec.name);
                    assert!(!valid_atomic_orders(spec.id, success, Some(0)),
                        "{} accepted invalid success order {success}", spec.name);
                }
            }
            if spec.id == BuiltinId::AtomicCompareExchangeN {
                for success in 0..=5 {
                    assert!(!valid_atomic_orders(spec.id, success, None),
                        "CAS accepted a missing failure order");
                    for failure in 6..=u8::MAX {
                        assert!(!valid_atomic_orders(spec.id, success, Some(failure)),
                            "CAS accepted invalid failure order {failure}");
                    }
                }
            } else {
                for success in 0..=5 {
                    assert!(!valid_atomic_orders(spec.id, success, Some(0)),
                        "{} accepted unexpected failure order", spec.name);
                }
            }
        }
    }

    #[test]
    fn registry_is_unique_and_has_bounded_order_operand_indices() {
        let mut names = HashSet::new();
        for spec in REGISTRY.into_iter().chain(ADDRESS_REGISTRY) {
            assert!(names.insert(spec.name), "duplicate builtin {}", spec.name);
            assert!(reserved_name(spec.name), "{} is not reserved", spec.name);
            assert_eq!(lookup(spec.name), Some(&spec));
            assert!(spec.argument_count > 0 || spec.id == BuiltinId::Unreachable);
            for index in [spec.memory_order_argument, spec.failure_order_argument,
                spec.weak_argument].into_iter().flatten()
            {
                assert!(index < spec.argument_count);
            }
            if matches!(spec.lowering, LoweringClass::IntegerCtz) {
                assert_eq!(spec.id, BuiltinId::Ctz32);
                assert_eq!(spec.argument_count, 1);
                assert_eq!(spec.memory_order_argument, None);
            } else if let BuiltinId::BitCount(..)=spec.id {
                assert_eq!(spec.argument_count,1);
                assert_eq!(spec.memory_order_argument,None);
            } else if let BuiltinId::BitManip(kind,bits)=spec.id {
                assert!(matches!(bits,32|64));
                assert_eq!(spec.lowering,LoweringClass::IntegerBitManip);
                assert_eq!(spec.argument_count,if kind==BitManipKind::Bextr {3}else{2});
                assert_eq!(spec.memory_order_argument,None);
            } else if let BuiltinId::Nan(bits)=spec.id {
                assert!(matches!(bits,32|64));
                assert_eq!(spec.argument_count,1);
                assert_eq!(spec.lowering,LoweringClass::FloatNan);
            } else if let BuiltinId::IsInfSign=spec.id {
                assert_eq!(spec.argument_count,1);
                assert_eq!(spec.lowering,LoweringClass::FloatClassify);
            } else if let BuiltinId::IsNan=spec.id {
                assert_eq!(spec.argument_count,1);
                assert_eq!(spec.lowering,LoweringClass::FloatClassify);
            } else if let BuiltinId::ByteSwap(bits)=spec.id {
                assert!(matches!(bits,16|32|64));
                assert_eq!(spec.argument_count,1);
                assert_eq!(spec.memory_order_argument,None);
            } else if spec.id==BuiltinId::BuiltinVaStart {
                assert_eq!(spec.argument_count,2);
                assert_eq!(spec.memory_order_argument,None);
                assert_eq!(spec.lowering,LoweringClass::VarArgsIrRequired);
            } else if spec.id==BuiltinId::BuiltinC23VaStart {
                // Maximum arity is two; sema additionally admits the C23
                // single-operand form for this id only.
                assert_eq!(spec.name,"__builtin_c23_va_start");
                assert_eq!(spec.argument_count,2);
                assert_eq!(spec.memory_order_argument,None);
                assert_eq!(spec.lowering,LoweringClass::VarArgsIrRequired);
            } else if spec.id==BuiltinId::BuiltinVaEnd {
                assert_eq!(spec.argument_count,1);
                assert_eq!(spec.memory_order_argument,None);
                assert_eq!(spec.lowering,LoweringClass::VarArgsIrRequired);
            } else if spec.id==BuiltinId::BuiltinVaCopy {
                assert_eq!(spec.argument_count,2);
                assert_eq!(spec.memory_order_argument,None);
                assert_eq!(spec.lowering,LoweringClass::VarArgsIrRequired);
            } else if spec.id==BuiltinId::Unreachable {
                assert_eq!(spec.argument_count,0);
                assert_eq!(spec.memory_order_argument,None);
                assert_eq!(spec.lowering,LoweringClass::NoReturnIrRequired);
            } else if spec.id==BuiltinId::AtomicIsLockFree {
                assert_eq!(spec.argument_count,1);
                assert_eq!(spec.memory_order_argument,None);
                assert_eq!(spec.lowering,LoweringClass::AtomicCapabilityQuery);
            } else {
                assert!(spec.name.starts_with("__atomic_"));
                assert!(spec.memory_order_argument.is_some());
            }
        }
        for name in ["__atomic_unknown", "__sync_fetch_and_add", "__builtin_fake"] {
            assert!(reserved_name(name));
            assert!(lookup(name).is_none());
        }
        assert!(!reserved_name("user_function"));
    }

    #[test]
    fn ordinary_names_bypass_registry_entries() {
        for name in [
            "user_function", "main", "printf", "callee", "__builtin", "__atomic",
            "__sync", "__builtinX", "__atomicX", "__syncX", "",
        ] {
            let mut visits = 0;
            assert!(!reserved_name(name), "{name}");
            assert!(lookup_with(name, |_| visits += 1).is_none(), "{name}");
            assert_eq!(visits, 0, "{name} inspected registry entries");
        }
        for name in ["__builtin_ctz", "__atomic_load", "__builtin_fake", "__sync_fetch_and_add"] {
            let mut visits = 0;
            let found = lookup_with(name, |_| visits += 1);
            assert!(visits > 0, "{name} must consult the registry");
            assert_eq!(found.is_some(), lookup(name).is_some(), "{name}");
        }
    }
}

pub mod runtime;
