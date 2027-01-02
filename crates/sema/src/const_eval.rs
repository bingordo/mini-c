//! Evaluate checked integer constant expressions using the caller's target model.
//! This is for initializer constraints, not runtime evaluation or optimization.
use crate::types::{CType, IntRank, Target};
use crate::{CheckedExpr, CheckedExprKind};
use mini_c_syntax::ast::{BinOp, FloatRank, UnOp};

fn normalize(value: i128, ty: &CType, target: Target) -> Result<i128, &'static str> {
    let CType::Integer { rank, unsigned } = ty else {
        return Err("not an integer constant expression");
    };
    if *rank == IntRank::Bool {
        return Ok(i128::from(value != 0));
    }
    let bits = target.bits(*rank);
    let modulus = 1i128 << bits;
    let upper = if *unsigned { modulus - 1 } else { (modulus >> 1) - 1 };
    let lower = if *unsigned { 0 } else { -(modulus >> 1) };
    if (lower..=upper).contains(&value) {
        Ok(value)
    } else if *unsigned {
        Ok(value.rem_euclid(modulus))
    } else {
        // Conversion to a signed type outside its range is implementation
        // defined. Model the selected target's two's-complement truncation.
        let v = value.rem_euclid(modulus);
        Ok(if v > upper { v - modulus } else { v })
    }
}

fn bounded_arithmetic(value: i128, ty: &CType, target: Target) -> Result<i128, &'static str> {
    let CType::Integer { rank, unsigned } = ty else {
        return Err("arithmetic requires an integer type");
    };
    if !*unsigned {
        let bits = target.bits(*rank);
        let bound = 1i128 << (bits - 1);
        if !(-bound..bound).contains(&value) {
            return Err("signed integer overflow in constant expression");
        }
    }
    normalize(value, ty, target)
}


/// Decompose a checked constant address into a storage root and a signed
/// byte displacement. The caller must validate that the root has static
/// storage duration; no loads or runtime indices are evaluated here.
/// Pointer casts affect subsequent arithmetic through the checked pointee
/// type, not the underlying object's identity.
pub fn static_address(expr: &CheckedExpr, target: Target) -> Option<(&CheckedExpr, i64)> {
    fn lvalue(expr: &CheckedExpr, target: Target) -> Option<(&CheckedExpr, i64)> {
        match &expr.kind {
            CheckedExprKind::Name(_) | CheckedExprKind::StringLiteral(_) |
            CheckedExprKind::StaticCompoundLiteral { .. } => Some((expr, 0)),
            CheckedExprKind::Member(base, offset) => {
                let (root, addend) = lvalue(base, target)?;
                Some((root, addend.checked_add(i64::try_from(*offset).ok()?)?))
            }
            CheckedExprKind::Unary(UnOp::Deref, pointer) => static_address(pointer, target),
            _ => None,
        }
    }
    match &expr.kind {
        CheckedExprKind::Unary(UnOp::Address, inner) |
        CheckedExprKind::ArrayDecay(inner) => lvalue(inner, target),
        CheckedExprKind::Convert(inner)
            if matches!(expr.ty.unqualified(), CType::Pointer(_))
                && matches!(inner.ty.unqualified(), CType::Pointer(_)) =>
            static_address(inner, target),
        CheckedExprKind::Binary(op @ (BinOp::Add | BinOp::Sub), pointer, index) => {
            let CType::Pointer(element) = pointer.ty.unqualified() else { return None; };
            if !index.ty.is_integer() { return None; }
            let (root, addend) = static_address(pointer, target)?;
            let stride = i128::from(element.size_bytes(target)?);
            let offset = evaluate(index, target).ok()?.checked_mul(stride)?;
            let offset = if *op == BinOp::Sub { offset.checked_neg()? } else { offset };
            Some((root, i64::try_from(i128::from(addend).checked_add(offset)?).ok()?))
        }
        _ if expr.ty.is_array() || expr.category == crate::Category::Function =>
            lvalue(expr, target),
        _ => None,
    }
}

/// Decompose an integer static initializer that preserves a pointer-sized
/// symbolic address. This is deliberately separate from integer constant
/// evaluation: a relocation is not a numerical constant or an array bound.
/// Only full-width conversions and addition/subtraction of integer constants
/// are representable by the existing symbol-plus-addend data relocation.
pub fn static_integer_address(expr: &CheckedExpr, target: Target) -> Option<(&CheckedExpr, i64)> {
    let CType::Integer { rank, .. } = expr.ty.unqualified() else { return None; };
    if *rank == IntRank::Bool || target.bits(*rank) != target.pointer_bits { return None; }
    match &expr.kind {
        CheckedExprKind::Convert(inner) => {
            if matches!(inner.ty.unqualified(), CType::Pointer(_)) {
                static_address(inner, target)
            } else {
                static_integer_address(inner, target)
            }
        }
        CheckedExprKind::Binary(op @ (BinOp::Add | BinOp::Sub), lhs, rhs) => {
            if let Some((root, addend)) = static_integer_address(lhs, target) {
                let constant = evaluate(rhs, target).ok()?;
                let delta = if *op == BinOp::Sub { constant.checked_neg()? } else { constant };
                return Some((root, i64::try_from(i128::from(addend).checked_add(delta)?).ok()?));
            }
            if *op == BinOp::Add {
                let (root, addend) = static_integer_address(rhs, target)?;
                let delta = evaluate(lhs, target).ok()?;
                return Some((root, i64::try_from(i128::from(addend).checked_add(delta)?).ok()?));
            }
            None
        }
        _ => None,
    }
}

fn convert_float_to_integer(value: f64, dest: &CType, target: Target)
    -> Result<i128, &'static str>
{
    let CType::Integer { rank, unsigned } = dest.unqualified() else {
        return Err("not an integer destination");
    };
    if !value.is_finite() {
        return Err("non-finite floating constant in integer constant expression");
    }
    if *rank == IntRank::Bool { return Ok(i128::from(value != 0.0)); }
    let truncated = value.trunc();
    let bits = target.bits(*rank);
    if *unsigned {
        let limit = if bits == 128 { u128::MAX } else { (1u128 << bits) - 1 };
        if truncated < 0.0 || truncated > limit as f64 {
            return Err("floating constant outside destination unsigned range");
        }
        Ok(truncated as u128 as i128)
    } else {
        let bound = 1i128 << (bits - 1);
        if truncated < -(bound as f64) || truncated > (bound - 1) as f64 {
            return Err("floating constant outside destination signed range");
        }
        Ok(truncated as i128)
    }
}

/// C99/C11 6.6p6 permits a floating constant as the immediate operand of a
/// cast in an integer constant expression. Evaluate exactly that shape; a
/// general floating expression is still not an integer constant expression.
fn immediate_float_cast(inner: &CheckedExpr, dest: &CType, target: Target)
    -> Result<Option<i128>, &'static str>
{
    let CheckedExprKind::FloatLiteral(text) = &inner.kind else { return Ok(None); };
    if !matches!(dest.unqualified(), CType::Integer { .. }) { return Ok(None); }
    let value = match inner.ty.unqualified() {
        CType::Floating(FloatRank::Float) => f64::from(f32::from_bits(
            crate::float_literal::binary32_bits(text)
                .map_err(|_| "invalid binary32 floating constant")?)),
        CType::Floating(FloatRank::Double) => f64::from_bits(
            crate::float_literal::binary64_bits(text)
                .map_err(|_| "invalid binary64 floating constant")?),
        _ => return Err("extended floating constant in integer constant expression is unsupported"),
    };
    convert_float_to_integer(value, dest, target).map(Some)
}


/// Evaluate binary32/binary64 static arithmetic initializers separately from
/// integer constant expressions (which have stricter C operand constraints).
pub fn evaluate_float(expr: &CheckedExpr, target: Target) -> Result<f64, &'static str> {
    let rank = match expr.ty.unqualified() {
        CType::Floating(rank @ (FloatRank::Float | FloatRank::Double)) => rank,
        _ => return Err("unsupported floating initializer type"),
    };
    let value = match &expr.kind {
        CheckedExprKind::FloatLiteral(text) => match rank {
            FloatRank::Float => f64::from(f32::from_bits(crate::float_literal::binary32_bits(text)
                .map_err(|_| "invalid binary32 constant")?)),
            _ => f64::from_bits(crate::float_literal::binary64_bits(text)
                .map_err(|_| "invalid binary64 constant")?),
        },
        CheckedExprKind::Convert(inner) if inner.ty.is_integer() => {
            let v = evaluate(inner, target)?;
            if *rank == FloatRank::Float { f64::from(v as f32) } else { v as f64 }
        }
        CheckedExprKind::Convert(inner) => evaluate_float(inner, target)?,
        CheckedExprKind::Unary(UnOp::Plus, inner) => evaluate_float(inner, target)?,
        CheckedExprKind::Unary(UnOp::Neg, inner) => -evaluate_float(inner, target)?,
        CheckedExprKind::Conditional(cond, yes, no) => {
            evaluate_float(if evaluate(cond, target)? != 0 { yes } else { no }, target)?
        }
        CheckedExprKind::Binary(op, lhs, rhs) => {
            let a = evaluate_float(lhs, target)?;
            let b = evaluate_float(rhs, target)?;
            if *rank == FloatRank::Float {
                let (a,b) = (a as f32,b as f32);
                f64::from(match op {
                    BinOp::Add => a+b, BinOp::Sub => a-b, BinOp::Mul => a*b,
                    BinOp::Div if b != 0.0 => a/b,
                    _ => return Err("unsupported floating constant operation"),
                })
            } else {
                match op {
                    BinOp::Add => a+b, BinOp::Sub => a-b, BinOp::Mul => a*b,
                    BinOp::Div if b != 0.0 => a/b,
                    _ => return Err("unsupported floating constant operation"),
                }
            }
        }
        _ => return Err("not a supported floating constant expression"),
    };
    let value = if *rank == FloatRank::Float { f64::from(value as f32) } else { value };
    if !value.is_finite() { return Err("non-finite floating initializer"); }
    Ok(value)
}

/// Typed result of a C arithmetic constant expression before any
/// destination conversion. Used by static-initializer validation and static
/// data emission; integer constant expression callers keep using `evaluate`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScalarConstant {
    Integer(i128),
    Float(f64),
}

fn decode_float_literal(text: &str, rank: FloatRank) -> Result<f64, &'static str> {
    match rank {
        FloatRank::Float => Ok(f64::from(f32::from_bits(
            crate::float_literal::binary32_bits(text)
                .map_err(|_| "invalid binary32 constant")?))),
        FloatRank::Double => Ok(f64::from_bits(
            crate::float_literal::binary64_bits(text)
                .map_err(|_| "invalid binary64 constant")?)),
        _ => Err("unsupported floating initializer type"),
    }
}

fn checked_float_value(value: f64, rank: FloatRank) -> Result<f64, &'static str> {
    let value = if rank == FloatRank::Float { f64::from(value as f32) } else { value };
    if !value.is_finite() {
        return Err("non-finite floating initializer");
    }
    Ok(value)
}

fn floating_rank(ty: &CType) -> Result<FloatRank, &'static str> {
    match ty.unqualified() {
        CType::Floating(rank @ (FloatRank::Float | FloatRank::Double)) => Ok(*rank),
        CType::Floating(_) => Err("unsupported floating initializer type"),
        _ => Err("not an arithmetic constant expression"),
    }
}

fn convert_scalar(
    value: ScalarConstant, dest: &CType, target: Target,
) -> Result<ScalarConstant, &'static str> {
    match dest.unqualified() {
        CType::Integer { .. } => match value {
            ScalarConstant::Integer(value) =>
                normalize(value, dest, target).map(ScalarConstant::Integer),
            ScalarConstant::Float(value) =>
                convert_float_to_integer(value, dest, target).map(ScalarConstant::Integer),
        },
        CType::Floating(rank @ (FloatRank::Float | FloatRank::Double)) => match value {
            ScalarConstant::Integer(value) => {
                let converted = if *rank == FloatRank::Float {
                    f64::from(value as f32)
                } else { value as f64 };
                checked_float_value(converted, *rank).map(ScalarConstant::Float)
            }
            ScalarConstant::Float(value) =>
                checked_float_value(value, *rank).map(ScalarConstant::Float),
        },
        CType::Floating(_) => Err("unsupported floating initializer type"),
        _ => Err("not an arithmetic constant expression"),
    }
}

fn integer_unary(op: UnOp, value: i128, ty: &CType, target: Target)
    -> Result<i128, &'static str>
{
    match op {
        UnOp::Plus => Ok(value),
        UnOp::Neg => {
            let negated = value.checked_neg().ok_or("signed integer overflow in constant expression")?;
            bounded_arithmetic(negated, ty, target)
        }
        UnOp::Not => Ok(i128::from(value == 0)),
        UnOp::BitNot => normalize(!value, ty, target),
        UnOp::Deref | UnOp::Address => Err("not an integer constant expression"),
    }
}

fn integer_binary(
    op: BinOp, a: i128, b: i128, ty: &CType, target: Target,
) -> Result<i128, &'static str> {
    if matches!(op, BinOp::Shl | BinOp::Shr) {
        let CType::Integer { rank, unsigned } = ty.unqualified() else {
            return Err("shift requires integer type");
        };
        let width = target.bits(*rank);
        if b < 0 || b >= i128::from(width) {
            return Err("shift count out of range in constant expression");
        }
        let count = u32::try_from(b).map_err(|_| "shift count out of range")?;
        return match op {
            BinOp::Shl => {
                if !*unsigned && a < 0 {
                    return Err("left shift of negative signed integer");
                }
                let shifted = a.checked_shl(count).ok_or("invalid left shift")?;
                if *unsigned {
                    normalize(shifted, ty, target)
                } else {
                    bounded_arithmetic(shifted, ty, target)
                }
            }
            BinOp::Shr => normalize(a >> count, ty, target),
            _ => unreachable!(),
        };
    }
    let result = match op {
        BinOp::Add => a.checked_add(b),
        BinOp::Sub => a.checked_sub(b),
        BinOp::Mul => a.checked_mul(b),
        BinOp::Div => a.checked_div(b),
        BinOp::Mod => a.checked_rem(b),
        BinOp::Eq => return Ok(i128::from(a == b)),
        BinOp::Ne => return Ok(i128::from(a != b)),
        BinOp::Lt => return Ok(i128::from(a < b)),
        BinOp::Le => return Ok(i128::from(a <= b)),
        BinOp::Gt => return Ok(i128::from(a > b)),
        BinOp::Ge => return Ok(i128::from(a >= b)),
        BinOp::BitAnd => return normalize(a & b, ty, target),
        BinOp::BitOr => return normalize(a | b, ty, target),
        BinOp::BitXor => return normalize(a ^ b, ty, target),
        BinOp::And => return Ok(i128::from(a != 0 && b != 0)),
        BinOp::Or => return Ok(i128::from(a != 0 || b != 0)),
        BinOp::Shl | BinOp::Shr => unreachable!(),
    };
    let result = result.ok_or("integer constant expression divides by zero or overflows")?;
    bounded_arithmetic(result, ty, target)
}

fn float_binary(op: BinOp, a: f64, b: f64, rank: FloatRank)
    -> Result<f64, &'static str>
{
    let value = if rank == FloatRank::Float {
        let (a, b) = (a as f32, b as f32);
        f64::from(match op {
            BinOp::Add => a + b, BinOp::Sub => a - b, BinOp::Mul => a * b,
            BinOp::Div if b != 0.0 => a / b,
            _ => return Err("unsupported floating constant operation"),
        })
    } else {
        match op {
            BinOp::Add => a + b, BinOp::Sub => a - b, BinOp::Mul => a * b,
            BinOp::Div if b != 0.0 => a / b,
            _ => return Err("unsupported floating constant operation"),
        }
    };
    checked_float_value(value, rank)
}

fn truthy(value: ScalarConstant) -> bool {
    match value {
        ScalarConstant::Integer(value) => value != 0,
        ScalarConstant::Float(value) => value != 0.0,
    }
}

fn evaluate_scalar_inner(expr: &CheckedExpr, target: Target)
    -> Result<ScalarConstant, &'static str>
{
    match &expr.kind {
        CheckedExprKind::FloatLiteral(text) => {
            let rank = floating_rank(&expr.ty)?;
            let value = decode_float_literal(text, rank)?;
            checked_float_value(value, rank).map(ScalarConstant::Float)
        }
        CheckedExprKind::Literal(_) | CheckedExprKind::EnumConstant(_) |
        CheckedExprKind::BuiltinBitCount(..) | CheckedExprKind::BuiltinByteSwap(..) =>
            evaluate(expr, target).map(ScalarConstant::Integer),
        CheckedExprKind::Convert(inner) => {
            let value = evaluate_scalar_inner(inner, target)?;
            convert_scalar(value, &expr.ty, target)
        }
        CheckedExprKind::Unary(op, inner) => {
            let value = evaluate_scalar_inner(inner, target)?;
            match op {
                UnOp::Plus => match value {
                    ScalarConstant::Integer(value) => Ok(ScalarConstant::Integer(value)),
                    ScalarConstant::Float(value) =>
                        checked_float_value(value, floating_rank(&expr.ty)?)
                            .map(ScalarConstant::Float),
                },
                UnOp::Neg => match value {
                    ScalarConstant::Integer(value) =>
                        integer_unary(UnOp::Neg, value, &expr.ty, target)
                            .map(ScalarConstant::Integer),
                    ScalarConstant::Float(value) =>
                        checked_float_value(-value, floating_rank(&expr.ty)?)
                            .map(ScalarConstant::Float),
                },
                UnOp::Not => Ok(ScalarConstant::Integer(match value {
                    ScalarConstant::Integer(value) => i128::from(value == 0),
                    ScalarConstant::Float(value) => i128::from(value == 0.0),
                })),
                UnOp::BitNot => match value {
                    ScalarConstant::Integer(value) =>
                        integer_unary(UnOp::BitNot, value, &expr.ty, target)
                            .map(ScalarConstant::Integer),
                    ScalarConstant::Float(_) => Err("not an arithmetic constant expression"),
                },
                UnOp::Deref | UnOp::Address => Err("not an arithmetic constant expression"),
            }
        }
        CheckedExprKind::Conditional(condition, yes, no) => {
            let condition = evaluate_scalar_inner(condition, target)?;
            evaluate_scalar_inner(if truthy(condition) { yes } else { no }, target)
        }
        CheckedExprKind::Binary(op, lhs, rhs) => {
            let left = evaluate_scalar_inner(lhs, target)?;
            if matches!(op, BinOp::And | BinOp::Or) {
                if (matches!(op, BinOp::And) && !truthy(left))
                    || (matches!(op, BinOp::Or) && truthy(left))
                {
                    return Ok(ScalarConstant::Integer(i128::from(matches!(op, BinOp::Or))));
                }
                let right = evaluate_scalar_inner(rhs, target)?;
                return Ok(ScalarConstant::Integer(i128::from(truthy(right))));
            }
            let right = evaluate_scalar_inner(rhs, target)?;
            match (left, right) {
                (ScalarConstant::Integer(a), ScalarConstant::Integer(b)) =>
                    integer_binary(*op, a, b, &expr.ty, target)
                        .map(ScalarConstant::Integer),
                (ScalarConstant::Float(a), ScalarConstant::Float(b)) => match op {
                    BinOp::Eq => Ok(ScalarConstant::Integer(i128::from(a == b))),
                    BinOp::Ne => Ok(ScalarConstant::Integer(i128::from(a != b))),
                    BinOp::Lt => Ok(ScalarConstant::Integer(i128::from(a < b))),
                    BinOp::Le => Ok(ScalarConstant::Integer(i128::from(a <= b))),
                    BinOp::Gt => Ok(ScalarConstant::Integer(i128::from(a > b))),
                    BinOp::Ge => Ok(ScalarConstant::Integer(i128::from(a >= b))),
                    _ => float_binary(*op, a, b, floating_rank(lhs.ty.unqualified())?)
                        .map(ScalarConstant::Float),
                },
                _ => Err("not an arithmetic constant expression"),
            }
        }
        _ => Err("not an arithmetic constant expression"),
    }
}

/// Evaluate an arithmetic constant expression at its checked operand types.
pub fn evaluate_arithmetic(expr: &CheckedExpr, target: Target)
    -> Result<ScalarConstant, &'static str>
{
    evaluate_scalar_inner(expr, target)
}

/// Evaluate an arithmetic constant expression and apply the C assignment
/// conversion to its destination scalar type.
pub fn evaluate_arithmetic_as(expr: &CheckedExpr, ty: &CType, target: Target)
    -> Result<ScalarConstant, &'static str>
{
    let value = evaluate_arithmetic(expr, target)?;
    convert_scalar(value, ty, target)
}

pub fn evaluate(expr: &CheckedExpr, target: Target) -> Result<i128, &'static str> {
    match &expr.kind {
        CheckedExprKind::Literal(value) => {
            let CType::Integer { rank, unsigned } = expr.ty.unqualified() else {
                return Err("integer literal requires an integer type");
            };
            if *rank == IntRank::Bool {
                if *value > 1 { return Err("integer literal exceeds its checked type"); }
            } else {
                let bits = target.bits(*rank);
                let max = if *unsigned {
                    (1u128 << bits) - 1
                } else {
                    (1u128 << (bits - 1)) - 1
                };
                if u128::from(*value) > max {
                    return Err("integer literal exceeds its checked type");
                }
            }
            Ok(i128::from(*value))
        }
        CheckedExprKind::FloatLiteral(_) => Err("not an integer constant expression"),
        CheckedExprKind::EnumConstant(value) => Ok(*value),
        CheckedExprKind::BuiltinBitCount(kind,inner) => {
            use crate::builtins::BitCountKind::*;
            let v=evaluate(inner,target)?;
            let CType::Integer{rank,..}=inner.ty.unqualified() else {return Err("invalid bit count operand");};
            let bits=target.bits(*rank);
            if !matches!(bits,32|64) {return Err("unsupported bit count width");}
            let v=(v as u64) & (u64::MAX >> (64-bits));
            if v==0 && *kind!=Population {return Err("zero operand in clz/ctz");}
            Ok(i128::from(match kind {
                LeadingZero => v.leading_zeros() - (64-u32::from(bits)),
                TrailingZero => v.trailing_zeros(),
                Population => v.count_ones(),
            }))
        }
        CheckedExprKind::BuiltinByteSwap(bits,inner) => {
            let v=evaluate(inner,target)?;
            Ok(match bits {
                16=>i128::from((v as u16).swap_bytes()),
                32=>i128::from((v as u32).swap_bytes()),
                64=>i128::from((v as u64).swap_bytes()),
                _=>return Err("invalid checked byte-swap width"),
            })
        }
        CheckedExprKind::Convert(inner) => {
            let value = match immediate_float_cast(inner, &expr.ty, target)? {
                Some(value) => value,
                None => evaluate(inner, target)?,
            };
            normalize(value, &expr.ty, target)
        }
        CheckedExprKind::Unary(op, inner) => {
            let value = evaluate(inner, target)?;
            match op {
                UnOp::Plus => Ok(value),
                UnOp::Neg => {
                    let negated = value.checked_neg().ok_or("signed integer overflow in constant expression")?;
                    bounded_arithmetic(negated, &expr.ty, target)
                }
                UnOp::Not => Ok(i128::from(value == 0)),
                UnOp::BitNot => normalize(!value, &expr.ty, target),
                UnOp::Deref | UnOp::Address => Err("not an integer constant expression"),
            }
        }
        CheckedExprKind::Conditional(condition, yes, no) => {
            // Only the selected arm contributes to an integer constant
            // expression; unselected division by zero must not be evaluated.
            if evaluate(condition, target)? != 0 {
                evaluate(yes, target)
            } else {
                evaluate(no, target)
            }
        }
        CheckedExprKind::Binary(op, lhs, rhs) => {
            let a = evaluate(lhs, target)?;
            // Respect C short-circuit semantics even in constant expressions.
            match op {
                BinOp::And if a == 0 => return Ok(0),
                BinOp::Or if a != 0 => return Ok(1),
                _ => {}
            }
            let b = evaluate(rhs, target)?;
            if matches!(op, BinOp::Shl | BinOp::Shr) {
                let CType::Integer { rank, unsigned } = &expr.ty else {
                    return Err("shift requires integer type");
                };
                let width = target.bits(*rank);
                // Negative and >=-width counts have undefined behavior in C.
                if b < 0 || b >= i128::from(width) {
                    return Err("shift count out of range in constant expression");
                }
                let count = u32::try_from(b).map_err(|_| "shift count out of range")?;
                return match op {
                    BinOp::Shl => {
                        if !*unsigned && a < 0 {
                            return Err("left shift of negative signed integer");
                        }
                        let shifted = a.checked_shl(count).ok_or("invalid left shift")?;
                        if *unsigned {
                            normalize(shifted, &expr.ty, target)
                        } else {
                            bounded_arithmetic(shifted, &expr.ty, target)
                        }
                    }
                    // The supported x86-64 target uses arithmetic right shift
                    // for signed negative values (implementation-defined in C).
                    BinOp::Shr => normalize(a >> count, &expr.ty, target),
                    _ => unreachable!(),
                };
            }
            let result = match op {
                BinOp::Add => a.checked_add(b),
                BinOp::Sub => a.checked_sub(b),
                BinOp::Mul => a.checked_mul(b),
                BinOp::Div => a.checked_div(b),
                BinOp::Mod => a.checked_rem(b),
                BinOp::Eq => return Ok(i128::from(a == b)),
                BinOp::Ne => return Ok(i128::from(a != b)),
                BinOp::Lt => return Ok(i128::from(a < b)),
                BinOp::Le => return Ok(i128::from(a <= b)),
                BinOp::Gt => return Ok(i128::from(a > b)),
                BinOp::Ge => return Ok(i128::from(a >= b)),
                BinOp::BitAnd => return normalize(a & b, &expr.ty, target),
                BinOp::BitOr => return normalize(a | b, &expr.ty, target),
                BinOp::BitXor => return normalize(a ^ b, &expr.ty, target),
                BinOp::Shl | BinOp::Shr => unreachable!(),
                BinOp::And => return Ok(i128::from(a != 0 && b != 0)),
                BinOp::Or => return Ok(i128::from(a != 0 || b != 0)),
            };
            let result = result.ok_or("integer constant expression divides by zero or overflows")?;
            bounded_arithmetic(result, &expr.ty, target)
        }
        CheckedExprKind::Initializer(_) | CheckedExprKind::SparseInitializer(_) |
        CheckedExprKind::DeepInitializer(_) | CheckedExprKind::CompoundLiteral(_) |
        CheckedExprKind::StaticCompoundLiteral { .. } |
        CheckedExprKind::Member(..) | CheckedExprKind::BitFieldMember(..) |
        CheckedExprKind::StringLiteral(_) | CheckedExprKind::Name(_) | CheckedExprKind::Load(_) |
        CheckedExprKind::ArrayDecay(_) | CheckedExprKind::Comma(..) |
        CheckedExprKind::StatementExpression { .. } |
        CheckedExprKind::Assign(..) |
        CheckedExprKind::CompoundAssign(..) | CheckedExprKind::Update { .. } |
        CheckedExprKind::Call(..) | CheckedExprKind::BuiltinCtz(_) | CheckedExprKind::BuiltinBitManip(..) | CheckedExprKind::BuiltinIsNan(_) | CheckedExprKind::BuiltinIsInfSign(_) |
        CheckedExprKind::BuiltinVaStart(_) | CheckedExprKind::BuiltinVaArg { .. } | CheckedExprKind::BuiltinVaEnd(_) |
        CheckedExprKind::BuiltinVaCopy { .. } |
        CheckedExprKind::BuiltinUnreachable |
        CheckedExprKind::BuiltinAtomic(_) =>
            Err("not an integer constant expression"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Category, CheckedExprKind as K, CheckedExpr as E};
    use crate::types::IntRank;
    fn lit(n: u64) -> E {
        E { ty: CType::int(), category: Category::Value, kind: K::Literal(n), source_span:None }
    }
    #[test]
    fn signed_overflow_and_division_by_zero_are_rejected() {
        let t = Target::default();
        let expr = E::value(CType::int(), K::Binary(BinOp::Add, Box::new(lit(2147483647)), Box::new(lit(1))));
        assert!(evaluate(&expr, t).unwrap_err().contains("overflow"));
        let expr = E::value(CType::int(), K::Binary(BinOp::Div, Box::new(lit(3)), Box::new(lit(0))));
        assert!(evaluate(&expr, t).is_err());
    }
    #[test]
    fn literal_must_fit_its_target_integer_type() {
        let wasm = Target::wasm32().validate().unwrap();
        let unsigned_long = CType::Integer { rank: IntRank::Long, unsigned: true };
        let too_wide = E::value(unsigned_long.clone(), K::Literal(1u64 << 32));
        assert_eq!(evaluate(&too_wide, wasm), Err("integer literal exceeds its checked type"));
        let max = E::value(unsigned_long, K::Literal((1u64 << 32) - 1));
        assert_eq!(evaluate(&max, wasm), Ok(i128::from(u32::MAX)));
        let lp64_long = CType::Integer { rank: IntRank::Long, unsigned: true };
        let four_gib = E::value(lp64_long, K::Literal(1u64 << 32));
        assert_eq!(evaluate(&four_gib, Target::default()), Ok(1i128 << 32));
    }

    #[test]
    fn unsigned_wrap_and_short_circuit() {
        let t = Target::default();
        let unsigned = CType::Integer { rank: IntRank::Int, unsigned: true };
        let a = E::value(unsigned.clone(), K::Convert(Box::new(lit(0))));
        let b = E::value(unsigned.clone(), K::Convert(Box::new(lit(1))));
        let sub = E::value(unsigned, K::Binary(BinOp::Sub, Box::new(a), Box::new(b)));
        assert_eq!(evaluate(&sub, t), Ok(u32::MAX as i128));
        let div = E::value(CType::int(), K::Binary(BinOp::Div, Box::new(lit(1)), Box::new(lit(0))));
        let and = E::value(CType::int(), K::Binary(BinOp::And, Box::new(lit(0)), Box::new(div)));
        assert_eq!(evaluate(&and, t), Ok(0));
    }

    #[test]
    fn shift_overflow_wrap_and_invalid_counts() {
        let t = Target::default();
        let int = CType::int();
        let unsigned = CType::Integer { rank: IntRank::Int, unsigned: true };
        let binary = |op, ty: &CType, lhs: E, rhs: E| {
            E::value(ty.clone(), K::Binary(op, Box::new(lhs), Box::new(rhs)))
        };
        assert_eq!(evaluate(&binary(BinOp::Shl, &int, lit(1), lit(30)), t),
            Ok(1i128 << 30));
        assert_eq!(evaluate(&binary(BinOp::Shl, &int, lit(0), lit(31)), t), Ok(0));
        assert_eq!(evaluate(&binary(BinOp::Shl, &int, lit(1 << 30), lit(2)), t),
            Err("signed integer overflow in constant expression"));
        assert_eq!(evaluate(&binary(BinOp::Shl, &int, lit(1), lit(31)), t),
            Err("signed integer overflow in constant expression"));
        assert_eq!(evaluate(&binary(BinOp::Shl, &int, lit(1), lit(32)), t),
            Err("shift count out of range in constant expression"));
        let negative = E::value(int.clone(), K::Unary(UnOp::Neg, Box::new(lit(1))));
        assert_eq!(evaluate(&binary(BinOp::Shl, &int, lit(1), negative), t),
            Err("shift count out of range in constant expression"));
        let negative_lhs = E::value(int.clone(), K::Unary(UnOp::Neg, Box::new(lit(1))));
        assert_eq!(evaluate(&binary(BinOp::Shl, &int, negative_lhs, lit(1)), t),
            Err("left shift of negative signed integer"));

        let unsigned_lhs = |value| E::value(unsigned.clone(), K::Literal(value));
        assert_eq!(evaluate(&binary(BinOp::Shl, &unsigned,
            unsigned_lhs(0x40000000), lit(2)), t), Ok(0));
        assert_eq!(evaluate(&binary(BinOp::Shl, &unsigned,
            unsigned_lhs(0x40000000), lit(1)), t), Ok(0x80000000));
        assert_eq!(evaluate(&binary(BinOp::Shl, &unsigned,
            unsigned_lhs(1), lit(32)), t),
            Err("shift count out of range in constant expression"));
    }
}
