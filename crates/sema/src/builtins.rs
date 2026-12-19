//! Mini-C adapter for shared source builtin contracts.
pub use c_builtin_contracts::*;

/// Generic GNU checked arithmetic and fixed-signature aliases. The generic
/// form preserves the source operand types; fixed aliases convert both
/// operands to the specified type before performing the checked operation.
pub fn overflow_builtin(name: &str) -> Option<(mini_c_syntax::ast::BinOp, Option<(crate::IntRank, bool)>)> {
    use mini_c_syntax::ast::BinOp::{Add, Sub, Mul};
    use crate::IntRank::{Int, Long, LongLong};
    let suffix = name.strip_prefix("__builtin_")?.strip_suffix("_overflow")?;
    let (op, fixed) = match suffix {
        "add" => (Add, None), "sub" => (Sub, None), "mul" => (Mul, None),
        "sadd" => (Add, Some((Int, false))), "uadd" => (Add, Some((Int, true))),
        "ssub" => (Sub, Some((Int, false))), "usub" => (Sub, Some((Int, true))),
        "smul" => (Mul, Some((Int, false))), "umul" => (Mul, Some((Int, true))),
        "saddl" => (Add, Some((Long, false))), "uaddl" => (Add, Some((Long, true))),
        "ssubl" => (Sub, Some((Long, false))), "usubl" => (Sub, Some((Long, true))),
        "smull" => (Mul, Some((Long, false))), "umull" => (Mul, Some((Long, true))),
        "saddll" => (Add, Some((LongLong, false))), "uaddll" => (Add, Some((LongLong, true))),
        "ssubll" => (Sub, Some((LongLong, false))), "usubll" => (Sub, Some((LongLong, true))),
        "smulll" => (Mul, Some((LongLong, false))), "umulll" => (Mul, Some((LongLong, true))),
        _ => return None,
    };
    Some((op, fixed))
}

