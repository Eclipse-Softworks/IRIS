//! What each integer operator gives at each integer type.
//!
//! The interpreter and constant folding both ask here, and native code checks
//! the same conditions (`codegen::llvm_runtime_decls`), so an expression has
//! one answer however it is run:
//!
//! - `+ - * / %`, `-x`, `abs` and `pow` stop the program when the result does
//!   not fit the type;
//! - `wrapping_*`, the shifts and `bitnot` keep the low bits;
//! - a shift amount is taken modulo the width, and `shr` fills with zeros for
//!   an unsigned type.

use super::instr::{BinOp, ScalarUnaryOp};
use super::types::DType;

/// Why an operation has no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntFault {
    /// The operation and its operands, e.g. `addition (200 + 100)`.
    Overflow(String),
    DivisionByZero,
}

/// The width of an integer type in bits.
pub fn bits(ty: DType) -> Option<u32> {
    match ty {
        DType::I8 | DType::U8 => Some(8),
        DType::I32 | DType::U32 => Some(32),
        DType::I64 | DType::U64 | DType::USize => Some(64),
        DType::F32 | DType::F64 | DType::Bool => None,
    }
}

/// The least and the greatest value of an integer type.
pub fn range(ty: DType) -> Option<(i128, i128)> {
    let bits = bits(ty)?;
    Some(if ty.is_signed() {
        (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
    } else {
        (0, (1i128 << bits) - 1)
    })
}

/// The value the low bits of `v` have at `ty`, as `to` converts.
pub fn wrap(ty: DType, v: i128) -> i128 {
    match ty {
        DType::I8 => v as i8 as i128,
        DType::U8 => v as u8 as i128,
        DType::I32 => v as i32 as i128,
        DType::U32 => v as u32 as i128,
        DType::U64 | DType::USize => v as u64 as i128,
        _ => v as i64 as i128,
    }
}

fn fits(ty: DType, v: i128, what: impl Fn() -> String) -> Result<i128, IntFault> {
    match range(ty) {
        Some((least, greatest)) if v < least || v > greatest => Err(IntFault::Overflow(what())),
        _ => Ok(v),
    }
}

/// `a op b` at `ty`; `None` for an operator that does not give an integer.
pub fn binary(op: BinOp, ty: DType, a: i128, b: i128) -> Option<Result<i128, IntFault>> {
    let width = bits(ty)?;
    let checked =
        |v: i128, name: &str, sign: &str| fits(ty, v, || format!("{name} ({a} {sign} {b})"));
    let low = |v: i128| Ok(wrap(ty, v));
    Some(match op {
        BinOp::Add => checked(a + b, "addition", "+"),
        BinOp::Sub => checked(a - b, "subtraction", "-"),
        // Two 64-bit factors always fit `i128`, unless both are unsigned.
        BinOp::Mul => match a.checked_mul(b) {
            Some(v) => checked(v, "multiplication", "*"),
            None => Err(IntFault::Overflow(format!("multiplication ({a} * {b})"))),
        },
        BinOp::Div | BinOp::FloorDiv | BinOp::Mod if b == 0 => Err(IntFault::DivisionByZero),
        BinOp::Div => checked(a / b, "division", "/"),
        BinOp::FloorDiv => {
            let down = a % b != 0 && (a < 0) != (b < 0);
            checked(a / b - i128::from(down), "division", "/")
        }
        BinOp::Mod => Ok(a % b),
        BinOp::Pow => power(ty, a, b),
        BinOp::Min => Ok(a.min(b)),
        BinOp::Max => Ok(a.max(b)),
        BinOp::BitAnd => low(a & b),
        BinOp::BitOr => low(a | b),
        BinOp::BitXor => low(a ^ b),
        BinOp::Shl => low(a << (b & i128::from(width - 1))),
        // `a` carries its sign, so this fills as the type does.
        BinOp::Shr => low(a >> (b & i128::from(width - 1))),
        BinOp::WrapAdd => low(a + b),
        BinOp::WrapSub => low(a - b),
        BinOp::WrapMul => low(a.wrapping_mul(b)),
        BinOp::CmpEq | BinOp::CmpNe | BinOp::CmpLt | BinOp::CmpLe | BinOp::CmpGt | BinOp::CmpGe => {
            return None
        }
    })
}

/// `base` multiplied `exp` times. A negative exponent gives the whole part of
/// the fraction: 0, except for the bases 1 and -1.
fn power(ty: DType, base: i128, exp: i128) -> Result<i128, IntFault> {
    if exp < 0 {
        return match base {
            0 => Err(IntFault::DivisionByZero),
            1 => Ok(1),
            -1 => Ok(if exp % 2 == 0 { 1 } else { -1 }),
            _ => Ok(0),
        };
    }
    match base {
        0 => return Ok(i128::from(exp == 0)),
        1 => return Ok(1),
        -1 => return Ok(if exp % 2 == 0 { 1 } else { -1 }),
        _ => {}
    }
    let what = || format!("pow({base}, {exp})");
    let mut value = 1i128;
    // Each step at least doubles it, so this ends within the type's width.
    for _ in 0..exp {
        value = fits(ty, value * base, what)?;
    }
    Ok(value)
}

/// `op a` at `ty`; `None` for an operator integers do not have.
pub fn unary(op: ScalarUnaryOp, ty: DType, a: i128) -> Option<Result<i128, IntFault>> {
    bits(ty)?;
    Some(match op {
        ScalarUnaryOp::Neg => fits(ty, -a, || format!("subtraction (0 - {a})")),
        ScalarUnaryOp::Abs => fits(ty, a.abs(), || format!("abs({a})")),
        ScalarUnaryOp::BitNot => Ok(wrap(ty, !a)),
        ScalarUnaryOp::Sign => Ok(a.signum()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(op: BinOp, ty: DType, a: i128, b: i128) -> Result<i128, IntFault> {
        binary(op, ty, a, b).expect("an integer operator")
    }

    #[test]
    fn checked_operators_stop_at_the_edges_of_their_type() {
        for ty in [
            DType::I8,
            DType::U8,
            DType::I32,
            DType::U32,
            DType::I64,
            DType::U64,
            DType::USize,
        ] {
            let (least, greatest) = range(ty).unwrap();
            assert_eq!(at(BinOp::Add, ty, greatest - 1, 1), Ok(greatest), "{ty}");
            assert!(at(BinOp::Add, ty, greatest, 1).is_err(), "{ty}");
            assert_eq!(at(BinOp::Sub, ty, least + 1, 1), Ok(least), "{ty}");
            assert!(at(BinOp::Sub, ty, least, 1).is_err(), "{ty}");
            assert!(at(BinOp::Mul, ty, greatest, 2).is_err(), "{ty}");
            assert!(at(BinOp::Mul, ty, greatest, greatest).is_err(), "{ty}");
            assert_eq!(at(BinOp::WrapAdd, ty, greatest, 1), Ok(least), "{ty}");
            assert_eq!(at(BinOp::WrapSub, ty, least, 1), Ok(greatest), "{ty}");
            assert_eq!(at(BinOp::Div, ty, 7, 0), Err(IntFault::DivisionByZero));
            assert_eq!(at(BinOp::Mod, ty, 7, 0), Err(IntFault::DivisionByZero));
            let negated = unary(ScalarUnaryOp::Neg, ty, least).unwrap();
            assert_eq!(negated.is_err(), ty.is_signed(), "{ty}");
        }
        assert!(at(BinOp::Div, DType::I32, -(1 << 31), -1).is_err());
        assert_eq!(at(BinOp::Mod, DType::I32, -(1 << 31), -1), Ok(0));
    }

    #[test]
    fn shifts_stay_in_the_width() {
        assert_eq!(at(BinOp::Shl, DType::U8, 200, 1), Ok(144));
        assert_eq!(at(BinOp::Shl, DType::I8, 64, 1), Ok(-128));
        assert_eq!(at(BinOp::Shl, DType::U8, 1, 9), Ok(2));
        assert_eq!(at(BinOp::Shr, DType::I8, -128, 1), Ok(-64));
        assert_eq!(at(BinOp::Shr, DType::U64, 1 << 63, 63), Ok(1));
        assert_eq!(unary(ScalarUnaryOp::BitNot, DType::U8, 0), Some(Ok(255)));
        assert_eq!(unary(ScalarUnaryOp::BitNot, DType::I8, 0), Some(Ok(-1)));
    }

    #[test]
    fn powers_are_exact() {
        assert_eq!(at(BinOp::Pow, DType::I64, 3, 39), Ok(3i128.pow(39)));
        assert!(at(BinOp::Pow, DType::I64, 3, 40).is_err());
        assert_eq!(at(BinOp::Pow, DType::I64, -2, 63), Ok(-(1i128 << 63)));
        assert!(at(BinOp::Pow, DType::I64, 2, 63).is_err());
        assert_eq!(at(BinOp::Pow, DType::U64, 2, 63), Ok(1i128 << 63));
        assert_eq!(at(BinOp::Pow, DType::I64, 2, -1), Ok(0));
        assert_eq!(at(BinOp::Pow, DType::I64, -1, -3), Ok(-1));
        assert_eq!(at(BinOp::Pow, DType::I64, 0, 0), Ok(1));
        assert_eq!(
            at(BinOp::Pow, DType::I64, 0, -1),
            Err(IntFault::DivisionByZero)
        );
        assert_eq!(at(BinOp::Pow, DType::I64, 1, i128::from(i64::MAX)), Ok(1));
    }

    #[test]
    fn floor_division_rounds_down() {
        assert_eq!(at(BinOp::FloorDiv, DType::I64, -7, 2), Ok(-4));
        assert_eq!(at(BinOp::Div, DType::I64, -7, 2), Ok(-3));
        assert_eq!(at(BinOp::FloorDiv, DType::I64, -6, 2), Ok(-3));
        assert_eq!(at(BinOp::FloorDiv, DType::I64, 7, -2), Ok(-4));
    }
}
