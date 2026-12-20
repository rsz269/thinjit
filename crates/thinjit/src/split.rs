//! Branches on two bools joined, `brif (x | y), then, else`, made as two
//! branches, for both code generators.

use crate::ir::{BinaryOp, Block, Function, Inst, InstData, Value, ValueDef};

/// A `brif` on the `band` or `bor` of two compares right before it, as two
/// branches: the first compare decides alone that control goes to `to`, or the
/// second decides between `then_to` and `else_to`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Split {
    pub first: Inst,
    pub second: Inst,
    /// The `band` or `bor`.
    pub join: Inst,
    /// What the first compare is where control goes to `to`.
    pub when: bool,
    pub to: Block,
    pub then_to: Block,
    pub else_to: Block,
    /// The block that only branched on the first compare again, if there was
    /// one: the two branches go where it did, and nothing goes to it any more.
    /// (`if tag == 3 || tag == 5 { if tag == 3 { … } else { … } }`)
    pub past: Option<Block>,
}

/// The `Split` of the branch that ends `block`, if it can be made one: both
/// bools are read only by it, or the first also by the branch in `past`; no
/// edge has arguments; and nothing else is computed from the first compare on,
/// so that where `to` starts all is as at the end of `block`. `code` is whether
/// an instruction makes code.
pub(crate) fn find(
    func: &Function,
    block: Block,
    code: impl Fn(Inst) -> bool,
    uses: impl Fn(Value) -> u32,
    ways_in: impl Fn(Block) -> u32,
) -> Option<Split> {
    let (&last, before) = func.block_insts(block).split_last()?;
    let InstData::Brif {
        cond,
        then_dest,
        else_dest,
    } = *func.inst(last)
    else {
        return None;
    };
    let ValueDef::Result(join, 0) = func.value_def(cond) else {
        return None;
    };
    let InstData::Binary {
        op: op @ (BinaryOp::Band | BinaryOp::Bor),
        args: [x, y],
    } = *func.inst(join)
    else {
        return None;
    };
    let no_args = |to: crate::ir::BlockCall| func.list(to.args).is_empty();
    if uses(cond) != 1 || !no_args(then_dest) || !no_args(else_dest) {
        return None;
    }
    let mut back = before.iter().rev().copied().filter(|&i| code(i));
    if back.next() != Some(join) {
        return None;
    }
    let (second, first) = (back.next()?, back.next()?);
    let compare = |i: Inst| {
        matches!(func.inst(i), InstData::Icmp { .. } | InstData::Fcmp { .. })
            .then(|| func.inst_results(i)[0])
    };
    let (b, a) = (compare(second)?, compare(first)?);
    if (a, b) != (x, y) && (a, b) != (y, x) || uses(b) != 1 {
        return None;
    }
    let or = op == BinaryOp::Bor;
    let (then_to, else_to) = (then_dest.block, else_dest.block);
    let side = if or { then_to } else { else_to };
    let split = Split {
        first,
        second,
        join,
        when: or,
        to: side,
        then_to,
        else_to,
        past: None,
    };
    if uses(a) == 1 {
        return Some(split);
    }
    // Read again by the branch on the side that the first compare leads to: it
    // is true there if `or`, and not otherwise; and if the second compare leads
    // there, the opposite.
    if uses(a) != 2 || ways_in(side) != 1 || then_to == else_to || func.is_entry(side) {
        return None;
    }
    let mut insts = func.block_insts(side).iter().filter(|&&i| code(i));
    let (Some(&i), None) = (insts.next(), insts.next()) else {
        return None;
    };
    match *func.inst(i) {
        InstData::Brif {
            cond,
            then_dest: yes,
            else_dest: no,
        } if cond == a && no_args(yes) && no_args(no) => Some(if or {
            Split {
                to: yes.block,
                then_to: no.block,
                past: Some(side),
                ..split
            }
        } else {
            Split {
                to: no.block,
                else_to: yes.block,
                past: Some(side),
                ..split
            }
        }),
        _ => None,
    }
}
