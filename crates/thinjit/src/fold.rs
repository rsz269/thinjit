//! Constant folding shared by the code generators.

use crate::ir::{BinaryOp, IntCC, Type};

/// `x op y` for two constants (`konst`, as their slots hold them), if the
/// result is one too. Only 32- and 64-bit integers, and no division, which
/// may trap.
pub(crate) fn fold_binary(op: BinaryOp, ty: Type, a: i32, b: i32) -> Option<i32> {
    let r = match ty {
        Type::I64 => {
            let (x, y) = (a as i64, b as i64);
            match op {
                BinaryOp::Iadd => x.wrapping_add(y),
                BinaryOp::Isub => x.wrapping_sub(y),
                BinaryOp::Imul => x.wrapping_mul(y),
                BinaryOp::Band => x & y,
                BinaryOp::Bor => x | y,
                BinaryOp::Bxor => x ^ y,
                BinaryOp::Ishl => x.wrapping_shl(y as u32 & 63),
                BinaryOp::Sshr => x >> (y & 63),
                BinaryOp::Ushr => ((x as u64) >> (y & 63)) as i64,
                BinaryOp::Rotr => x.rotate_right(y as u32 & 63),
                _ => return None,
            }
        }
        Type::I32 => {
            let (x, y) = (a, b);
            (match op {
                BinaryOp::Iadd => x.wrapping_add(y),
                BinaryOp::Isub => x.wrapping_sub(y),
                BinaryOp::Imul => x.wrapping_mul(y),
                BinaryOp::Band => x & y,
                BinaryOp::Bor => x | y,
                BinaryOp::Bxor => x ^ y,
                BinaryOp::Ishl => x.wrapping_shl(y as u32 & 31),
                BinaryOp::Sshr => x >> (y & 31),
                BinaryOp::Ushr => ((x as u32) >> (y & 31)) as i32,
                BinaryOp::Rotr => x.rotate_right(y as u32 & 31),
                _ => return None,
            }) as i64
        }
        _ => return None,
    };
    i32::try_from(r).ok()
}

/// `x cc y` for two constants, as a bool.
pub(crate) fn fold_icmp(cc: IntCC, ty: Type, a: i32, b: i32) -> Option<i32> {
    let (s, u) = match ty {
        Type::I64 => (
            (a as i64).cmp(&(b as i64)),
            (a as i64 as u64).cmp(&(b as i64 as u64)),
        ),
        Type::I32 => (a.cmp(&b), (a as u32).cmp(&(b as u32))),
        _ => return None,
    };
    use std::cmp::Ordering::*;
    let r = match cc {
        IntCC::Eq => s == Equal,
        IntCC::Ne => s != Equal,
        IntCC::Slt => s == Less,
        IntCC::Sge => s != Less,
        IntCC::Sgt => s == Greater,
        IntCC::Sle => s != Greater,
        IntCC::Ult => u == Less,
        IntCC::Uge => u != Less,
        IntCC::Ugt => u == Greater,
        IntCC::Ule => u != Greater,
    };
    Some(r as i32)
}

/// What an `iconst`'s slot holds: narrow constants sign-extended from 32 bits
/// (their upper bits are unspecified, so any choice is right).
pub(crate) fn stored_const(ty: Type, imm: i64) -> i64 {
    if ty == Type::I64 {
        imm
    } else {
        imm as i32 as i64
    }
}
