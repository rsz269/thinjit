//! AArch64 (ARMv8.0-A) code generation, AAPCS64 and the internal conventions.
//!
//! Frame layout (16-byte aligned SP at all times):
//!   [FP + 8]          caller's LR (x30)
//!   [FP + 0]          caller's FP (x29)
//!   [FP - ...]        stack slots, value spill slots, the pinned
//!                     parameter save slot, and callee-saved GPRs/FPRs.
//!
//! A function with an internal convention keeps no frame pointer: its LR is
//! at [FP + 0] and everything is addressed from SP. If it calls nothing it
//! does not store LR, and without slots it has no frame.
//!
//! `x18` is never allocated so the generated code is safe on Linux, macOS,
//! and Windows ARM64.

mod asm;

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::Error;
use crate::compiled::{CompiledFunction, LOOP_ALIGN, Reloc, SeenCallees, SrcSpan};
use crate::divide;
use crate::fold::{fold_binary, fold_icmp, stored_const};
use crate::ir::*;
use crate::split::{self, Split};
use crate::verify::for_each_operand;
use asm::*;

#[inline]
fn has_rcpc() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("rcpc")
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        false
    }
}

#[inline]
fn has_rcpc2() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("rcpc2")
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        false
    }
}

/// Patches an address emitted by `emit_address`, here for a call:
///   `ldr x16, lit; ldapr/ldar x16, [x16] | nop; blr x16`
pub(crate) fn patch_call(code: &mut [u8], offset: usize, addr: usize, is_extern: bool) {
    // `ldr x16, lit`: the literal it reads gets the address.
    let w = u32::from_le_bytes(code[offset..offset + 4].try_into().expect("4 bytes"));
    let imm19 = ((w >> 5) & 0x7ffff) as i32;
    let lit = (offset as i64 + i64::from((imm19 << 13) >> 13) * 4) as usize;
    code[lit..lit + 8].copy_from_slice(&(addr as u64).to_le_bytes());
    let second: u32 = if is_extern {
        0xd503_201f // nop
    } else if has_rcpc() {
        0xf8bf_c210 // ldapr x16, [x16]
    } else {
        0xc8df_fe10 // ldar x16, [x16]
    };
    code[offset + 4..offset + 8].copy_from_slice(&second.to_le_bytes());
}

const UNSEEN: u32 = u32::MAX;
const SHARED: u32 = u32::MAX - 1;
const NO_REG: u8 = u8::MAX;

const INT_ARGS: [Gpr; 8] = [X0, X1, X2, X3, X4, X5, X6, X7];
const FLOAT_ARGS: [Fpr; 8] = [D0, D1, D2, D3, D4, D5, D6, D7];

/// Scratch GPRs never assigned by the allocator (disjoint from `INT_ARGS`).
const SCRATCH0: Gpr = X16;
const SCRATCH1: Gpr = X17;
const SCRATCH2: Gpr = X8;

/// Scratch FPRs never assigned by the allocator (disjoint from `FLOAT_ARGS`
/// and `CALLEE_SAVED_FPR`).
const FSCRATCH0: Fpr = D16;
const FSCRATCH1: Fpr = D17;

/// Callee-saved GPRs in AAPCS64 (`x19`..`x28`). `x19` holds `pin_param` when set.
const CALLEE_SAVED_GPR: [Gpr; 10] = [X19, X20, X21, X22, X23, X24, X25, X26, X27, X28];

/// Callee-saved FPRs in AAPCS64 (`d8`..`d15`, low 64 bits preserved).
const CALLEE_SAVED_FPR: [Fpr; 8] = [D8, D9, D10, D11, D12, D13, D14, D15];

/// Allocatable GPR pool: caller-saved first (`0..7`), then the argument
/// registers (`7..15`), then callee-saved (`15..25`). The argument registers
/// hold only values that meet no call or atomic read-modify-write, which
/// write them.
const INT_REGS: [Gpr; 25] = [
    X9, X10, X11, X12, X13, X14, X15, X0, X1, X2, X3, X4, X5, X6, X7, X19, X20, X21, X22, X23, X24,
    X25, X26, X27, X28,
];
const NUM_CALLER_GPR: usize = 7;
/// `x0` to `x7`, as bits by number.
const ARG_MASK: u32 = 0xff;
const NUM_GPR_BEFORE_SAVED: usize = NUM_CALLER_GPR + INT_ARGS.len();
/// Where the pinned parameters are (`Function::pinned_params`), which
/// `CallConv::Pinned` passes there, and their places in `INT_REGS`.
const PINS: [Gpr; 2] = [X19, X20];
const PINS_POOL_IDX: [usize; 2] = [NUM_GPR_BEFORE_SAVED, NUM_GPR_BEFORE_SAVED + 1];

/// Allocatable FPR pool: caller-saved first (`0..14`), then the argument
/// registers (`14..22`), then callee-saved (`22..30`).
const FLT_REGS: [Fpr; 30] = [
    D18, D19, D20, D21, D22, D23, D24, D25, D26, D27, D28, D29, D30, D31, D0, D1, D2, D3, D4, D5,
    D6, D7, D8, D9, D10, D11, D12, D13, D14, D15,
];
const NUM_CALLER_FPR: usize = 14;
const NUM_FPR_BEFORE_SAVED: usize = NUM_CALLER_FPR + FLOAT_ARGS.len();

/// The register numbers of `INT_REGS` and `FLT_REGS`.
const INT_REG_NUMS: [u8; INT_REGS.len()] = {
    let mut n = [0; INT_REGS.len()];
    let mut k = 0;
    while k < n.len() {
        n[k] = INT_REGS[k].0;
        k += 1;
    }
    n
};
const FLT_REG_NUMS: [u8; FLT_REGS.len()] = {
    let mut n = [0; FLT_REGS.len()];
    let mut k = 0;
    while k < n.len() {
        n[k] = FLT_REGS[k].0;
        k += 1;
    }
    n
};

/// Registers for variables (`choose_vars`), most used first, as indices into
/// `INT_REGS` and `FLT_REGS`: `x28`..`x24` and `d15`..`d10`.
const VAR_GPRS: [usize; 5] = [24, 23, 22, 21, 20];
const VAR_FPRS: [usize; 6] = [29, 28, 27, 26, 25, 24];

#[derive(Clone, Copy)]
struct Span {
    first: u32,
    last: u32,
    home: u32,
    lo: u32,
    hi: u32,
    /// The last read of the value, then where its value may still be read:
    /// up to `hi`, less the end of a loop whose head writes the value
    /// again, as a back edge to it does for a block parameter. A call
    /// between `use_hi` and `hi` may clobber its register.
    use_hi: u32,
}

impl Default for Span {
    fn default() -> Span {
        Span {
            first: UNSEEN,
            last: 0,
            home: UNSEEN,
            lo: UNSEEN,
            hi: 0,
            use_hi: 0,
        }
    }
}

/// Where a load or store finds its address, when the instruction that made
/// the address is folded into it.
#[derive(Clone, Copy, Default, PartialEq)]
enum Fold {
    /// The address operand itself.
    #[default]
    None,
    /// `[fp + disp]`: a stack slot, and an offset into it.
    Slot(StackSlot, i32),
    /// `[base + offset]`, the offset including the instruction's own.
    Reg(Value, i32),
    /// `[base + index]`, the index shifted left by the access size if `scaled`.
    Index(Value, Value, bool),
    /// On an `icmp` of a `band` with 0: `tst` of the `band`'s operands.
    Tst(Value, Value),
    /// On an integer `iadd`, `isub`, `band`, `bor` or `bxor`: its operands
    /// are the first `Value` and the second shifted by a constant.
    Shifted(Value, Value, Shift, u8),
    /// On a `stack_load` or `load`: the value stored there last, which it
    /// takes instead (`forward_loads`, `take_known`).
    Fwd(Value),
    /// On an `iadd`, `bor` or `bxor` of opposite shifts: the `Value`
    /// rotated right.
    Rot(Value, u8),
    /// On a `band` of a shift right with a mask of low bits: `ubfx` of the
    /// `Value` from the bit, of the width.
    Ubfx(Value, u8, u8),
    /// On an `iadd` or `isub`: the first `Value`, plus or less the product of
    /// the other two.
    Mul(Value, Value, Value),
    /// On a remainder: the `Value` is the quotient of the same operands.
    Rem(Value),
    /// On a `band` or `bor` of bools: the flags say what it gives already
    /// (`join_bools`).
    InFlags,
    /// On a `band` or `bor` of a bool in the flags and the bool `Value`:
    /// joined in the flags, for the `brif` or `select` that reads it.
    WithFlags(Value),
    /// On an `icmp` or `fcmp`: compared only if the flags say the bool before
    /// it is true, else false (the `and` of the two); or the other way around
    /// for `or` (`true`).
    OnFlags(bool),
    /// On a `brif`: two branches, the number of them in `splits`.
    Split(u32),
}

impl Fold {
    /// The operands it adds to the instruction's own.
    fn for_each(self, mut f: impl FnMut(Value)) {
        match self {
            Fold::None | Fold::Slot(..) | Fold::InFlags | Fold::OnFlags(_) | Fold::Split(_) => {}
            Fold::Reg(x, _)
            | Fold::Rot(x, _)
            | Fold::Ubfx(x, ..)
            | Fold::Fwd(x)
            | Fold::Rem(x)
            | Fold::WithFlags(x) => f(x),
            Fold::Shifted(x, y, ..) | Fold::Index(x, y, _) | Fold::Tst(x, y) => {
                f(x);
                f(y);
            }
            Fold::Mul(x, y, z) => {
                f(x);
                f(y);
                f(z);
            }
        }
    }
}

/// A value known to be in 8 bytes of memory, at `offset` from a `Place`.
#[derive(Clone, Copy)]
struct Held {
    place: Place,
    offset: i32,
    value: Value,
    /// The slots, a bit each, that must be apart from the memory it is in and
    /// that nothing else may write: the one the address was read from, and
    /// those written since.
    slots: u64,
}

/// What an address is: a value; or what a stack slot holds, as a front end may
/// read a variable again for each access.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Value(Value),
    Slot(StackSlot),
}

/// What the instructions just before have stored in memory, or loaded
/// (`take_known`).
struct Known {
    places: [Held; 8],
    len: usize,
    /// The one to give up next when there is no more room.
    oldest: usize,
    /// Values read from slots that hold them still.
    reads: [(Value, StackSlot); 4],
    num_reads: usize,
    next_read: usize,
}

impl Default for Known {
    fn default() -> Self {
        let value = Value::from_index(0);
        let none = Held {
            place: Place::Value(value),
            offset: 0,
            value,
            slots: 0,
        };
        Known {
            places: [none; 8],
            len: 0,
            oldest: 0,
            reads: [(value, StackSlot::from_index(0)); 4],
            num_reads: 0,
            next_read: 0,
        }
    }
}

impl Known {
    /// Any memory may be written, or another way leads here.
    fn clear(&mut self) {
        (self.len, self.oldest, self.num_reads, self.next_read) = (0, 0, 0, 0);
    }

    /// `v` is read from the whole of `slot`.
    fn read(&mut self, slot: StackSlot, v: Value) {
        if slot.index() < 64 {
            self.reads[self.next_read] = (v, slot);
            self.next_read = (self.next_read + 1) % self.reads.len();
            self.num_reads = self.reads.len().min(self.num_reads + 1);
        }
    }

    /// The place that `addr` points to.
    fn place(&self, addr: Value) -> Place {
        let mut reads = self.reads[..self.num_reads].iter();
        match reads.find(|r| r.0 == addr) {
            Some(&(_, slot)) => Place::Slot(slot),
            None => Place::Value(addr),
        }
    }

    fn find(&self, place: Place, offset: i32) -> Option<&Held> {
        let mut places = self.places[..self.len].iter();
        places.find(|p| p.offset == offset && p.place == place)
    }

    fn note(&mut self, place: Place, offset: i32, value: Value) {
        let k = if self.len < self.places.len() {
            self.len += 1;
            self.len - 1
        } else {
            self.oldest = (self.oldest + 1) % self.places.len();
            self.oldest
        };
        self.places[k] = Held {
            place,
            offset,
            value,
            slots: match place {
                Place::Slot(slot) => 1 << slot.index(),
                Place::Value(_) => 0,
            },
        };
    }

    fn keep(&mut self, mut which: impl FnMut(&mut Held) -> bool) {
        let mut kept = 0;
        for k in 0..self.len {
            if which(&mut self.places[k]) {
                self.places[kept] = self.places[k];
                kept += 1;
            }
        }
        self.len = kept;
    }

    /// `bytes` bytes are written: only what is beside them, at the same
    /// address, is surely other memory.
    fn written(&mut self, place: Place, offset: i32, bytes: u32) {
        let (from, to) = (i64::from(offset), i64::from(offset) + i64::from(bytes));
        self.keep(|p| {
            let at = i64::from(p.offset);
            p.place == place && (at >= to || at + 8 <= from)
        });
    }

    fn slot_written(&mut self, slot: StackSlot) {
        if slot.index() >= 64 {
            self.len = 0;
            return;
        }
        // (`num_reads` of them count, in any order.)
        let mut k = 0;
        while k < self.num_reads {
            if self.reads[k].1 == slot {
                self.num_reads -= 1;
                self.reads[k] = self.reads[self.num_reads];
            } else {
                k += 1;
            }
        }
        self.next_read = self.num_reads % self.reads.len();
        self.keep(|p| {
            p.slots |= 1 << slot.index();
            p.place != Place::Slot(slot)
        });
    }
}

/// What the condition flags hold after a fused compare, for the branch or
/// select that reads it next.
#[derive(Clone, Copy)]
enum Flags {
    /// The bool `Value` is the condition `Cond` of the flags.
    Cond(Value, Cond),
    /// Not computed yet: the bool `Value` is whether the integer of the
    /// second `Value` (of the `Type`) is zero (`true`) or not, for `cbz`.
    Zero(Value, Value, Type, bool),
    /// Not computed yet: the bool `Value` is whether the bit of the second
    /// `Value` is clear (`true`) or set, for `tbz`.
    Bit(Value, Value, u8, bool),
}

#[derive(Default)]
pub(crate) struct Codegen {
    asm: Asm,
    labels: Vec<Label>,
    spans: Vec<Span>,
    order: Vec<Value>,
    early: Vec<Value>,
    /// Buffers: the keys `early` is sorted by, the place of each block in the
    /// layout, and which values have to be in slots.
    by_lo: Vec<u64>,
    block_pos: Vec<u32>,
    must_spill: Vec<bool>,
    block_start: Vec<u32>,
    loops: Vec<(u32, u32)>,
    calls: Vec<u32>,
    /// The instruction of each of `calls`.
    call_insts: Vec<Inst>,
    /// A call with more arguments or results than are supported (`analyze`).
    bad_call: bool,
    /// The ords of `call` and `call_indirect`, whose operands may end in
    /// argument registers (`args_ok`).
    plain_calls: Vec<u32>,
    try_calls: Vec<u32>,
    has_internal_calls: bool,
    dom_order: bool,
    reg: Vec<u8>,
    freg: Vec<u8>,
    disp: Vec<i32>,
    konst: Vec<Option<i64>>,
    slot_disp: Vec<i32>,
    uses: Vec<u32>,
    no_code: Vec<bool>,
    /// Values that need no place: a fused compare's bool, a folded address.
    skip: Vec<bool>,
    /// Where calls and atomic read-modify-writes are, which write the
    /// argument registers.
    clobbers: Vec<u32>,
    /// The results of calls.
    call_result: Vec<bool>,
    /// For a block parameter, a value a branch passes for it (the first
    /// met): its register is the one the parameter prefers.
    hint: Vec<Option<Value>>,
    /// Values computed in the place of the block parameter they are passed
    /// for at the end of their block, and that parameter (`join_params`).
    joined: Vec<(Value, Value)>,
    /// Per value: its index in `joined` plus 1, or 0.
    join_of: Vec<u32>,
    /// Scratch for `drop_joins`.
    joins_bad: Vec<usize>,
    /// For a value passed to a `call` or `call_indirect`: the ord of the
    /// last such call and the pool index of its argument register there.
    call_hint: Vec<(u32, u8)>,
    /// Per stack slot: its loads and stores, `u32::MAX` if it is used other
    /// than whole at one 8-byte type (or addressed).
    slot_uses: Vec<u32>,
    /// Per stack slot: its loads.
    slot_reads: Vec<u32>,
    /// Per stack slot: the type it is used at.
    slot_ty: Vec<Option<Type>>,
    /// Per stack slot: the register of the variable it holds (`choose_vars`),
    /// or `NO_REG`.
    var_reg: Vec<u8>,
    /// The slots of variables in registers.
    var_slots: Vec<StackSlot>,
    /// Per stack slot: its index in `var_slots`, or `u8::MAX`.
    var_index: Vec<u8>,
    /// Per block: the variables in registers live into it (bit `k` for
    /// `var_slots[k]`): read before they are written on some path.
    var_live_in: Vec<u16>,
    /// Per block, for `var_liveness`: the variables it reads before
    /// writing them, those it writes, whether it has a call, and whether a
    /// branch goes back to it.
    var_block: Vec<(u16, u16, bool, bool)>,
    /// Per call: the variables live after it, which it must keep.
    live_after: Vec<u16>,
    /// Where a branch to each block goes: its own label, or, for a block
    /// that only jumps on (no parameters, no arguments), its target's.
    goto: Vec<Label>,
    /// The block of each `goto` label.
    goto_block: Vec<Block>,
    /// Blocks left out: they only jump on, and every branch to them goes
    /// to where they jump instead.
    left_out: Vec<bool>,
    /// The pool registers variables have (`INT_REGS`, `FLT_REGS` indices).
    var_gpr_mask: u64,
    var_fpr_mask: u64,
    /// Loads of slots: the load, its result, the slot, its position.
    slot_loads: Vec<(Inst, Value, StackSlot, u32)>,
    /// The integer `iadd`, `isub`, `band`, `bor` and `bxor` instructions
    /// with an operand shifted by a constant, for `fold_shifts`.
    alu_insts: Vec<Inst>,
    /// Stores to slots: position, slot and the value stored.
    slot_stores: Vec<(u32, StackSlot, Value)>,
    /// For each entry-block parameter, the pool index of its argument
    /// register.
    param_reg: Vec<u8>,
    /// Compares (`icmp`, `fcmp`, overflow checks) that only set the flags
    /// for the `brif` or `select` after them.
    fused: Vec<bool>,
    /// Fused compares whose `brif` comes right after them, with no code
    /// between: a compare with 0 is left to the branch (`cbz`), which reads
    /// the operand later, when no other instruction can have taken its
    /// register.
    adjacent: Vec<bool>,
    /// For a fused compare whose bool a `brif` or `select` reads through
    /// `icmp eq/ne bool, 0`: that icmp's result, and whether it is the
    /// bool inverted (`eq`).
    fused_as: Vec<Option<(Value, bool)>>,
    /// Integers known to be 0 or 1 in the whole register (a `cset`'s).
    is_bool: Vec<bool>,
    /// The `brif`s made as two branches (`Fold::Split`).
    splits: Vec<Split>,
    /// Per stack slot: addressed, or used other than whole.
    slot_bad: Vec<bool>,
    /// Per stack slot: its loads and stores (with code), and the loads
    /// forwarded.
    slot_nloads: Vec<u32>,
    slot_nstores: Vec<u32>,
    slot_fwd: Vec<u32>,
    /// In `fold_insts`: the last store to each slot that reaches the
    /// instruction (slot, value), at most 8.
    fwd_live: Vec<(StackSlot, Value)>,
    /// `fwd_live` at the end of each block: ranges of `fwd_end`.
    fwd_end: Vec<(StackSlot, Value)>,
    fwd_end_at: Vec<(u32, u32)>,
    /// Loads that may take a stored value: the load, the value.
    fwd_cands: Vec<(Inst, Value)>,
    /// The stores to slots.
    fwd_stores: Vec<Inst>,
    /// All instructions that name slots, in the order of the layout.
    slot_insts: Vec<Inst>,
    /// Loads that may take a value instead of reading memory, with the slots
    /// that must not be addressed for that (`take_known`), and what is known
    /// while looking for them.
    taken: Vec<(Inst, Value, u64)>,
    known: Known,
    /// Results of shifts by a constant and of products, for `fold_shifts`.
    is_shift: Vec<bool>,
    /// The pinned parameters that the last call lost and that are not back in
    /// their registers yet.
    pins_stale: [bool; 2],
    seen_callees: SeenCallees,
    /// Which functions are called with `bl` (`Compiler::set_near_calls`).
    near: Vec<bool>,
    /// Where links are tested, for the module to rewrite.
    link_tests: Vec<(u32, FuncId)>,
    links_read: Vec<FuncId>,
    /// Whether the function keeps no frame pointer: an internal one, whose
    /// frame pointer is where its return address is, `frame` above `sp`.
    no_fp: bool,
    /// Whether it keeps its return address in its frame: it calls something.
    saves_lr: bool,
    /// How far under its place `sp` is now, for a push.
    pushed: i32,
    /// Registers no value is in, as bits by number (`find_spares`).
    spare: u32,
    /// The registers that hold the same as a frame slot now, as bits, and per
    /// register the slot's displacement: a spilled value is read from there.
    kept_regs: u32,
    kept_at: [i32; 32],
    /// What the two above are where a later block starts, which one branch
    /// leads to.
    kept_for: Option<(Block, u32, [i32; 32])>,
    /// Those the instruction being emitted has in use, and the last one
    /// `take_spare` gave.
    kept_busy: u32,
    last_spare: u8,
    /// The edges of the `try_call`s so far whose landing pads are to be
    /// emitted, in the order of `landing_pads`.
    pads: Vec<(TryDests, SourceLoc)>,
    /// Ordinals of the `try_call`s of C functions: they keep the callee-saved
    /// registers, but for what their landing pads lead to.
    pad_calls: Vec<u32>,
    /// Per value: whether a landing pad leads to a use of it
    /// (`find_pad_reads`); empty if `pad_calls` is.
    pad_reads: Vec<bool>,
    /// Per branch back: the start (`block_start`) of the block it goes to, its
    /// own position, and whether it is a jump. Sorted.
    heads: Vec<(u32, u32, bool)>,
    /// Where the block whose code is being emitted starts (`block_start`).
    block_at: u32,
    /// The block whose code is being emitted.
    block: Option<Block>,
    /// Where a division that must trap goes: a `brk` after the code.
    trap: Option<Label>,
    /// The function is too large for `tbz`, which reaches 32 KiB.
    far: bool,
    /// Instructions folded into this one.
    fold: Vec<Fold>,
    /// What the flags hold for the next instruction.
    flags: Option<Flags>,
    /// The parameters kept in registers throughout (`PINS`), if they are used
    /// or the convention keeps them, and their slots, which landing pads read
    /// them back from.
    pinned: [Option<Value>; 2],
    pinned_disp: [i32; 2],
    /// Whether the function has landing pads or calls that lose a pinned
    /// parameter (`loses_pins`), and so they need slots.
    pinned_saved: bool,
    /// Whether the function's own convention gives them back.
    pinned_kept: bool,
    loses_pins: bool,
    /// Whether the function, of another convention, calls one with
    /// `CallConv::Pinned`: no value is then kept in `PINS`.
    sets_pins: bool,
    /// For the call being made: the pinned parameters it loses
    /// (`Function::pins_lost`), and what it adds to the second.
    lost: ([bool; 2], i32),
    saved_gpr: Vec<Gpr>,
    saved_fpr: Vec<Fpr>,
    saved_gpr_disp: i32,
    saved_fpr_disp: i32,
    ret_disp: i32,
    frame: i32,
    relocs: Vec<Reloc>,
    landing_pads: Vec<(u32, u32)>,
    /// The internal calls: where each returns to, and its source location.
    internal_calls: Vec<(u32, SourceLoc)>,
    starts: Vec<(u32, SourceLoc)>,
    data_ranges: Vec<(u32, u32)>,
    // Reusable scratch for linear scan
    spilled: Vec<Value>,
    free_slots: Vec<i32>,
    slot_heap: BinaryHeap<(Reverse<u32>, i32)>,
    // Scratch for parallel moves
    pm_src: Vec<Value>,
    pm_dst: Vec<Value>,
    /// Per pending move: its source is in `x8` or `d17` (a broken cycle).
    pm_tmp: Vec<bool>,
    // Scratch for dom_order check
    seen_from_before: Vec<bool>,
    /// Per block: the branches to it.
    preds: Vec<u32>,
    /// Per block: the layout index of a block that branches to it (the
    /// only one if `preds` is 1).
    pred_pos: Vec<u32>,
    /// The last block ended by falling through to the next with no moves,
    /// and left the flags as they were.
    fell_through: bool,
    /// Per stack slot: written whole by an entry block before any read of it
    /// there and before any call, one bit per entry (`entry_bit`), so that
    /// entry's prologue need not zero it.
    set_first: Vec<u64>,
    /// `set_first`'s scratch: entries that have read each slot so far.
    read_first: Vec<u64>,
    /// Per block: its bit in `set_first` / `read_first` (bit 0 for the first
    /// entry, bit `1 + n` for `func.entries()[n]`), or 0.
    entry_bit: Vec<u64>,
    /// Host supports ARMv8.3-A `rcpc` (`ldapr`).
    rcpc: bool,
    /// Host supports ARMv8.4-A `rcpc2` (`ldapur` / `stlur` with 9-bit signed offset).
    rcpc2: bool,
}

impl Codegen {
    pub(crate) fn new() -> Codegen {
        Codegen {
            rcpc: has_rcpc(),
            rcpc2: has_rcpc2(),
            ..Codegen::default()
        }
    }

    pub(crate) fn set_near(&mut self, near: &[bool]) {
        self.near.clear();
        self.near.extend_from_slice(near);
    }

    pub fn compile(&mut self, func: &Function, out: &mut CompiledFunction) -> Result<(), Error> {
        self.far = func.num_insts() > 5000;
        let result = self.compile_once(func, out);
        if !self.far && self.asm.too_far {
            self.far = true;
            return self.compile_once(func, out);
        }
        result
    }

    fn compile_once(&mut self, func: &Function, out: &mut CompiledFunction) -> Result<(), Error> {
        // Validate signature limits for the main entry and any extra entries.
        for sig in std::iter::once(&func.signature).chain(func.entries().iter().map(|(_, s)| s)) {
            if sig.call_conv == CallConv::Win64 {
                return Err(win64(func));
            }
            let (mut ni, mut nf) = (0usize, 0usize);
            for &t in &sig.params {
                if t.is_int() {
                    ni += 1;
                } else {
                    nf += 1;
                }
            }
            if ni > INT_ARGS.len() {
                return Err(Error::Unsupported(format!(
                    "more than {} integer parameters is not supported yet",
                    INT_ARGS.len()
                )));
            }
            if nf > FLOAT_ARGS.len() {
                return Err(Error::Unsupported(format!(
                    "more than {} float parameters is not supported yet",
                    FLOAT_ARGS.len()
                )));
            }
            if sig.returns.len() > 1 {
                return Err(Error::Unsupported(
                    "more than one return value is not supported yet".into(),
                ));
            }
        }
        // Validate pin_param (out-of-range or float fails with Error::Unsupported).
        if let Some(pidx) = func.pinned {
            match func.signature.params.get(pidx) {
                Some(t) if t.is_int() => {}
                Some(_) => {
                    return Err(Error::Unsupported(
                        "pinning a float parameter is not supported yet".into(),
                    ));
                }
                None => {
                    return Err(Error::Unsupported(format!(
                        "pinned parameter {pidx} is out of range"
                    )));
                }
            }
        }

        out.clear();
        self.seen_callees.next_round();
        out.name.push_str(&func.name);
        out.signature.params.clone_from(&func.signature.params);
        out.signature.returns.clone_from(&func.signature.returns);
        out.signature.call_conv = func.signature.call_conv;

        self.asm.clear();
        self.trap = None;
        self.labels.clear();
        self.relocs.clear();
        self.landing_pads.clear();
        self.pads.clear();
        self.internal_calls.clear();
        self.link_tests.clear();
        self.links_read.clear();
        self.starts.clear();
        self.data_ranges.clear();
        self.starts.push((0, SourceLoc::default()));

        for _ in 0..func.num_blocks() {
            let l = self.asm.new_label();
            self.labels.push(l);
        }

        self.analyze(func);
        if self.bad_call {
            let sigs = (0..func.num_sig_refs()).map(|n| func.sig_ref(SigRef::from_index(n)));
            let externs =
                (0..func.num_func_refs()).map(|n| &func.func_ref(FuncRef::from_index(n)).sig);
            if sigs.chain(externs).any(|s| s.call_conv == CallConv::Win64) {
                return Err(win64(func));
            }
            return Err(Error::Unsupported(
                "call with more than 8 int/float arguments or more than one return value is not supported yet".into(),
            ));
        }
        self.thread_jumps(func);
        self.choose_vars(func);
        self.join_params(func);
        self.find_pad_reads(func);
        self.place_values(func);
        self.alias_vars(func);
        self.compute_into_vars(func);
        self.var_liveness(func);
        self.layout_frame(func)?;
        for &(v, p) in &self.joined {
            self.disp[v.index()] = self.disp[p.index()];
        }

        // ---- Prologue ----
        if let Some(&entry) = func.layout().first() {
            self.emit_prologue(func, entry, &func.signature);
        }

        // ---- Body ----
        let order = func.code_order();
        let mut top = false;
        for (bi, &block) in order.iter().enumerate() {
            if bi >= func.hot_blocks() && out.cold_start.is_none() {
                out.cold_start = Some(self.asm.pos());
            }
            if self.left_out[block.index()] {
                continue;
            }
            let next_block = order[bi + 1..]
                .iter()
                .copied()
                .find(|b| !self.left_out[b.index()]);
            // An innermost loop starts where its rounds do: at its head, or
            // after it if its code goes in place of the jumps back to it
            // (`small_head`). A round must not run into the padding.
            let hot = out.cold_start.is_none();
            let mut align = std::mem::take(&mut top) && hot;
            if hot && let Some(jump) = self.heads_innermost_loop(block) {
                top = jump && self.small(func, block);
                align |= !top;
            }
            if align {
                self.asm.align_code(LOOP_ALIGN as u32);
                out.loops_aligned = true;
            }
            self.asm.bind(self.labels[block.index()]);
            self.pins_stale = [false; 2];
            self.block_at = self.block_start[block.index()];
            self.block = Some(block);
            // Extra entry blocks start with their own prologue.
            if bi > 0
                && let Some((_, sig)) = func.entries().iter().find(|e| e.0 == block)
            {
                self.flags = None;
                self.fell_through = false;
                self.kept_regs = 0;
                self.kept_for = None;
                let first = func.block_insts(block).first();
                let loc = first.map_or(SourceLoc::default(), |&i| func.srcloc(i));
                self.starts.push((self.asm.pos(), loc));
                self.emit_prologue(func, block, sig);
            }
            // The flags hold on into a block only the one before falls
            // through to.
            if !(self.fell_through && self.preds[block.index()] == 1) {
                self.flags = None;
            }
            self.fell_through = false;
            for &inst in func.block_insts(block) {
                if self.no_code[inst.index()] {
                    continue;
                }
                let loc = func.srcloc(inst);
                if self.starts.last().is_none_or(|&(_, l)| l != loc) {
                    self.starts.push((self.asm.pos(), loc));
                }
                self.emit_inst(func, inst, next_block)?;
                self.forget_results(func, inst);
            }
            // What the registers keep holds on into the next block if only
            // this one leads there, and at one place.
            if !next_block.is_some_and(|n| self.only_from_here(func, n)) {
                self.kept_regs = 0;
                // It may be the one that a branch before goes to.
                if let Some((to, regs, at)) = self.kept_for
                    && next_block == Some(to)
                {
                    (self.kept_regs, self.kept_at) = (regs, at);
                }
            }
        }
        self.kept_regs = 0;

        if !self.pads.is_empty() {
            out.cold_start.get_or_insert(self.asm.pos());
            self.emit_pads(func);
        }
        if let Some(l) = self.trap {
            self.starts.push((self.asm.pos(), SourceLoc::default()));
            self.asm.bind(l);
            self.asm.brk(0);
        }
        if let Some(range) = self.asm.emit_pool() {
            self.data_ranges.push(range);
        }
        self.asm.finish_into(&mut out.code)?;

        // Build srcloc spans.
        let end = out.code.len() as u32;
        for w in self.starts.windows(2) {
            if w[0].0 < w[1].0 {
                out.srclocs.push(SrcSpan {
                    start: w[0].0,
                    end: w[1].0,
                    loc: w[0].1,
                });
            }
        }
        if let Some(&(s, loc)) = self.starts.last()
            && s < end
        {
            out.srclocs.push(SrcSpan { start: s, end, loc });
        }

        out.relocs.extend_from_slice(&self.relocs);
        out.landing_pads.extend_from_slice(&self.landing_pads);
        out.link_tests.extend_from_slice(&self.link_tests);
        out.links_read.extend_from_slice(&self.links_read);
        out.internal_calls.extend_from_slice(&self.internal_calls);
        out.data.extend_from_slice(&self.data_ranges);
        for (b, sig) in func.entries() {
            out.entries.push(self.asm.offset(self.labels[b.index()]));
            out.entry_sigs.push(sig.clone());
        }
        for i in 0..func.num_func_refs() {
            let fref = func.func_ref(FuncRef::new(i));
            (out.callees).add(fref.id, &fref.sig, &mut self.seen_callees);
        }
        (out.frame.return_at, out.frame.size) = match self.no_fp {
            true => (0, (self.frame + 8) as u32),
            false => (8, 16 + self.frame as u32),
        };
        Ok(())
    }

    /// Emits the prologue for entry block `entry` with signature `sig`.
    fn emit_prologue(&mut self, func: &Function, entry: Block, sig: &Signature) {
        let frame = self.frame;
        if self.no_fp {
            // The return address is at `[sp + frame]`.
            if frame == 8 && self.saves_lr {
                self.asm.stp_pre(FP, LR, SP, -16);
            } else {
                self.make_frame(frame + 8);
                if self.saves_lr {
                    self.asm.str_off(Size::S64, LR, SP, frame, SCRATCH0);
                }
            }
        } else {
            // `stp x29, x30, [sp, #-16]!; mov x29, sp`, then `sub sp, sp, #frame`.
            self.asm.stp_pre(FP, LR, SP, -16);
            self.asm.mov_sp(FP, SP);
            self.make_frame(frame);
        }

        // Save callee-saved GPRs in pairs.
        let mut i = 0;
        while i < self.saved_gpr.len() {
            let off = self.saved_gpr_disp + (i as i32) * 8;
            if i + 1 < self.saved_gpr.len() && (-512..=504).contains(&off) {
                self.asm
                    .stp_off(self.saved_gpr[i], self.saved_gpr[i + 1], FP, off);
                i += 2;
            } else {
                self.asm
                    .str_off(Size::S64, self.saved_gpr[i], FP, off, SCRATCH0);
                i += 1;
            }
        }
        // Save callee-saved FPRs in pairs.
        let mut i = 0;
        while i < self.saved_fpr.len() {
            let off = self.saved_fpr_disp + (i as i32) * 8;
            if i + 1 < self.saved_fpr.len() && (-512..=504).contains(&off) {
                self.asm
                    .fstp_off(self.saved_fpr[i], self.saved_fpr[i + 1], FP, off);
                i += 2;
            } else {
                self.asm.fstr_off(self.saved_fpr[i], FP, off, SCRATCH0);
                i += 1;
            }
        }

        // Zero stack slots that need zeroing for this entry.
        let ebit = self.entry_bit[entry.index()];
        for &ss in func.zeroed_stack_slots() {
            // Written first by this entry, or read nowhere.
            let k = ss.index();
            let unread = self.slot_reads[k] == 0 && self.slot_uses[k] != u32::MAX;
            if (self.set_first[k] & ebit != 0) || (unread && func.frame_slot != Some(ss)) {
                continue;
            }
            let r = self.var_reg[ss.index()];
            if r != NO_REG {
                if self.slot_ty[ss.index()] == Some(Type::F64) {
                    self.asm.fmov_from_gpr(Fpr(r), XZR);
                } else {
                    self.asm.mov_reg(true, Gpr(r), XZR);
                }
                continue;
            }
            let (base, at) = self.frame_at(self.slot_disp[ss.index()]);
            let size = func.stack_slot_size(ss) as i32;
            let mut off = 0;
            while off < size {
                self.asm.str_off(Size::S64, XZR, base, at + off, SCRATCH0);
                off += 8;
            }
        }

        // Copy incoming ABI parameters to their allocated places. An entry
        // besides the first has no block parameter of its own for a pinned one.
        let first = func.layout()[0] == entry;
        let mut params = func.block_params(entry).iter().copied();
        let mut gi = 0usize;
        let mut fi = 0usize;
        for (n, &t) in sig.params.iter().enumerate() {
            let pin = func.pinned_params().iter().position(|&k| k == n);
            let v = match pin {
                Some(k) if !first => func.pinned_values()[k].expect("a pinned parameter"),
                _ => params
                    .next()
                    .expect("a parameter for each of the signature's"),
            };
            if t.is_int() {
                // `CallConv::Pinned`'s come in their registers.
                if pin.is_some() && self.pinned_kept {
                    continue;
                }
                let pinned = self.pinned.contains(&Some(v));
                let arg = INT_ARGS[gi];
                gi += 1;
                if pinned || self.uses[v.index()] > 0 {
                    self.store_gpr(v, arg);
                }
            } else {
                let arg = FLOAT_ARGS[fi];
                fi += 1;
                if self.uses[v.index()] > 0 {
                    self.store_fpr(v, arg);
                }
            }
        }

        if self.pinned_saved {
            for (k, r) in PINS.into_iter().enumerate() {
                if self.pinned[k].is_some() {
                    let (base, off) = self.frame_at(self.pinned_disp[k]);
                    self.asm.str_off(Size::S64, r, base, off, SCRATCH0);
                }
            }
        }
    }

    // =========================================================================
    // Analysis & linear-scan register allocation
    // =========================================================================

    fn analyze(&mut self, func: &Function) {
        let nv = func.num_values();
        let nb = func.num_blocks();
        let ni = func.num_insts();

        self.spans.clear();
        self.spans.resize(nv, Span::default());
        self.order.clear();
        self.block_start.clear();
        self.block_start.resize(nb, UNSEEN);
        self.loops.clear();
        self.heads.clear();
        self.calls.clear();
        self.call_insts.clear();
        self.bad_call = false;
        self.plain_calls.clear();
        self.try_calls.clear();
        self.pad_calls.clear();
        self.has_internal_calls = false;
        (self.loses_pins, self.sets_pins) = (false, false);
        self.uses.clear();
        self.uses.resize(nv, 0);
        self.no_code.clear();
        self.no_code.resize(ni, false);
        self.konst.clear();
        self.konst.resize(nv, None);

        self.skip.clear();
        self.skip.resize(nv, false);
        self.clobbers.clear();
        self.call_result.clear();
        self.call_result.resize(nv, false);
        self.hint.clear();
        self.hint.resize(nv, None);
        self.call_hint.clear();
        self.call_hint.resize(nv, (UNSEEN, NO_REG));
        let ns = func.num_stack_slots();
        self.slot_uses.clear();
        self.slot_uses.resize(ns, 0);
        self.slot_reads.clear();
        self.slot_reads.resize(ns, 0);
        if let Some(slot) = func.frame_slot {
            self.slot_uses[slot.index()] = u32::MAX;
            self.slot_reads[slot.index()] += 1;
        }
        self.slot_ty.clear();
        self.slot_ty.resize(ns, None);
        self.slot_loads.clear();
        self.slot_stores.clear();
        self.set_first.clear();
        self.set_first.resize(ns, 0);
        // Per entry: slots read so far, and whether a call came.
        let mut read_first = std::mem::take(&mut self.read_first);
        read_first.clear();
        read_first.resize(ns, 0);
        self.entry_bit.clear();
        self.entry_bit.resize(nb, 0);
        if let Some(&first) = func.layout().first() {
            self.entry_bit[first.index()] = 1;
        }
        for (n, &(e, _)) in func.entries().iter().enumerate() {
            self.entry_bit[e.index()] = 2u64.checked_shl(n as u32).unwrap_or(0);
        }
        self.fused.clear();
        self.fused.resize(ni, false);
        self.adjacent.clear();
        self.adjacent.resize(ni, false);
        self.fused_as.clear();
        self.fused_as.resize(ni, None);
        self.is_bool.clear();
        self.is_bool.resize(nv, false);
        self.is_shift.clear();
        self.is_shift.resize(nv, false);
        self.fold.clear();
        self.fold.resize(ni, Fold::None);

        // Dominance-order check (ignoring unreachable blocks).
        self.seen_from_before.clear();
        self.seen_from_before.resize(nb, false);
        self.preds.clear();
        self.preds.resize(nb, 0);
        self.pred_pos.clear();
        self.pred_pos.resize(nb, 0);
        if let Some(&entry) = func.layout().first() {
            self.seen_from_before[entry.index()] = true;
        }
        for &(e, _) in func.entries() {
            self.seen_from_before[e.index()] = true;
        }
        let mut block_pos = std::mem::take(&mut self.block_pos);
        block_pos.clear();
        block_pos.resize(nb, u32::MAX);
        for (idx, &b) in func.layout().iter().enumerate() {
            block_pos[b.index()] = idx as u32;
        }
        self.dom_order = true;
        for (bi, &b) in func.layout().iter().enumerate() {
            let reachable = self.seen_from_before[b.index()];
            let Some(&last) = func.block_insts(b).last() else {
                continue;
            };
            for_each_target_block(func, last, |t| {
                self.preds[t.index()] += 1;
                self.pred_pos[t.index()] = bi as u32;
                let ti = block_pos[t.index()] as usize;
                if ti > bi {
                    if reachable {
                        self.seen_from_before[t.index()] = true;
                    }
                } else if reachable && !self.seen_from_before[t.index()] {
                    self.dom_order = false;
                }
            });
        }

        // Defer integer constants that fit in 32 bits or take one instruction
        // to build, so they emit no code at definition and fold as immediates
        // at uses (or are built into scratch when needed). One built at every
        // use costs more than a register in a loop.
        // Narrow constants are kept sign-extended from 32 bits: their upper
        // bits are unspecified. Arithmetic and compares of two constants that
        // fit in 32 bits fold. The same walk counts uses, and finds the loads
        // of what the code before has just stored or loaded (`take_known`).
        let mut known = std::mem::take(&mut self.known);
        // The slots whose address is taken, a bit each for the first 64.
        let bit = |slot: StackSlot| 1u64.checked_shl(slot.index() as u32).unwrap_or(0);
        let mut addressed = func.frame_slot.map_or(0, bit);
        self.taken.clear();
        self.slot_insts.clear();
        for (bi, &b) in func.layout().iter().enumerate() {
            // What is known holds on in a block that only the one before it
            // leads to.
            if func.is_entry(b)
                || self.preds[b.index()] != 1
                || self.pred_pos[b.index()] as usize + 1 != bi
            {
                known.clear();
            }
            for &inst in func.block_insts(b) {
                for_each_operand(func, inst, |v| {
                    self.uses[v.index()] += 1;
                });
                if let Some((sig, args)) = call_of(func, inst) {
                    let conv = sig.call_conv;
                    self.loses_pins |= func.pins_lost(conv, args).contains(&true);
                    if conv == CallConv::Pinned {
                        self.sets_pins |= func.signature.call_conv != conv;
                        // Made in its register by the call.
                        if func.pinned_step(args).is_some_and(|k| k != 0) {
                            self.uses[func.list(args)[1].index()] -= 1;
                        }
                    }
                    known.clear();
                }
                match *func.inst(inst) {
                    InstData::Iconst { ty, imm } => {
                        let c = stored_const(ty, imm);
                        if i32::try_from(c).is_ok() || imm64_insts(c as u64) == 1 {
                            self.konst[func.inst_results(inst)[0].index()] = Some(c);
                            self.no_code[inst.index()] = true;
                        }
                    }
                    InstData::Binary { op, args: [x, y] } => {
                        if let (Some(a), Some(b)) = (self.konst[x.index()], self.konst[y.index()])
                            && let (Ok(a), Ok(b)) = (i32::try_from(a), i32::try_from(b))
                            && let Some(c) = fold_binary(op, func.value_type(x), a, b)
                        {
                            self.konst[func.inst_results(inst)[0].index()] = Some(c as i64);
                            self.no_code[inst.index()] = true;
                        }
                    }
                    InstData::Icmp { cc, args: [x, y] } => {
                        if let (Some(a), Some(b)) = (self.konst[x.index()], self.konst[y.index()])
                            && let (Ok(a), Ok(b)) = (i32::try_from(a), i32::try_from(b))
                            && let Some(c) = fold_icmp(cc, func.value_type(x), a, b)
                        {
                            self.konst[func.inst_results(inst)[0].index()] = Some(c as i64);
                            self.no_code[inst.index()] = true;
                        }
                    }
                    InstData::StackAddr { slot, .. } => {
                        addressed |= bit(slot);
                        self.slot_insts.push(inst);
                    }
                    InstData::StackLoad { ty, slot, offset } => {
                        self.slot_insts.push(inst);
                        if ty == Type::I64 && offset == 0 {
                            known.read(slot, func.inst_results(inst)[0]);
                        }
                    }
                    InstData::StackStore { slot, .. } => {
                        known.slot_written(slot);
                        self.slot_insts.push(inst);
                    }
                    InstData::Load {
                        ty,
                        access,
                        addr,
                        offset,
                        ..
                    } if access == ty && ty.bytes() == 8 => {
                        let place = known.place(addr);
                        match known.find(place, offset) {
                            Some(held) if func.value_type(held.value) == ty => {
                                self.taken.push((inst, held.value, held.slots));
                            }
                            _ => known.note(place, offset, func.inst_results(inst)[0]),
                        }
                    }
                    InstData::Store {
                        value,
                        addr,
                        offset,
                        access,
                    } => {
                        let place = known.place(addr);
                        known.written(place, offset, access.bytes());
                        if access.bytes() == 8 && func.value_type(value) == access {
                            known.note(place, offset, value);
                        }
                    }
                    InstData::AtomicLoad { .. }
                    | InstData::AtomicStore { .. }
                    | InstData::AtomicRmw { .. }
                    | InstData::AtomicCas { .. }
                    | InstData::Fence
                    | InstData::CompilerFence => known.clear(),
                    _ => {}
                }
            }
        }
        self.known = known;

        self.take_known(func, addressed);
        self.drop_unused(func);

        self.fold_insts(func);
        self.fold_shifts(func);

        self.forward_loads(func);

        // Number positions in layout order and record intervals, calls, loops.
        let mut pos = 0u32;
        for (bi, &b) in func.layout().iter().enumerate() {
            let bstart = pos;
            self.block_start[b.index()] = bstart;
            pos += 1;
            for &v in func.block_params(b) {
                self.touch(v, bstart, b.index() as u32);
            }
            let ebit = self.entry_bit[b.index()];
            let mut called = false;
            for &inst in func.block_insts(b) {
                if self.no_code[inst.index()] {
                    continue;
                }
                let ord = pos;
                pos += 1;
                let fold = self.fold[inst.index()];
                // (A load that takes a value does not read its address.)
                if !matches!(fold, Fold::Fwd(_)) {
                    for_each_operand(func, inst, |v| {
                        self.touch(v, ord, b.index() as u32);
                    });
                }
                fold.for_each(|v| self.touch(v, ord, b.index() as u32));
                for &r in func.inst_results(inst) {
                    self.touch(r, ord, b.index() as u32);
                }
                // A copy prefers the register of what it copies.
                let copied = match *func.inst(inst) {
                    InstData::Binary {
                        op: BinaryOp::Iadd,
                        args: [x, y],
                    } => match (self.konst[x.index()], self.konst[y.index()]) {
                        (_, Some(0)) => Some(x),
                        (Some(0), _) => Some(y),
                        _ => None,
                    },
                    InstData::Convert {
                        op: ConvertOp::Ireduce,
                        arg,
                        ..
                    } => Some(arg),
                    InstData::Convert {
                        op: ConvertOp::Uextend,
                        arg,
                        ..
                    } if self.is_bool[arg.index()] => Some(arg),
                    _ => None,
                };
                if let Some(x) = copied {
                    self.hint[func.inst_results(inst)[0].index()] = Some(x);
                }
                match *func.inst(inst) {
                    InstData::StackLoad { .. }
                        if matches!(self.fold[inst.index()], Fold::Fwd(_)) => {}
                    InstData::StackLoad { ty, slot, offset } => {
                        self.slot_use(func, slot, Some(ty), offset);
                        self.slot_reads[slot.index()] += 1;
                        read_first[slot.index()] |= ebit;
                        let r = func.inst_results(inst)[0];
                        self.slot_loads.push((inst, r, slot, ord));
                    }
                    InstData::StackStore {
                        value,
                        slot,
                        offset,
                    } => {
                        self.slot_use(func, slot, Some(func.value_type(value)), offset);
                        self.slot_stores.push((ord, slot, value));
                        let whole = offset == 0
                            && func.value_type(value).bytes() == func.stack_slot_size(slot);
                        if ebit != 0 && whole && !called && (read_first[slot.index()] & ebit) == 0 {
                            self.set_first[slot.index()] |= ebit;
                        }
                    }
                    InstData::StackAddr { slot, .. } => {
                        self.slot_use(func, slot, None, 0);
                        read_first[slot.index()] |= ebit;
                    }
                    InstData::Call { .. }
                    | InstData::CallIndirect { .. }
                    | InstData::TryCall { .. }
                    | InstData::TryCallIndirect { .. } => called = true,
                    _ => {}
                }
                if let Fold::Slot(slot, _) = self.fold[inst.index()] {
                    self.slot_use(func, slot, None, 0);
                    read_first[slot.index()] |= ebit;
                }
                if matches!(
                    func.inst(inst),
                    InstData::Call { .. }
                        | InstData::CallIndirect { .. }
                        | InstData::TryCall { .. }
                        | InstData::TryCallIndirect { .. }
                        | InstData::AtomicRmw { .. }
                        | InstData::AtomicCas { .. }
                ) {
                    self.clobbers.push(ord);
                }
                if let Some((sig, args)) = call_of(func, inst) {
                    for &r in func.inst_results(inst) {
                        self.call_result[r.index()] = true;
                    }
                    self.plain_calls.push(ord);
                    let args = func.list(args);
                    let (mut gi, mut fi) = (0, 0);
                    let pins = pins_of(sig.call_conv);
                    for (&a, &t) in args.iter().zip(&sig.params).skip(pins) {
                        let k = if t.is_int() {
                            gi += 1;
                            NUM_CALLER_GPR + gi - 1
                        } else {
                            fi += 1;
                            NUM_CALLER_FPR + fi - 1
                        };
                        self.call_hint[a.index()] = (ord, k as u8);
                    }
                }
                match *func.inst(inst) {
                    InstData::Call { func: f, .. } => {
                        self.calls.push(ord);
                        self.call_insts.push(inst);
                        self.bad_call |= unsupported_call(&func.func_ref(f).sig);
                        if func.func_ref(f).sig.call_conv.is_internal() {
                            self.has_internal_calls = true;
                            self.try_calls.push(ord);
                        }
                    }
                    InstData::CallIndirect { sig, .. } => {
                        self.calls.push(ord);
                        self.call_insts.push(inst);
                        self.bad_call |= unsupported_call(func.sig_ref(sig));
                        if func.sig_ref(sig).call_conv.is_internal() {
                            self.has_internal_calls = true;
                            self.try_calls.push(ord);
                        }
                    }
                    InstData::TryCall { func: f, dests, .. } => {
                        self.calls.push(ord);
                        self.call_insts.push(inst);
                        self.bad_call |= unsupported_call(&func.func_ref(f).sig);
                        if func.func_ref(f).sig.call_conv.is_internal() {
                            self.has_internal_calls = true;
                            self.try_calls.push(ord);
                        } else {
                            self.pad_calls.push(ord);
                        }
                        pos += 1;
                        self.touch_try_edges(func, dests, ord + 1, b);
                    }
                    InstData::TryCallIndirect { sig, dests, .. } => {
                        self.calls.push(ord);
                        self.call_insts.push(inst);
                        self.bad_call |= unsupported_call(func.sig_ref(sig));
                        if func.sig_ref(sig).call_conv.is_internal() {
                            self.has_internal_calls = true;
                            self.try_calls.push(ord);
                        } else {
                            self.pad_calls.push(ord);
                        }
                        pos += 1;
                        self.touch_try_edges(func, dests, ord + 1, b);
                    }
                    InstData::Jump { dest } => {
                        self.touch_edge_params(func, dest.block, dest.args, ord, false);
                    }
                    // A value returned asks for the register it returns in,
                    // as one passed to a call does.
                    InstData::Return { args } => {
                        if let Some(&v) = func.list(args).first() {
                            let k = match func.value_type(v).is_int() {
                                true => NUM_CALLER_GPR,
                                false => NUM_CALLER_FPR,
                            };
                            self.call_hint[v.index()] = (ord, k as u8);
                        }
                    }
                    InstData::Brif {
                        then_dest,
                        else_dest,
                        ..
                    } => {
                        self.touch_edge_params(func, then_dest.block, then_dest.args, ord, false);
                        self.touch_edge_params(func, else_dest.block, else_dest.args, ord, false);
                    }
                    InstData::BrTable { table, .. } => {
                        let jt = func.jump_table(table);
                        self.touch_edge_params(func, jt.default.block, jt.default.args, ord, false);
                        for t in &jt.targets {
                            self.touch_edge_params(func, t.block, t.args, ord, false);
                        }
                    }
                    _ => {}
                }
            }
            // Record back edges as loops.
            if let Some(&last) = func.block_insts(b).last() {
                let end_ord = pos - 1;
                for_each_target_block(func, last, |t| {
                    let ti = block_pos[t.index()] as usize;
                    if ti <= bi {
                        let start = self.block_start[t.index()];
                        if start != UNSEEN {
                            self.loops.push((start, end_ord));
                            let jump = matches!(func.inst(last), InstData::Jump { .. });
                            self.heads.push((start, end_ord, jump));
                        }
                    }
                });
            }
        }

        self.read_first = read_first;
        self.block_pos = block_pos;

        self.heads.sort_unstable();

        // Merge overlapping loops when !dom_order.
        if !self.dom_order && !self.loops.is_empty() {
            self.loops.sort_unstable();
            let mut merged: Vec<(u32, u32)> = Vec::with_capacity(self.loops.len());
            for (s, e) in self.loops.drain(..) {
                if let Some(last) = merged.last_mut()
                    && s <= last.1
                {
                    last.1 = last.1.max(e);
                } else {
                    merged.push((s, e));
                }
            }
            self.loops = merged;
        }

        // Widen cross-block intervals over loops.
        for &v in &self.order {
            let sp = &mut self.spans[v.index()];
            sp.lo = sp.first;
            sp.hi = sp.last;
            // `use_hi` is `last` but for a block parameter, whose reads are
            // all after the write of each entry to its block when they are
            // in that block.
            if sp.home != SHARED {
                continue;
            }
            // In dominance order, a loop whose head is `v`'s block writes a
            // parameter `v` on every back edge: it is not read after the
            // last read before them, whatever is in its register.
            let own = match func.value_def(v) {
                ValueDef::Param(b, _) if self.dom_order => self.block_start[b.index()],
                _ => UNSEEN,
            };
            for &(ls, le) in &self.loops {
                if self.dom_order {
                    // Defined before the loop's head and live there: all
                    // through it. The loops come in order of their ends, and
                    // one may widen it into the next: a block of a loop may be
                    // laid out after its end, and jump back into it.
                    if sp.first <= ls && sp.hi >= ls && sp.hi < le {
                        sp.hi = le;
                    }
                    if ls != own && sp.first <= ls && sp.use_hi >= ls && sp.use_hi < le {
                        sp.use_hi = le;
                    }
                } else if sp.lo <= le && sp.hi >= ls {
                    sp.lo = sp.lo.min(ls);
                    sp.hi = sp.hi.max(le);
                }
            }
            if own == UNSEEN {
                sp.use_hi = sp.hi;
            }
        }
    }

    /// Has the loads in `taken` take the value known to be in their place: the
    /// one the function has just stored there, or loaded from there, also in
    /// the blocks before if only they lead here. Not where that rests on a
    /// slot being apart from all other memory that is one of those `addressed`.
    fn take_known(&mut self, func: &Function, addressed: u64) {
        for k in 0..self.taken.len() {
            let (load, v, slots) = self.taken[k];
            if slots & addressed != 0 {
                continue;
            }
            for_each_operand(func, load, |addr| self.uses[addr.index()] -= 1);
            self.uses[v.index()] += 1;
            self.fold[load.index()] = Fold::Fwd(v);
            self.hint[func.inst_results(load)[0].index()] = Some(v);
        }
    }

    /// Marks the instructions whose results nothing uses, and which do nothing
    /// else, as making no code: the last first, as one may leave an earlier
    /// one's result unused. A store into a slot nothing reads is none either,
    /// and no use of its value, so the two alternate until no slot is left.
    fn drop_unused(&mut self, func: &Function) {
        loop {
            for &b in func.layout().iter().rev() {
                for &inst in func.block_insts(b).iter().rev() {
                    if self.no_code[inst.index()] {
                        continue;
                    }
                    let res = func.inst_results(inst);
                    if res.is_empty() || res.iter().any(|v| self.uses[v.index()] != 0) {
                        continue;
                    }
                    if let Fold::Fwd(v) = self.fold[inst.index()] {
                        self.no_code[inst.index()] = true;
                        self.uses[v.index()] -= 1;
                    } else if is_pure(func.inst(inst)) {
                        if let InstData::IsLinked { func: f } = *func.inst(inst) {
                            self.links_read.push(func.func_ref(f).id);
                        }
                        self.no_code[inst.index()] = true;
                        for_each_operand(func, inst, |v| {
                            self.uses[v.index()] -= 1;
                        });
                    }
                }
            }
            if !self.drop_unread_stores(func) {
                return;
            }
        }
    }

    /// Drops the stores into slots nothing reads; whether that left a value
    /// unused.
    fn drop_unread_stores(&mut self, func: &Function) -> bool {
        if func.num_stack_slots() == 0 {
            return false;
        }
        let mut read = std::mem::take(&mut self.slot_bad);
        read.clear();
        read.resize(func.num_stack_slots(), false);
        if let Some(slot) = func.frame_slot {
            read[slot.index()] = true;
        }
        let mut stores = std::mem::take(&mut self.fwd_stores);
        stores.clear();
        for &inst in &self.slot_insts {
            if self.no_code[inst.index()] {
                continue;
            }
            match *func.inst(inst) {
                InstData::StackLoad { slot, .. } | InstData::StackAddr { slot, .. } => {
                    read[slot.index()] = true
                }
                _ => stores.push(inst),
            }
        }
        let mut unused = false;
        for &inst in &stores {
            if let InstData::StackStore { slot, value, .. } = *func.inst(inst)
                && !read[slot.index()]
            {
                self.no_code[inst.index()] = true;
                self.uses[value.index()] -= 1;
                unused |= self.uses[value.index()] == 0;
            }
        }
        self.slot_bad = read;
        self.fwd_stores = stores;
        unused
    }

    /// Folds instructions into those that use them, after dead code is
    /// known: address arithmetic into loads and stores, a `band` into a
    /// compare with 0 (`tst`), and a compare into the `brif` or `select` right
    /// after it, which then reads the flags.
    fn fold_insts(&mut self, func: &Function) {
        let ns = func.num_stack_slots();
        self.slot_bad.clear();
        self.slot_bad.resize(ns, false);
        if let Some(slot) = func.frame_slot {
            self.slot_bad[slot.index()] = true;
        }
        self.slot_nloads.clear();
        self.slot_nloads.resize(ns, 0);
        self.slot_nstores.clear();
        self.slot_nstores.resize(ns, 0);
        self.fwd_cands.clear();
        self.splits.clear();
        self.fwd_stores.clear();
        self.fwd_end.clear();
        self.fwd_end_at.clear();
        self.fwd_end_at.resize(func.num_blocks(), (0, 0));
        let layout = func.layout();
        let (mut prev, mut before, mut last): (Option<Inst>, _, _) = (None, None, None);
        for (bi, &b) in layout.iter().enumerate() {
            // A block reached only from one before it starts with the
            // stores that block ends with.
            let p = self.pred_pos[b.index()] as usize;
            if func.is_entry(b) || self.preds[b.index()] != 1 || p + 1 != bi {
                self.fwd_live.clear();
                if !func.is_entry(b) && self.preds[b.index()] == 1 && p < bi {
                    let (lo, hi) = self.fwd_end_at[layout[p].index()];
                    self.fwd_live
                        .extend_from_slice(&self.fwd_end[lo as usize..hi as usize]);
                }
            }
            // `prev` is the last compare, or other instruction that changes the
            // flags, `before` the one before it, `last` the last instruction:
            // in the block before too, if its code runs on into this one's.
            if !self.follows(func, bi) {
                (prev, before, last) = (None, None, None);
            }
            let mut quotient: Option<(BinaryOp, [Value; 2], Value)> = None;
            // The last `band` or `bor` of bools that the flags do not make, and
            // whether the block's branch is a `Split`.
            let (mut joined, mut split) = (None, false);
            for &inst in func.block_insts(b) {
                if self.no_code[inst.index()] {
                    continue;
                }
                match *func.inst(inst) {
                    InstData::Icmp { .. } | InstData::Fcmp { .. } => {
                        self.is_bool[func.inst_results(inst)[0].index()] = true;
                    }
                    InstData::Overflow { .. } => {
                        self.is_bool[func.inst_results(inst)[1].index()] = true;
                    }
                    InstData::Binary {
                        op: BinaryOp::Ishl | BinaryOp::Ushr | BinaryOp::Sshr,
                        args: [_, c],
                    } if self.konst[c.index()].is_some() => {
                        self.is_shift[func.inst_results(inst)[0].index()] = true;
                    }
                    InstData::Binary {
                        op: BinaryOp::Imul,
                        args: [x, y],
                    } if self.konst[x.index()].is_none() && self.konst[y.index()].is_none() => {
                        self.is_shift[func.inst_results(inst)[0].index()] = true;
                    }
                    InstData::Binary {
                        op: op @ (BinaryOp::Sdiv | BinaryOp::Udiv),
                        args,
                    } => quotient = Some((op, args, func.inst_results(inst)[0])),
                    InstData::Binary {
                        op: op @ (BinaryOp::Srem | BinaryOp::Urem),
                        args,
                    } => {
                        // `x % y` is `x - (x / y) * y`, with the quotient
                        // taken before in the block.
                        let by = match op {
                            BinaryOp::Srem => BinaryOp::Sdiv,
                            _ => BinaryOp::Udiv,
                        };
                        if let Some((o, a, q)) = quotient
                            && (o, a) == (by, args)
                            && func.value_type(q).bits() >= 32
                        {
                            self.fold[inst.index()] = Fold::Rem(q);
                            self.uses[q.index()] += 1;
                        }
                    }
                    InstData::StackStore {
                        value,
                        slot,
                        offset,
                    } => {
                        if offset != 0
                            || func.value_type(value).bytes() != func.stack_slot_size(slot)
                        {
                            self.slot_bad[slot.index()] = true;
                        }
                        self.fwd_stores.push(inst);
                        self.slot_nstores[slot.index()] += 1;
                        if let Some(e) = self.fwd_live.iter_mut().find(|e| e.0 == slot) {
                            e.1 = value;
                        } else if self.fwd_live.len() < 8 {
                            self.fwd_live.push((slot, value));
                        }
                    }
                    InstData::StackLoad { ty, slot, offset } => {
                        if offset != 0 || ty.bytes() != func.stack_slot_size(slot) {
                            self.slot_bad[slot.index()] = true;
                        }
                        self.slot_nloads[slot.index()] += 1;
                        if let Some(&(_, v)) = self.fwd_live.iter().find(|e| e.0 == slot)
                            && func.value_type(v) == ty
                        {
                            self.fwd_cands.push((inst, v));
                        }
                    }
                    InstData::StackAddr { slot, .. } => self.slot_bad[slot.index()] = true,
                    InstData::Binary {
                        op: op @ (BinaryOp::Band | BinaryOp::Bor | BinaryOp::Bxor),
                        args: [x, y],
                    } if self.is_bool[x.index()] || self.is_bool[y.index()] => {
                        let r = func.inst_results(inst)[0];
                        let bit = |v: Value| match self.konst[v.index()] {
                            Some(k) => matches!(k, 0 | 1),
                            None => self.is_bool[v.index()],
                        };
                        if bit(x) && bit(y) {
                            self.is_bool[r.index()] = true;
                            if op == BinaryOp::Bxor {
                            } else if self.find_split(func, b, r, [x, y]) {
                                split = true;
                            } else if let Some(p) = prev
                                && self.join_bools(func, inst, op, [x, y], p, before)
                            {
                                prev = Some(inst);
                            } else {
                                joined = Some((r, inst));
                            }
                        }
                    }
                    // With an operand shifted by a constant before it.
                    InstData::Binary {
                        op:
                            BinaryOp::Iadd
                            | BinaryOp::Isub
                            | BinaryOp::Band
                            | BinaryOp::Bor
                            | BinaryOp::Bxor,
                        args: [x, y],
                    } if self.is_shift[x.index()] || self.is_shift[y.index()] => {
                        self.alu_insts.push(inst)
                    }
                    _ => {}
                }
                match *func.inst(inst) {
                    InstData::Brif { .. } if split => {}
                    InstData::Load {
                        addr,
                        offset,
                        access,
                        ..
                    } if self.fold[inst.index()] == Fold::None => {
                        self.fold_addr(func, inst, addr, offset, access)
                    }
                    InstData::Store {
                        value,
                        addr,
                        offset,
                        access,
                    } if value != addr => self.fold_addr(func, inst, addr, offset, access),
                    InstData::AtomicLoad { addr, .. } => self.fold_atomic_addr(func, inst, addr),
                    InstData::AtomicStore { value, addr } if value != addr => {
                        self.fold_atomic_addr(func, inst, addr)
                    }
                    InstData::Icmp { cc, args: [x, y] }
                        if matches!(cc, IntCC::Eq | IntCC::Ne)
                            && self.konst[y.index()] == Some(0)
                            && self.uses[x.index()] == 1 =>
                    {
                        if let ValueDef::Result(d, 0) = func.value_def(x)
                            && !self.no_code[d.index()]
                            && self.fold[d.index()] == Fold::None
                            && let InstData::Binary {
                                op: BinaryOp::Band,
                                args: [p, q],
                            } = *func.inst(d)
                        {
                            self.no_code[d.index()] = true;
                            self.skip[x.index()] = true;
                            self.uses[x.index()] = 0;
                            self.fold[inst.index()] = Fold::Tst(p, q);
                        }
                    }
                    // Of a bool in the flags and one that is not.
                    InstData::Brif { cond, .. } | InstData::Select { cond, .. }
                        if let Some((r, d)) = joined
                            && r == cond
                            && self.uses[cond.index()] == 1
                            && let Some(p) = prev
                            && let Some(b) = self.flag_bool(func, p)
                            && self.uses[b.index()] == 1
                            && let InstData::Binary { args: [x, y], .. } = *func.inst(d)
                            && (x == b) != (y == b)
                            && let other = if x == b { y } else { x }
                            && self.konst[other.index()].is_none() =>
                    {
                        self.fold[d.index()] = Fold::WithFlags(other);
                        self.fused[p.index()] = true;
                        self.skip[b.index()] = true;
                        self.fused[d.index()] = true;
                        self.skip[cond.index()] = true;
                    }
                    // Of a `band`, which is tested instead.
                    InstData::Brif { cond, .. }
                        if self.uses[cond.index()] == 1
                            && let ValueDef::Result(d, 0) = func.value_def(cond)
                            && !self.no_code[d.index()]
                            && self.fold[d.index()] == Fold::None
                            && let InstData::Binary {
                                op: BinaryOp::Band,
                                args: [p, q],
                            } = *func.inst(d) =>
                    {
                        self.no_code[d.index()] = true;
                        self.skip[cond.index()] = true;
                        self.uses[cond.index()] = 0;
                        self.fold[inst.index()] = Fold::Tst(p, q);
                    }
                    InstData::Brif { cond, .. } | InstData::Select { cond, .. }
                        if self.uses[cond.index()] == 1 && prev.is_some() =>
                    {
                        let p = prev.expect("prev");
                        let flag = |q: Inst| self.flag_bool(func, q);
                        // `icmp eq/ne x, 0` of the bool `x` the compare
                        // before made: the branch reads that compare's flags.
                        if flag(p) == Some(cond)
                            && let InstData::Icmp { cc, args: [x, z] } = *func.inst(p)
                            && matches!(cc, IntCC::Eq | IntCC::Ne)
                            && self.konst[z.index()] == Some(0)
                            && self.fold[p.index()] == Fold::None
                            && self.uses[x.index()] == 1
                            && let Some(q) = before
                            && flag(q) == Some(x)
                        {
                            self.no_code[p.index()] = true;
                            self.skip[x.index()] = true;
                            self.skip[cond.index()] = true;
                            self.fused[q.index()] = true;
                            self.fused_as[q.index()] = Some((cond, cc == IntCC::Eq));
                        } else if flag(p) == Some(cond) {
                            self.fused[p.index()] = true;
                            self.adjacent[p.index()] =
                                last == Some(p) && matches!(func.inst(inst), InstData::Brif { .. });
                            self.skip[cond.index()] = true;
                        }
                    }
                    _ => {}
                }
                // The last compare stays the one the flags hold over
                // instructions that leave them alone. (A jump is no code where
                // that counts, `follows`.)
                if matches!(func.inst(inst), InstData::Jump { .. }) {
                    break;
                }
                if !keeps_flags(func.inst(inst)) {
                    before = prev;
                    prev = Some(inst);
                }
                last = Some(inst);
            }
            let lo = self.fwd_end.len() as u32;
            self.fwd_end.extend_from_slice(&self.fwd_live);
            self.fwd_end_at[b.index()] = (lo, self.fwd_end.len() as u32);
        }
    }

    /// Whether the branch that ends `block` is better made two (`split::find`),
    /// where `r`, of `args`, joins two bools: if a block after it would only
    /// test the first one again. (Otherwise `join_bools` takes a branch less.)
    fn find_split(&mut self, func: &Function, block: Block, r: Value, args: [Value; 2]) -> bool {
        let uses = |v: Value| self.uses[v.index()];
        if args.map(uses).iter().sum::<u32>() != 3 || uses(r) != 1 {
            return false;
        }
        let code = |i: Inst| !self.no_code[i.index()];
        let ways_in = |b: Block| self.preds[b.index()];
        let Some(s) = split::find(func, block, code, uses, ways_in) else {
            return false;
        };
        if s.past.is_none() || func.inst_results(s.join)[0] != r {
            return false;
        }
        // Both compares are made by the branch.
        for i in [s.first, s.second] {
            self.fused[i.index()] = true;
            self.adjacent[i.index()] = true;
            self.skip[func.inst_results(i)[0].index()] = true;
        }
        self.skip[r.index()] = true;
        let &brif = func.block_insts(block).last().expect("a branch");
        self.fold[brif.index()] = Fold::Split(self.splits.len() as u32);
        self.splits.push(s);
        true
    }

    /// The bool that the flags say after `inst`, if they do.
    #[inline(always)]
    fn flag_bool(&self, func: &Function, inst: Inst) -> Option<Value> {
        let results = func.inst_results(inst);
        match *func.inst(inst) {
            InstData::Icmp { .. } | InstData::Fcmp { .. } => Some(results[0]),
            InstData::Overflow { .. } => Some(results[1]),
            _ if matches!(self.fold[inst.index()], Fold::InFlags) => Some(results[0]),
            _ => None,
        }
    }

    /// `inst`, a `band` or `bor` of the bools `args`: lets the flags make it, if
    /// it joins what they say after `p`, the last instruction that changes them,
    /// with a constant that leaves that as it is, or with what they say after
    /// `before`, the one before that. The compare `p` then depends on the one
    /// before (`ccmp`). Gives whether the flags say it.
    fn join_bools(
        &mut self,
        func: &Function,
        inst: Inst,
        op: BinaryOp,
        args: [Value; 2],
        p: Inst,
        before: Option<Inst>,
    ) -> bool {
        let [x, y] = args;
        let Some(b) = self.flag_bool(func, p) else {
            return false;
        };
        if self.uses[b.index()] != 1 || (x == b) == (y == b) {
            return false;
        }
        let a = if x == b { y } else { x };
        let neutral = i64::from(op == BinaryOp::Band);
        if self.konst[a.index()] == Some(neutral) {
            // Nothing to add.
        } else if let Some(q) = before
            && self.flag_bool(func, q) == Some(a)
            && matches!(func.inst(p), InstData::Icmp { .. } | InstData::Fcmp { .. })
            && self.fold[p.index()] == Fold::None
        {
            self.fold[p.index()] = Fold::OnFlags(op == BinaryOp::Bor);
            if self.uses[a.index()] == 1 {
                self.fused[q.index()] = true;
                self.skip[a.index()] = true;
            }
        } else {
            return false;
        }
        self.fused[p.index()] = true;
        self.skip[b.index()] = true;
        self.fold[inst.index()] = Fold::InFlags;
        true
    }

    /// Whether the code of the block before `bi` in the layout ends with a jump
    /// to it that is no code, and nothing else goes there: the flags are then
    /// as that left them.
    fn follows(&self, func: &Function, bi: usize) -> bool {
        let layout = func.layout();
        let b = layout[bi];
        !func.is_entry(b)
            && self.preds[b.index()] == 1
            && self.pred_pos[b.index()] as usize + 1 == bi
            && func.is_cold(b) == func.is_cold(layout[bi - 1])
            && matches!(
                func.block_insts(layout[bi - 1]).last().map(|&i| func.inst(i)),
                Some(InstData::Jump { dest }) if func.list(dest.args).is_empty()
            )
    }

    /// Whether a jump to `to` without arguments is no code, the block `next`
    /// coming next, and nothing else goes there or to a block between that is
    /// left out.
    fn runs_on(&self, func: &Function, mut to: Block, next: Option<Block>) -> bool {
        while self.preds[to.index()] == 1 {
            if next == Some(to) {
                return true;
            }
            match func.block_insts(to).last().map(|&i| func.inst(i)) {
                Some(InstData::Jump { dest }) if self.left_out[to.index()] => to = dest.block,
                _ => return false,
            }
        }
        false
    }

    /// A load of a slot takes the value stored there last instead, when the
    /// store is in its block or in one before it from which alone the
    /// blocks in between are reached (`fold_insts` found these), and the
    /// slot is never addressed or used other than whole. The load becomes a
    /// copy, which usually takes the value's register, and the stores to a
    /// slot all of whose loads are forwarded are left out. The host passes
    /// values between blocks through such slots. Not for a slot used 4
    /// times or more, which may be a variable in a register (`choose_vars`):
    /// a load of that is usually no code, and a value stored is computed in
    /// its register.
    fn forward_loads(&mut self, func: &Function) {
        let mut forwarded = std::mem::take(&mut self.slot_fwd);
        forwarded.clear();
        forwarded.resize(func.num_stack_slots(), 0);
        for &(load, v) in &self.fwd_cands {
            let InstData::StackLoad { slot, .. } = *func.inst(load) else {
                continue;
            };
            let k = slot.index();
            if self.slot_bad[k] || self.slot_nloads[k] + self.slot_nstores[k] >= 4 {
                continue;
            }
            self.fold[load.index()] = Fold::Fwd(v);
            self.hint[func.inst_results(load)[0].index()] = Some(v);
            forwarded[slot.index()] += 1;
        }
        for &st in &self.fwd_stores {
            let InstData::StackStore { slot, .. } = *func.inst(st) else {
                continue;
            };
            let k = slot.index();
            if !self.slot_bad[k] && forwarded[k] > 0 && forwarded[k] == self.slot_nloads[k] {
                self.no_code[st.index()] = true;
            }
        }
        self.slot_fwd = forwarded;
    }

    /// Folds a shift by a constant, used only once, into the integer
    /// `iadd`, `isub`, `band`, `bor` or `bxor` that uses it: as a shifted
    /// operand; with the opposite shift of the same value, as a rotation;
    /// as `ubfx` for a `band` of a shift right with a mask of low bits.
    /// After `fold_insts`, whose folds look through the instructions they
    /// take and so come first.
    fn fold_shifts(&mut self, func: &Function) {
        let mut insts = std::mem::take(&mut self.alu_insts);
        for &inst in &insts {
            if self.no_code[inst.index()] || self.fold[inst.index()] != Fold::None {
                continue;
            }
            let InstData::Binary { op, args: [x, y] } = *func.inst(inst) else {
                continue;
            };
            let ty = func.value_type(x);
            if ty != Type::I64 && ty != Type::I32 {
                continue;
            }
            if let Some(fold) = self.shift_fold(func, op, ty.bits() as u8, x, y) {
                self.fold[inst.index()] = fold;
            }
        }
        insts.clear();
        self.alu_insts = insts;
    }

    /// The fold of `fold_shifts` for `op` on `x` and `y`, if there is one,
    /// with the shifts it takes marked as having no code.
    fn shift_fold(
        &mut self,
        func: &Function,
        op: BinaryOp,
        bits: u8,
        x: Value,
        y: Value,
    ) -> Option<Fold> {
        // A shift by a constant, not 0, used only here: its instruction,
        // kind, operand and amount.
        let shift = |me: &Self, v: Value| -> Option<(Inst, Shift, Value, u8)> {
            if me.uses[v.index()] != 1 || me.konst[v.index()].is_some() {
                return None;
            }
            let ValueDef::Result(sd, 0) = func.value_def(v) else {
                return None;
            };
            if me.no_code[sd.index()] {
                return None;
            }
            let InstData::Binary { op, args: [a, c] } = *func.inst(sd) else {
                return None;
            };
            let n = (me.konst[c.index()]? as u8) & (bits - 1);
            let kind = match op {
                BinaryOp::Ishl => Shift::Lsl,
                BinaryOp::Ushr => Shift::Lsr,
                BinaryOp::Sshr => Shift::Asr,
                _ => return None,
            };
            (n != 0).then_some((sd, kind, a, n))
        };
        // A product used only here: its instruction and operands.
        let product = |me: &Self, v: Value| -> Option<(Inst, Value, Value)> {
            let ValueDef::Result(d, 0) = func.value_def(v) else {
                return None;
            };
            match *func.inst(d) {
                InstData::Binary {
                    op: BinaryOp::Imul,
                    args: [p, q],
                } if me.uses[v.index()] == 1
                    && !me.no_code[d.index()]
                    && me.konst[p.index()].is_none()
                    && me.konst[q.index()].is_none() =>
                {
                    Some((d, p, q))
                }
                _ => None,
            }
        };
        let (kx, ky) = (self.konst[x.index()], self.konst[y.index()]);
        let take = |me: &mut Self, v: Value, sd: Inst| {
            me.no_code[sd.index()] = true;
            me.skip[v.index()] = true;
            me.uses[v.index()] = 0;
        };
        if kx.is_some() || ky.is_some() {
            // `band` with a mask of low bits, of a shift right.
            let (v, k) = match (kx, ky) {
                (_, Some(k)) => (x, k),
                (Some(k), None) => (y, k),
                _ => unreachable!(),
            };
            let m = if bits == 64 {
                k as u64
            } else {
                k as u32 as u64
            };
            if op != BinaryOp::Band || m == 0 || m & m.wrapping_add(1) != 0 {
                return None;
            }
            let (sd, kind, a, n) = shift(self, v)?;
            if kind != Shift::Lsr {
                return None;
            }
            take(self, v, sd);
            let width = (m.count_ones() as u8).min(bits - n);
            return Some(Fold::Ubfx(a, n, width));
        }
        if matches!(op, BinaryOp::Iadd | BinaryOp::Isub) {
            if let Some((d, p, q)) = product(self, y) {
                take(self, y, d);
                return Some(Fold::Mul(x, p, q));
            }
            if op == BinaryOp::Iadd
                && let Some((d, p, q)) = product(self, x)
            {
                take(self, x, d);
                return Some(Fold::Mul(y, p, q));
            }
        }
        let (sx, sy) = (shift(self, x), shift(self, y));
        if op != BinaryOp::Isub
            && op != BinaryOp::Band
            && let (Some((dx, kx, ax, nx)), Some((dy, ky, ay, ny))) = (sx, sy)
            && ax == ay
            && nx + ny == bits
        {
            let r = match (kx, ky) {
                (Shift::Lsl, Shift::Lsr) => Some(ny),
                (Shift::Lsr, Shift::Lsl) => Some(nx),
                _ => None,
            };
            if let Some(r) = r {
                take(self, x, dx);
                take(self, y, dy);
                return Some(Fold::Rot(ax, r));
            }
        }
        if let Some((sd, kind, a, n)) = sy {
            take(self, y, sd);
            return Some(Fold::Shifted(x, a, kind, n));
        }
        if op != BinaryOp::Isub
            && let Some((sd, kind, a, n)) = sx
        {
            take(self, x, sd);
            return Some(Fold::Shifted(y, a, kind, n));
        }
        None
    }

    /// Folds what makes the address of a load or store into it: a
    /// `stack_addr`, an `iadd` of a constant, or an `iadd` of an index
    /// (shifted by the access size).
    fn fold_addr(&mut self, func: &Function, inst: Inst, addr: Value, offset: i32, access: Type) {
        let ValueDef::Result(d, 0) = func.value_def(addr) else {
            return;
        };
        if self.no_code[d.index()] {
            return;
        }
        let fold = match *func.inst(d) {
            InstData::StackAddr { slot, offset: o } => {
                let Some(off) = o.checked_add(offset) else {
                    return;
                };
                self.slot_bad[slot.index()] = true;
                Fold::Slot(slot, off)
            }
            InstData::Binary {
                op: BinaryOp::Iadd,
                args: [x, y],
            } if self.uses[addr.index()] == 1 => {
                let (base, k) = match (self.konst[x.index()], self.konst[y.index()]) {
                    (_, Some(k)) => (x, Some(k)),
                    (Some(k), None) => (y, Some(k)),
                    (None, None) => (x, None),
                };
                if let Some(k) = k {
                    let Some(off) = i32::try_from(k).ok().and_then(|k| k.checked_add(offset))
                    else {
                        return;
                    };
                    if self.konst[base.index()].is_some() {
                        return;
                    }
                    // A slot's address plus a constant.
                    if let ValueDef::Result(sd, 0) = func.value_def(base)
                        && !self.no_code[sd.index()]
                        && let InstData::StackAddr { slot, offset: o } = *func.inst(sd)
                        && let Some(off) = o.checked_add(off)
                    {
                        self.uses[base.index()] -= 1;
                        if self.uses[base.index()] == 0 {
                            self.no_code[sd.index()] = true;
                            self.skip[base.index()] = true;
                        }
                        self.slot_bad[slot.index()] = true;
                        Fold::Slot(slot, off)
                    } else {
                        Fold::Reg(base, off)
                    }
                } else {
                    if offset != 0 {
                        return;
                    }
                    let scale = access.bytes().trailing_zeros() as i64;
                    let shifted = |me: &Self, v: Value| -> Option<(Inst, Value)> {
                        let ValueDef::Result(sd, 0) = func.value_def(v) else {
                            return None;
                        };
                        if me.no_code[sd.index()] || me.uses[v.index()] != 1 || scale == 0 {
                            return None;
                        }
                        match *func.inst(sd) {
                            InstData::Binary {
                                op: BinaryOp::Ishl,
                                args: [i, c],
                            } if me.konst[c.index()] == Some(scale) => Some((sd, i)),
                            InstData::Binary {
                                op: BinaryOp::Imul,
                                args: [i, c],
                            } if me.konst[c.index()] == Some(1 << scale) => Some((sd, i)),
                            _ => None,
                        }
                    };
                    if let Some((sd, i)) = shifted(self, y) {
                        self.no_code[sd.index()] = true;
                        self.skip[y.index()] = true;
                        Fold::Index(x, i, true)
                    } else if let Some((sd, i)) = shifted(self, x) {
                        self.no_code[sd.index()] = true;
                        self.skip[x.index()] = true;
                        Fold::Index(y, i, true)
                    } else {
                        Fold::Index(x, y, false)
                    }
                }
            }
            _ => return,
        };
        self.uses[addr.index()] -= 1;
        if self.uses[addr.index()] == 0 {
            self.no_code[d.index()] = true;
            self.skip[addr.index()] = true;
        }
        self.fold[inst.index()] = fold;
    }

    /// Folds `iadd(base, imm)` into an `AtomicLoad` or `AtomicStore`:
    /// always for `imm == 0`, and for `-256..=255` when the host has ARMv8.4-A
    /// `rcpc2` (`ldapur` / `stlur`).
    fn fold_atomic_addr(&mut self, func: &Function, inst: Inst, addr: Value) {
        if self.uses[addr.index()] != 1 {
            return;
        }
        let ValueDef::Result(d, 0) = func.value_def(addr) else {
            return;
        };
        if self.no_code[d.index()] {
            return;
        }
        let InstData::Binary {
            op: BinaryOp::Iadd,
            args: [x, y],
        } = *func.inst(d)
        else {
            return;
        };
        let (base, k) = match (self.konst[x.index()], self.konst[y.index()]) {
            (_, Some(k)) if self.konst[x.index()].is_none() => (x, k),
            (Some(k), None) => (y, k),
            _ => return,
        };
        let ok = k == 0 || (self.rcpc2 && (-256..=255).contains(&k));
        if !ok {
            return;
        }
        self.uses[addr.index()] = 0;
        self.no_code[d.index()] = true;
        self.skip[addr.index()] = true;
        self.fold[inst.index()] = Fold::Reg(base, k as i32);
    }

    /// Fills `goto`: a branch to a block whose only code is `jump` to
    /// another, with no parameters or arguments, goes to that one.
    fn thread_jumps(&mut self, func: &Function) {
        self.goto.clear();
        self.goto.extend_from_slice(&self.labels);
        let forward = |me: &Self, b: Block| -> Option<Block> {
            if func.is_entry(b) || !func.block_params(b).is_empty() {
                return None;
            }
            let (&last, rest) = func.block_insts(b).split_last()?;
            match func.inst(last) {
                InstData::Jump { dest }
                    if func.list(dest.args).is_empty()
                        && rest.iter().all(|i| me.no_code[i.index()]) =>
                {
                    Some(dest.block)
                }
                _ => None,
            }
        };
        self.goto_block.clear();
        self.goto_block
            .extend((0..func.num_blocks()).map(Block::from_index));
        for &b in func.layout() {
            let mut t = b;
            // A few steps, which also ends a cycle of such blocks.
            for _ in 0..4 {
                match forward(self, t) {
                    Some(n) if n != b => t = n,
                    _ => break,
                }
            }
            self.goto[b.index()] = self.labels[t.index()];
            self.goto_block[b.index()] = t;
        }
        // A block that jumps on is left out, unless a branch still goes to
        // it (at the end of a long chain, or in a cycle of such blocks).
        self.left_out.clear();
        self.left_out.resize(func.num_blocks(), false);
        for &b in func.layout() {
            self.left_out[b.index()] = self.goto_block[b.index()] != b;
        }
        for &b in func.layout() {
            let t = self.goto_block[b.index()];
            self.left_out[t.index()] = false;
        }
        // The jump of such a block is not made: what goes back by it is a
        // branch, perhaps a conditional one.
        for e in &mut self.heads {
            let after = (func.layout()).partition_point(|b| self.block_start[b.index()] <= e.1);
            e.2 &= !self.left_out[func.layout()[after - 1].index()];
        }
        // What `splits` do themselves, and the blocks they go past.
        for s in &self.splits {
            for i in [s.first, s.second, s.join] {
                self.no_code[i.index()] = true;
            }
            if let Some(b) = s.past {
                self.left_out[b.index()] = true;
            }
        }
    }

    /// Counts a use of `slot` at type `ty` (`None`: by address) and
    /// `offset`: a variable is used only whole, at one 8-byte type.
    fn slot_use(&mut self, func: &Function, slot: StackSlot, ty: Option<Type>, offset: i32) {
        let k = slot.index();
        let whole = offset == 0
            && func.stack_slot_size(slot) == 8
            && ty.is_some_and(|t| t.bytes() == 8)
            && self.slot_ty[k].is_none_or(|t| Some(t) == ty);
        if whole && self.slot_uses[k] != u32::MAX {
            self.slot_uses[k] += 1;
            self.slot_ty[k] = ty;
        } else {
            self.slot_uses[k] = u32::MAX;
        }
    }

    /// Gives the most used variables registers for the whole function, kept
    /// from values: slots read and written only whole at one type, used at
    /// least four times.
    fn choose_vars(&mut self, func: &Function) {
        self.var_reg.clear();
        self.var_reg.resize(func.num_stack_slots(), NO_REG);
        self.var_slots.clear();
        self.var_gpr_mask = 0;
        self.var_fpr_mask = 0;
        let mut best = [(0u32, 0usize); VAR_GPRS.len()];
        let mut best_f = [(0u32, 0usize); VAR_FPRS.len()];
        for k in 0..func.num_stack_slots() {
            let u = self.slot_uses[k];
            if u == u32::MAX || u < 4 || self.slot_reads[k] == 0 {
                continue;
            }
            let b: &mut [(u32, usize)] = if self.slot_ty[k] == Some(Type::F64) {
                &mut best_f
            } else {
                &mut best
            };
            let n = b.len();
            if u > b[n - 1].0 {
                b[n - 1] = (u, k);
                b.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
            }
        }
        for (&(u, k), &idx) in best.iter().zip(&VAR_GPRS) {
            if u > 0 {
                self.var_reg[k] = INT_REGS[idx].0;
                self.var_gpr_mask |= 1 << idx;
                self.var_slots.push(StackSlot::from_index(k));
            }
        }
        for (&(u, k), &idx) in best_f.iter().zip(&VAR_FPRS) {
            if u > 0 {
                self.var_reg[k] = FLT_REGS[idx].0;
                self.var_fpr_mask |= 1 << idx;
                self.var_slots.push(StackSlot::from_index(k));
            }
        }
    }

    /// Puts the result of a load of a variable that lives in a register in
    /// that same register, with no code, if it is used only in its block and
    /// nothing writes the variable before its last use.
    fn alias_vars(&mut self, func: &Function) {
        if self.var_slots.is_empty() {
            return;
        }
        // The loads come in order: the first store and the first call
        // after each only move forward.
        let (mut after, mut k) = (0, 0);
        for &(inst, v, slot, ord) in &self.slot_loads {
            let r = self.var_reg[slot.index()];
            let Span { last, home, .. } = self.spans[v.index()];
            if r == NO_REG || home == SHARED {
                continue;
            }
            while self
                .slot_stores
                .get(after)
                .is_some_and(|&(at, ..)| at <= ord)
            {
                after += 1;
            }
            let written = self.slot_stores[after..]
                .iter()
                .take_while(|&&(at, ..)| at < last)
                .any(|&(_, s, _)| s == slot);
            // Nor over a call, after which the register is kept only if the
            // variable is read (`var_liveness`); a try_call's edge arguments
            // are read after it.
            while self.calls.get(k).is_some_and(|&c| c <= ord) {
                k += 1;
            }
            let call = self.calls.get(k).is_some_and(|&c| c <= last);
            if !written && !call {
                if func.value_type(v).is_int() {
                    self.reg[v.index()] = r;
                } else {
                    self.freg[v.index()] = r;
                }
                self.no_code[inst.index()] = true;
            }
        }
    }

    /// Puts a value whose last use is a store to a variable in a register
    /// in that register, so that it is computed there and the store needs
    /// no code: when the value is defined by an instruction in the store's
    /// block, and from that definition to the store nothing reads the
    /// variable (a load there, or an aliased load still live at the
    /// definition), writes it, or calls. The definition's operands are then
    /// never in its result's register, as the allocator ensures for others.
    fn compute_into_vars(&mut self, func: &Function) {
        if self.var_slots.is_empty() {
            return;
        }
        for i in 0..self.slot_stores.len() {
            let (at, slot, v) = self.slot_stores[i];
            let r = self.var_reg[slot.index()];
            if r == NO_REG || self.konst[v.index()].is_some() || self.skip[v.index()] {
                continue;
            }
            let Span {
                first, last, home, ..
            } = self.spans[v.index()];
            if home == SHARED || last != at || first >= at {
                continue;
            }
            let ValueDef::Result(def, _) = func.value_def(v) else {
                continue;
            };
            if self.no_code[def.index()] || self.call_result[v.index()] {
                continue;
            }
            let k = self.calls.partition_point(|&c| c < first);
            if self.calls.get(k).is_some_and(|&c| c < at) {
                continue;
            }
            let j = self.slot_stores.partition_point(|&(o, ..)| o <= first);
            if self.slot_stores[j..i].iter().any(|&(_, s, _)| s == slot) {
                continue;
            }
            // Loads of the variable from the start of the block to the store.
            let bstart = self.block_start[home as usize];
            let j = self.slot_loads.partition_point(|&(.., o)| o < bstart);
            let read = self.slot_loads[j..]
                .iter()
                .take_while(|&&(.., o)| o < at)
                .any(|&(load, x, s, o)| {
                    s == slot
                        && (o >= first
                            || self.no_code[load.index()] && self.spans[x.index()].last >= first)
                });
            if read {
                continue;
            }
            if func.value_type(v).is_int() {
                self.reg[v.index()] = r;
            } else {
                self.freg[v.index()] = r;
            }
        }
    }

    /// Finds the values to compute in the place of a block parameter: those
    /// whose last use is to be passed for it at the end of the block they are
    /// in, as `i + 1` is for a loop's `i`. The branch then has no move to
    /// make, and the two take one register. From the value's definition on
    /// the parameter must not be read any more: either nowhere (`use_hi`), or
    /// not in the block, when its jump always leads to where the parameter is
    /// written. An instruction may then compute a value in the register of an
    /// operand, which no other result is: so the code of each must read all
    /// its operands before it writes a result.
    fn join_params(&mut self, func: &Function) {
        self.joined.clear();
        self.join_of.clear();
        self.join_of.resize(func.num_values(), 0);
        if !self.dom_order {
            return;
        }
        for &b in func.layout() {
            let insts = func.block_insts(b);
            let Some(&term) = insts.last() else {
                continue;
            };
            let (edges, always) = match *func.inst(term) {
                InstData::Jump { dest } => ([dest, dest], true),
                InstData::Brif {
                    then_dest,
                    else_dest,
                    ..
                } if then_dest.block != else_dest.block => ([then_dest, else_dest], false),
                _ => continue,
            };
            let edges = &edges[usize::from(always)..];
            if edges.iter().all(|e| func.list(e.args).is_empty()) {
                continue;
            }
            let from = self.joined.len();
            // The values' definitions, in order of the position.
            let mut first = u32::MAX;
            for dest in edges {
                let params = func.block_params(dest.block);
                for (&v, &p) in func.list(dest.args).iter().zip(params) {
                    let (sv, sp) = (self.spans[v.index()], self.spans[p.index()]);
                    if sv.home != b.index() as u32
                        || self.konst[v.index()].is_some()
                        || self.join_of[v.index()] != 0
                        || self.uses[p.index()] == 0
                        || !matches!(func.value_def(v), ValueDef::Result(..))
                        // The parameter has its place to itself all along.
                        || sp.lo > sv.first
                        || sp.hi < sv.last
                    {
                        continue;
                    }
                    if sp.use_hi > sv.first {
                        if !always {
                            continue;
                        }
                        first = first.min(sv.first);
                    }
                    self.joined.push((v, p));
                    self.join_of[v.index()] = self.joined.len() as u32;
                }
            }
            if first != u32::MAX {
                self.drop_joins(func, b, from, first);
            }
            // The parameter's place holds the value up to the branch, also
            // over a call.
            for &(v, p) in &self.joined[from..] {
                let Span { first, last, .. } = self.spans[v.index()];
                let k = self.clobbers.partition_point(|&c| c <= first);
                if self.clobbers.get(k).is_some_and(|&c| c < last) {
                    let sp = &mut self.spans[p.index()];
                    sp.use_hi = sp.use_hi.max(last);
                }
            }
        }
    }

    /// Drops from `joined[from..]` those of block `b` whose parameter is read
    /// in it after the value's definition; none is before `first`.
    fn drop_joins(&mut self, func: &Function, b: Block, from: usize, first: u32) {
        // For the reads, the parameters have their joins too.
        for (k, &(_, p)) in self.joined.iter().enumerate().skip(from) {
            self.join_of[p.index()] = k as u32 + 1;
        }
        let mut bad = std::mem::take(&mut self.joins_bad);
        bad.clear();
        let mut ord = self.block_start[b.index()];
        for &inst in func.block_insts(b) {
            if self.no_code[inst.index()] {
                continue;
            }
            ord += 1;
            if ord <= first {
                continue;
            }
            let mut read = |x: Value| {
                let k = self.join_of[x.index()];
                if k != 0 {
                    let (v, p) = self.joined[k as usize - 1];
                    if p == x && ord > self.spans[v.index()].first {
                        bad.push(k as usize - 1);
                    }
                }
            };
            for_each_operand(func, inst, &mut read);
            self.fold[inst.index()].for_each(read);
        }
        for &(_, p) in &self.joined[from..] {
            self.join_of[p.index()] = 0;
        }
        if !bad.is_empty() {
            for &k in &bad {
                self.join_of[self.joined[k].0.index()] = 0;
            }
            let mut n = from;
            for k in from..self.joined.len() {
                let (v, p) = self.joined[k];
                if self.join_of[v.index()] != 0 {
                    self.joined[n] = (v, p);
                    n += 1;
                    self.join_of[v.index()] = n as u32;
                }
            }
            self.joined.truncate(n);
        }
        self.joins_bad = bad;
    }

    /// Which variables in registers are live where (`var_live_in`,
    /// `live_after`), so that calls keep only those.
    fn var_liveness(&mut self, func: &Function) {
        if self.var_slots.is_empty() {
            self.var_live_in.clear();
            self.live_after.clear();
            return;
        }
        self.var_index.clear();
        self.var_index.resize(func.num_stack_slots(), u8::MAX);
        for (k, ss) in self.var_slots.iter().enumerate() {
            self.var_index[ss.index()] = k as u8;
        }
        self.var_live_in.clear();
        self.var_live_in.resize(func.num_blocks(), 0);
        self.live_after.clear();
        self.live_after.resize(func.num_insts(), 0);
        // From the loads and stores of slots with code (`slot_loads`,
        // `slot_stores`) and the calls, all in order of position: each
        // block's events are those from its start to the next block's. A
        // load reads its variable, a store kills it: the block takes `live`
        // to `gen | (live & !kill)`.
        self.var_block.clear();
        self.var_block
            .resize(func.num_blocks(), (0, 0, false, false));
        let layout = func.layout();
        let (mut li, mut si, mut ci) = (0, 0, 0);
        for (n, &b) in layout.iter().enumerate() {
            let end = layout
                .get(n + 1)
                .map_or(u32::MAX, |&nb| self.block_start[nb.index()]);
            let (mut gen_, mut kill) = (0u16, 0u16);
            loop {
                let lo = self.slot_loads.get(li).map_or(u32::MAX, |l| l.3);
                let so = self.slot_stores.get(si).map_or(u32::MAX, |s| s.0);
                if lo.min(so) >= end {
                    break;
                }
                if lo < so {
                    let k = self.var_index[self.slot_loads[li].2.index()];
                    if k != u8::MAX && kill & (1 << k) == 0 {
                        gen_ |= 1 << k;
                    }
                    li += 1;
                } else {
                    let k = self.var_index[self.slot_stores[si].1.index()];
                    if k != u8::MAX {
                        kill |= 1 << k;
                    }
                    si += 1;
                }
            }
            let c0 = ci;
            while self.calls.get(ci).is_some_and(|&c| c < end) {
                ci += 1;
            }
            self.var_block[b.index()] = (gen_, kill, ci > c0, false);
        }
        // Over the blocks, the last first, until nothing changes where a block
        // goes back to: each block sees what is live in those after it.
        let mut again = true;
        while again {
            again = false;
            for &b in layout.iter().rev() {
                let mut live = 0u16;
                if let Some(&last) = func.block_insts(b).last() {
                    let at = self.block_start[b.index()];
                    for_each_target_block(func, last, |t| {
                        live |= self.var_live_in[t.index()];
                        if self.block_start[t.index()] <= at {
                            self.var_block[t.index()].3 = true;
                        }
                    });
                }
                let (gen_, kill, _, back) = self.var_block[b.index()];
                let live = gen_ | (live & !kill);
                again |= back && live != self.var_live_in[b.index()];
                self.var_live_in[b.index()] = live;
            }
        }
        // What is live after each call: the blocks with calls, backward
        // over their events.
        let (mut li, mut si, mut ci) = (0, 0, 0);
        for (n, &b) in layout.iter().enumerate() {
            let end = layout
                .get(n + 1)
                .map_or(u32::MAX, |&nb| self.block_start[nb.index()]);
            let (l0, s0, c0) = (li, si, ci);
            while self.slot_loads.get(li).is_some_and(|l| l.3 < end) {
                li += 1;
            }
            while self.slot_stores.get(si).is_some_and(|s| s.0 < end) {
                si += 1;
            }
            while self.calls.get(ci).is_some_and(|&c| c < end) {
                ci += 1;
            }
            if ci == c0 {
                continue;
            }
            let mut live = 0u16;
            if let Some(&last) = func.block_insts(b).last() {
                for_each_target_block(func, last, |t| live |= self.var_live_in[t.index()]);
            }
            let (mut l, mut s, mut c) = (li, si, ci);
            while c > c0 {
                let lo = if l > l0 { self.slot_loads[l - 1].3 } else { 0 };
                let so = if s > s0 { self.slot_stores[s - 1].0 } else { 0 };
                let co = self.calls[c - 1];
                if co > lo && co > so {
                    self.live_after[self.call_insts[c - 1].index()] = live;
                    c -= 1;
                } else if lo > so {
                    let k = self.var_index[self.slot_loads[l - 1].2.index()];
                    if k != u8::MAX {
                        live |= 1 << k;
                    }
                    l -= 1;
                } else {
                    let k = self.var_index[self.slot_stores[s - 1].1.index()];
                    if k != u8::MAX {
                        live &= !(1 << k);
                    }
                    s -= 1;
                }
            }
        }
    }

    /// The variables in registers of `mask` to their slots (`store`),
    /// before a call that clobbers the registers, or back, after it.
    fn sync_vars(&mut self, store: bool, mask: u16) {
        for k in 0..self.var_slots.len() {
            if mask & (1 << k) == 0 {
                continue;
            }
            let ss = self.var_slots[k];
            let r = self.var_reg[ss.index()];
            let (base, off) = self.frame_at(self.slot_disp[ss.index()]);
            match (self.slot_ty[ss.index()] == Some(Type::F64), store) {
                (false, true) => self.asm.str_off(Size::S64, Gpr(r), base, off, SCRATCH0),
                (false, false) => self
                    .asm
                    .ldr_off(Size::S64, false, Gpr(r), base, off, SCRATCH0),
                (true, true) => self.asm.fstr_off(Fpr(r), base, off, SCRATCH0),
                (true, false) => self.asm.fldr_off(Fpr(r), base, off, SCRATCH0),
            }
        }
    }

    /// Records a read or the definition of `v` at `ord`.
    fn touch(&mut self, v: Value, ord: u32, block_idx: u32) {
        self.touch_at::<true>(v, ord, block_idx);
    }

    /// Records `v` at `ord`: a read or definition if `READ`, else a write
    /// of a block parameter by an edge, which leaves `use_hi` alone.
    #[inline(always)]
    fn touch_at<const READ: bool>(&mut self, v: Value, ord: u32, block_idx: u32) {
        if self.skip[v.index()] {
            return;
        }
        let sp = &mut self.spans[v.index()];
        if sp.first == UNSEEN {
            sp.first = ord;
            sp.last = ord;
            sp.home = block_idx;
            sp.use_hi = if READ { ord } else { 0 };
            self.order.push(v);
        } else {
            if ord < sp.first {
                sp.first = ord;
            }
            if ord > sp.last {
                sp.last = ord;
            }
            if READ && ord > sp.use_hi {
                sp.use_hi = ord;
            }
            if sp.home != block_idx {
                sp.home = SHARED;
            }
        }
    }

    fn touch_edge_params(
        &mut self,
        func: &Function,
        target: Block,
        args: ValueList,
        ord: u32,
        skip_first_param: bool,
    ) {
        let params = func.block_params(target);
        let start = usize::from(
            skip_first_param && !params.is_empty() && func.list(args).len() < params.len(),
        );
        // The edge writes the parameters.
        for (k, &p) in params[start..].iter().enumerate() {
            self.touch_at::<false>(p, ord, target.index() as u32);
            if self.hint[p.index()].is_none() {
                self.hint[p.index()] = func.list(args).get(k).copied();
            }
        }
    }

    /// Notes what the edges of a `try_call` read and write, at `ord`, which is
    /// after its call.
    fn touch_try_edges(&mut self, func: &Function, dests: TryDests, ord: u32, b: Block) {
        let d = func.try_dests(dests);
        for args in [d.normal.args, d.pad.args] {
            for &v in func.list(args) {
                self.touch(v, ord, b.index() as u32);
            }
        }
        self.touch_edge_params(func, d.normal.block, d.normal.args, ord, true);
        self.touch_edge_params(func, d.pad.block, d.pad.args, ord, false);
    }

    /// Marks in `pad_reads` the values that code reached from a landing pad
    /// reads. A `try_call` of a C function keeps the callee-saved registers
    /// when it returns, but not when the unwinder goes to the pad: the values
    /// read there must be in the frame, the others need not.
    fn find_pad_reads(&mut self, func: &Function) {
        self.pad_reads.clear();
        if self.pad_calls.is_empty() {
            return;
        }
        self.pad_reads.resize(func.num_values(), false);
        let mut seen = vec![false; func.num_blocks()];
        let mut to_visit: Vec<Block> = Vec::new();
        for &b in func.layout() {
            if let Some(&last) = func.block_insts(b).last()
                && let InstData::TryCall { dests, .. } | InstData::TryCallIndirect { dests, .. } =
                    *func.inst(last)
            {
                let pad = func.try_dests(dests).pad.block;
                if !std::mem::replace(&mut seen[pad.index()], true) {
                    to_visit.push(pad);
                }
            }
        }
        while let Some(b) = to_visit.pop() {
            for &inst in func.block_insts(b) {
                for_each_operand(func, inst, |v| self.pad_reads[v.index()] = true);
                self.fold[inst.index()].for_each(|v| self.pad_reads[v.index()] = true);
            }
            if let Some(&last) = func.block_insts(b).last() {
                for_each_target_block(func, last, |t| {
                    if !std::mem::replace(&mut seen[t.index()], true) {
                        to_visit.push(t);
                    }
                });
            }
        }
    }

    fn place_values(&mut self, func: &Function) {
        let nv = func.num_values();
        self.reg.clear();
        self.reg.resize(nv, NO_REG);
        self.freg.clear();
        self.freg.resize(nv, NO_REG);
        self.disp.clear();
        self.disp.resize(nv, 0);
        self.saved_gpr.clear();
        self.saved_fpr.clear();
        self.spilled.clear();

        // Values whose intervals must be in stack slots (e.g. try_call edge args).
        let mut must_spill = std::mem::take(&mut self.must_spill);
        must_spill.clear();
        must_spill.resize(nv, false);
        for &b in func.layout() {
            let Some(&last) = func.block_insts(b).last() else {
                continue;
            };
            let dests = match *func.inst(last) {
                InstData::TryCall { dests, .. } | InstData::TryCallIndirect { dests, .. } => {
                    func.try_dests(dests)
                }
                _ => continue,
            };
            if call_of(func, last).is_some_and(|(sig, _)| sig.call_conv.is_internal()) {
                for &v in func.list(dests.normal.args) {
                    must_spill[v.index()] = true;
                }
            }
            for &v in func.list(dests.pad.args) {
                must_spill[v.index()] = true;
            }
            for &p in func.block_params(dests.pad.block) {
                must_spill[p.index()] = true;
            }
        }

        // The parameters kept in registers throughout.
        self.pinned_kept = func.signature.call_conv == CallConv::Pinned;
        let (kept, uses) = (self.pinned_kept, &self.uses);
        self.pinned = func
            .pinned_values()
            .map(|p| p.filter(|&p| func.value_type(p).is_int() && (kept || uses[p.index()] > 0)));

        // Build sorted order by `span.lo` (skipping pinned params and deferred constants).
        // Those that start together stay in the order they are in: each key is
        // the start, then the place in `order`.
        self.by_lo.clear();
        for (n, &v) in self.order.iter().enumerate() {
            let lo = self.spans[v.index()].lo;
            if lo != UNSEEN && self.konst[v.index()].is_none() && !self.pinned.contains(&Some(v)) {
                self.by_lo.push(u64::from(lo) << 32 | n as u64);
            }
        }
        self.by_lo.sort_unstable();
        self.early.clear();
        let order = &self.order;
        self.early
            .extend(self.by_lo.iter().map(|&k| order[k as u32 as usize]));

        // Entry-block parameters, by their argument register: one that meets
        // no call stays there.
        self.param_reg.clear();
        self.param_reg.resize(nv, NO_REG);
        for (first, entry, sig) in func
            .layout()
            .first()
            .map(|&e| (true, e, &func.signature))
            .into_iter()
            .chain(func.entries().iter().map(|(e, s)| (false, *e, s)))
        {
            let mut params = func.block_params(entry).iter().copied();
            let (mut gi, mut fi) = (0usize, 0usize);
            for (n, &t) in sig.params.iter().enumerate() {
                let pin = func.pinned_params().contains(&n);
                if pin && !first {
                    if !self.pinned_kept && t.is_int() {
                        gi += 1;
                    }
                    continue;
                }
                let p = params
                    .next()
                    .expect("a parameter for each of the signature's");
                if pin && self.pinned_kept {
                    continue;
                }
                if t.is_int() {
                    self.param_reg[p.index()] = (NUM_CALLER_GPR + gi) as u8;
                    gi += 1;
                } else {
                    self.param_reg[p.index()] = (NUM_CALLER_FPR + fi) as u8;
                    fi += 1;
                }
            }
        }

        // Linear scan. `active[k]` is the value in pool register `k` and
        // where it ends; `busy` has a bit for each register in use.
        let mut gpr_active: [(u32, Value); INT_REGS.len()] =
            [(0, Value::from_index(0)); INT_REGS.len()];
        let mut fpr_active: [(u32, Value); FLT_REGS.len()] =
            [(0, Value::from_index(0)); FLT_REGS.len()];
        let (mut gpr_busy, mut fpr_busy) = (0u64, 0u64);
        let mut gpr_used_mask = 0u64;
        let mut fpr_used_mask = 0u64;

        let mut pinned_mask = 0;
        for (p, k) in self.pinned.iter().zip(PINS_POOL_IDX) {
            if p.is_some() || self.sets_pins {
                pinned_mask |= 1 << k;
            }
        }
        gpr_used_mask |= pinned_mask;
        // The argument registers, as masks over the pools.
        let gpr_args = ((1u64 << NUM_GPR_BEFORE_SAVED) - 1) & !((1u64 << NUM_CALLER_GPR) - 1);
        let fpr_args = ((1u64 << NUM_FPR_BEFORE_SAVED) - 1) & !((1u64 << NUM_CALLER_FPR) - 1);
        let gpr_all = ((1u64 << INT_REGS.len()) - 1) & !pinned_mask & !self.var_gpr_mask;
        let fpr_all = ((1u64 << FLT_REGS.len()) - 1) & !self.var_fpr_mask;
        gpr_used_mask |= self.var_gpr_mask;
        fpr_used_mask |= self.var_fpr_mask;

        // The values come in order of `lo`, so the first call, try_call and
        // clobber after `lo` only move forward. `expire_at` is at most the
        // earliest end among the active intervals: before it, none ends.
        let (mut ci, mut ti, mut ki, mut pi) = (0, 0, 0, 0);
        let mut expire_at = 0u32;
        for i in 0..self.early.len() {
            let v = self.early[i];
            let sp = self.spans[v.index()];
            let lo = sp.lo;
            let hi = sp.hi;
            // It goes where its parameter is, which comes before it.
            let join = self.join_of[v.index()];
            if join != 0 {
                let (_, p) = self.joined[join as usize - 1];
                self.reg[v.index()] = self.reg[p.index()];
                self.freg[v.index()] = self.freg[p.index()];
                continue;
            }

            // Expire ended intervals.
            if lo > expire_at {
                expire_at = u32::MAX;
                let mut m = gpr_busy;
                while m != 0 {
                    let k = m.trailing_zeros() as usize;
                    m &= m - 1;
                    let end = gpr_active[k].0;
                    if end < lo {
                        gpr_busy &= !(1 << k);
                    } else {
                        expire_at = expire_at.min(end);
                    }
                }
                let mut m = fpr_busy;
                while m != 0 {
                    let k = m.trailing_zeros() as usize;
                    m &= m - 1;
                    let end = fpr_active[k].0;
                    if end < lo {
                        fpr_busy &= !(1 << k);
                    } else {
                        expire_at = expire_at.min(end);
                    }
                }
            }
            while self.calls.get(ci).is_some_and(|&c| c <= lo) {
                ci += 1;
            }
            while self.try_calls.get(ti).is_some_and(|&c| c <= lo) {
                ti += 1;
            }
            while self.pad_calls.get(pi).is_some_and(|&c| c <= lo) {
                pi += 1;
            }
            while self.clobbers.get(ki).is_some_and(|&c| c < lo) {
                ki += 1;
            }
            // Whether a call is strictly inside `lo..end`.
            let call_before = |end: u32| self.calls.get(ci).is_some_and(|&c| c < end);

            // Calls matter up to `use_hi`, where the value is still read.
            let use_hi = sp.use_hi;
            if must_spill[v.index()]
                || self.try_calls.get(ti).is_some_and(|&c| c < use_hi)
                || self.pad_calls.get(pi).is_some_and(|&c| c < use_hi) && self.pad_reads[v.index()]
            {
                self.spilled.push(v);
                continue;
            }

            let crosses_call = call_before(use_hi);
            let int = func.value_type(v).is_int();
            let (caller, before_saved, all, args) = if int {
                (NUM_CALLER_GPR, NUM_GPR_BEFORE_SAVED, gpr_all, gpr_args)
            } else {
                (NUM_CALLER_FPR, NUM_FPR_BEFORE_SAVED, fpr_all, fpr_args)
            };
            let is_param = self.param_reg[v.index()] != NO_REG;
            // An instruction's result may take over the register of an
            // operand that ends there (see `join_params`).
            let result = matches!(func.value_def(v), ValueDef::Result(..));
            let spans = &self.spans;
            let ends_here =
                |(end, x): (u32, Value)| result && end == lo && spans[x.index()].first < lo;
            // The registers `v` may have.
            let allowed = if crosses_call {
                all & !((1u64 << before_saved) - 1)
            } else if self.args_ok(v, ki, lo, use_hi) {
                all
            } else {
                all & !args
            };
            let (active, busy) = if int {
                (&mut gpr_active[..], &mut gpr_busy)
            } else {
                (&mut fpr_active[..], &mut fpr_busy)
            };
            let free = allowed & !*busy;
            // A parameter that may stay in its argument register does; a
            // call's result goes to the first argument register if it can.
            // A parameter never takes another one's argument register.
            let want = if is_param {
                self.param_reg[v.index()] as usize
            } else if self.call_result[v.index()] {
                caller
            } else if self.call_hint[v.index()].0 == use_hi {
                // Read last as a call's argument: its argument register.
                self.call_hint[v.index()].1 as usize
            } else if let Some(a) = self.hint[v.index()] {
                // A block parameter: the register of a value passed for it,
                // if that is free, saves the move.
                let r = if int {
                    self.reg[a.index()]
                } else {
                    self.freg[a.index()]
                };
                let pool: &[u8] = if int { &INT_REG_NUMS } else { &FLT_REG_NUMS };
                pool.iter()
                    .position(|&x| x == r && r != NO_REG)
                    .unwrap_or(64)
            } else {
                64
            };
            let others = if is_param { free & !args } else { free };
            // A value whose interval crosses a call where it is not read
            // after (`use_hi`) may have a caller-saved register, but takes a
            // callee-saved one first, as before: it holds the register for
            // all of its interval.
            let saved = others & !((1u64 << before_saved) - 1);
            let others = if saved != 0 && use_hi < hi && call_before(hi) {
                saved
            } else {
                others
            };
            // The register of the value passed for a block parameter, which
            // ends at the branch where the parameter starts: taken over, the
            // move at that branch has nothing to do.
            let take = want < 64
                && allowed & (1 << want) != 0
                && *busy & (1 << want) != 0
                && (self.hint[v.index()].is_some_and(|a| active[want] == (lo, a))
                    || ends_here(active[want]));
            let idx = if want < 64 && (free & (1 << want) != 0 || take) {
                Some(want)
            } else if others != 0 {
                Some(others.trailing_zeros() as usize)
            } else {
                // Evict the active value it may take the register of that
                // ends furthest, if after `v`.
                let mut best: Option<(usize, u32, Value)> = None;
                let mut m = *busy & allowed & if is_param { !args } else { !0 };
                let mut over = None;
                while m != 0 {
                    let k = m.trailing_zeros() as usize;
                    m &= m - 1;
                    let (end, ov) = active[k];
                    if ends_here((end, ov)) {
                        over = Some(k);
                        break;
                    }
                    if end > hi && best.is_none_or(|(_, be, _)| end > be) {
                        best = Some((k, end, ov));
                    }
                }
                over.or_else(|| {
                    best.map(|(k, _, ov)| {
                        if int {
                            self.reg[ov.index()] = NO_REG;
                        } else {
                            self.freg[ov.index()] = NO_REG;
                        }
                        self.spilled.push(ov);
                        k
                    })
                })
            };
            match idx {
                Some(k) => {
                    active[k] = (hi, v);
                    expire_at = expire_at.min(hi);
                    *busy |= 1 << k;
                    if int {
                        self.reg[v.index()] = INT_REGS[k].0;
                        gpr_used_mask |= 1 << k;
                    } else {
                        self.freg[v.index()] = FLT_REGS[k].0;
                        fpr_used_mask |= 1 << k;
                    }
                }
                None => self.spilled.push(v),
            }
        }
        self.must_spill = must_spill;

        // The parameter may have lost its register since.
        for &(v, p) in &self.joined {
            self.reg[v.index()] = self.reg[p.index()];
            self.freg[v.index()] = self.freg[p.index()];
        }

        // Record which callee-saved registers were used.
        for (i, &r) in CALLEE_SAVED_GPR.iter().enumerate() {
            if (gpr_used_mask & (1 << (NUM_GPR_BEFORE_SAVED + i))) != 0 {
                self.saved_gpr.push(r);
            }
        }
        self.find_spares(func, gpr_used_mask);
        for (i, &d) in CALLEE_SAVED_FPR.iter().enumerate() {
            if (fpr_used_mask & (1 << (NUM_FPR_BEFORE_SAVED + i))) != 0 {
                self.saved_fpr.push(d);
            }
        }
    }

    /// Finds the registers no value has (`used` is those that one does, over
    /// `INT_REGS`), if some value is in the frame: code from one branch to the
    /// next keeps such values in them too (`keep`), once loaded or stored. The
    /// callee-saved ones only if using them costs nothing.
    fn find_spares(&mut self, func: &Function, used: u64) {
        (self.spare, self.kept_regs, self.last_spare) = (0, 0, 0);
        self.kept_for = None;
        if self.spilled.is_empty() {
            return;
        }
        let saved = func.signature.call_conv.is_internal()
            || self.has_internal_calls
            || !self.pad_calls.is_empty();
        for (k, r) in INT_REGS.into_iter().enumerate() {
            let free = match k {
                _ if used & (1 << k) != 0 => false,
                0..NUM_CALLER_GPR => true,
                NUM_CALLER_GPR..NUM_GPR_BEFORE_SAVED => false,
                _ => saved && !PINS.contains(&r),
            };
            if free {
                self.spare |= 1 << r.0;
            }
        }
    }

    /// Whether `v`, live over `lo..=hi`, may be in an argument register: no
    /// call or atomic read-modify-write writes them in that stretch. A
    /// call's result may start at its call, and a value used last by a
    /// `call` or `call_indirect` (as an argument or the callee) may end
    /// there (not a `try_call`, whose normal edge reads values after it):
    /// `emit_call_args` moves the arguments as one parallel move, and
    /// `call_target` takes the callee out of the way first. `k` is the
    /// index of the first clobber at or after `lo`.
    fn args_ok(&self, v: Value, k: usize, lo: u32, hi: u32) -> bool {
        let k = if self.call_result[v.index()] && self.clobbers.get(k) == Some(&lo) {
            k + 1
        } else {
            k
        };
        self.clobbers
            .get(k)
            .is_none_or(|&c| c > hi || (c == hi && self.plain_calls.binary_search(&c).is_ok()))
    }

    fn layout_frame(&mut self, func: &Function) -> Result<(), Error> {
        // The frame slot comes first.
        let mut size = func.frame_slot_size();
        let check = |s: i64| -> Result<(), Error> {
            // Keep frame < 16 MiB so `add_offset` on SP stays in two immediate instructions.
            if s > 0x00ff_f000 {
                Err(Error::Unsupported(
                    "stack frame larger than 16 MiB is not supported yet".into(),
                ))
            } else {
                Ok(())
            }
        };
        check(size)?;

        // 1. User stack slots.
        self.slot_disp.clear();
        for n in 0..func.num_stack_slots() {
            let slot = StackSlot::new(n);
            if func.frame_slot == Some(slot) {
                self.slot_disp.push(-(func.frame_slot_size() as i32));
                continue;
            }
            let bytes = (i64::from(func.stack_slot_size(slot)) + 7) & !7;
            size += bytes;
            check(size)?;
            self.slot_disp.push(-size as i32);
        }

        // 2. Spilled SSA values (reusing slots once intervals end).
        self.spilled.sort_by_key(|&v| self.spans[v.index()].lo);
        self.free_slots.clear();
        self.slot_heap.clear();
        for &v in &self.spilled {
            let sp = self.spans[v.index()];
            while let Some(&(Reverse(end), d)) = self.slot_heap.peek() {
                if end < sp.lo {
                    self.slot_heap.pop();
                    self.free_slots.push(d);
                } else {
                    break;
                }
            }
            let d = if let Some(d) = self.free_slots.pop() {
                d
            } else {
                size += 8;
                check(size)?;
                -size as i32
            };
            self.disp[v.index()] = d;
            self.slot_heap.push((Reverse(sp.hi), d));
        }

        // 4. `try_call` return save slot.
        let has_pads = func.layout().iter().any(|&b| {
            func.block_insts(b).last().is_some_and(|&i| {
                matches!(
                    func.inst(i),
                    InstData::TryCall { .. } | InstData::TryCallIndirect { .. }
                )
            })
        });
        if has_pads {
            size += 8;
            check(size)?;
            self.ret_disp = -size as i32;
        } else {
            self.ret_disp = 0;
        }

        // 5. The pinned parameters' slots.
        let pinned = self.pinned.iter().any(Option::is_some);
        self.pinned_saved = pinned && (has_pads || self.loses_pins);
        if self.pinned_saved {
            for k in 0..PINS.len() {
                if self.pinned[k].is_some() {
                    size += 8;
                    check(size)?;
                    self.pinned_disp[k] = -size as i32;
                }
            }
        }

        // 6. Callee-saved GPRs and FPRs.
        if func.signature.call_conv.is_internal() {
            self.saved_gpr.clear();
            self.saved_fpr.clear();
        } else if has_pads || self.has_internal_calls {
            self.saved_gpr.clear();
            self.saved_gpr.extend_from_slice(&CALLEE_SAVED_GPR);
            self.saved_fpr.clear();
            self.saved_fpr.extend_from_slice(&CALLEE_SAVED_FPR);
        }

        if !self.saved_gpr.is_empty() {
            size += 8 * self.saved_gpr.len() as i64;
            check(size)?;
            self.saved_gpr_disp = -size as i32;
        }
        if !self.saved_fpr.is_empty() {
            size += 8 * self.saved_fpr.len() as i64;
            check(size)?;
            self.saved_fpr_disp = -size as i32;
        }

        // Round frame size up to 16 bytes (SP must stay 16-byte aligned).
        self.no_fp = func.signature.call_conv.is_internal();
        self.saves_lr = true;
        if self.no_fp {
            // A function that calls nothing keeps its return address in
            // `x30`, and needs no frame if it keeps nothing there. (Unless it
            // asks where its frame is.)
            let leaf = self.calls.is_empty() && func.frame_slot.is_none() && {
                let asks = |i: &Inst| {
                    matches!(
                        func.inst(*i),
                        InstData::GetFramePointer | InstData::GetStackPointer
                    )
                };
                !(func.layout().iter()).any(|&b| func.block_insts(b).iter().any(asks))
            };
            self.saves_lr = !leaf;
            // With the return address, a multiple of 16.
            let all = match leaf && size == 0 {
                true => 0,
                false => (size + 8 + 15) & !15,
            };
            check(all)?;
            self.frame = all as i32 - 8;
            return Ok(());
        }
        size = (size + 15) & !15;
        check(size)?;
        self.frame = size as i32;
        Ok(())
    }

    // =========================================================================
    // Value load / store helpers
    // =========================================================================

    /// Where what is at `disp` from the frame pointer is: the register to go
    /// by, and the displacement from it.
    fn frame_at(&self, disp: i32) -> (Gpr, i32) {
        match self.no_fp {
            true => (SP, self.frame + self.pushed + disp),
            false => (FP, disp),
        }
    }

    fn gpr_of(&self, v: Value) -> Option<Gpr> {
        if let Some(k) = self.pinned.iter().position(|&p| p == Some(v)) {
            return Some(PINS[k]);
        }
        let r = self.reg[v.index()];
        (r != NO_REG).then_some(Gpr(r))
    }

    fn fpr_of(&self, v: Value) -> Option<Fpr> {
        let r = self.freg[v.index()];
        (r != NO_REG).then_some(Fpr(r))
    }

    /// Returns a GPR holding `v`: its allocated register if it has one, else
    /// materializes a deferred constant or loads from its frame slot into `scratch`.
    fn load_gpr(&mut self, v: Value, scratch: Gpr) -> Gpr {
        if let Some(imm) = self.konst[v.index()] {
            self.asm.mov_imm64(scratch, imm as u64);
            return scratch;
        }
        if let Some(r) = self.gpr_of(v) {
            return r;
        }
        let d = self.disp[v.index()];
        if let Some(r) = self.kept(d) {
            self.kept_busy |= 1 << r.0;
            return r;
        }
        let r = self.take_spare().unwrap_or(scratch);
        let (base, off) = self.frame_at(d);
        self.asm.ldr_off(Size::S64, false, r, base, off, r);
        self.keep(d, r);
        r
    }

    /// The register that holds the same as the frame slot at `disp`, if one
    /// does (`kept_at`).
    fn kept(&self, disp: i32) -> Option<Gpr> {
        let mut m = self.kept_regs;
        while m != 0 {
            let r = m.trailing_zeros();
            if self.kept_at[r as usize] == disp {
                return Some(Gpr(r as u8));
            }
            m &= m - 1;
        }
        None
    }

    /// Notes that the frame slot at `disp`, just read or written, holds the
    /// same as `r`, and no other register does; if `r` is one that keeps
    /// what is put there: a spare one, or an argument register, until
    /// something is written to it (`forget`).
    fn keep(&mut self, disp: i32, r: Gpr) {
        if let Some(old) = self.kept(disp) {
            self.kept_regs &= !(1 << old.0);
        }
        if (self.spare | ARG_MASK) & (1 << r.0) != 0 {
            self.kept_at[r.0 as usize] = disp;
            self.kept_regs |= 1 << r.0;
        }
    }

    /// A spare register to put a value in, if one is not in use by the same
    /// instruction: one that holds nothing yet, if there is, or else the
    /// next in turn.
    fn take_spare(&mut self) -> Option<Gpr> {
        let free = self.spare & !self.kept_busy;
        let m = match free & !self.kept_regs {
            0 => match free & !((2u32 << self.last_spare) - 1) {
                0 => free,
                after => after,
            },
            empty => empty,
        };
        if m == 0 {
            return None;
        }
        let r = m.trailing_zeros();
        self.last_spare = r as u8;
        self.kept_regs &= !(1 << r);
        self.kept_busy |= 1 << r;
        Some(Gpr(r as u8))
    }

    /// Forgets what the registers that `inst` wrote its results to held.
    fn forget_results(&mut self, func: &Function, inst: Inst) {
        if self.kept_regs & ARG_MASK != 0 {
            for &v in func.inst_results(inst) {
                let r = self.reg[v.index()];
                if r != NO_REG {
                    self.kept_regs &= !(1 << r);
                }
            }
        }
    }

    /// Loads `v` into `dst` (even if `v` is already in a different register).
    fn load_gpr_into(&mut self, v: Value, dst: Gpr) {
        if let Some(imm) = self.konst[v.index()] {
            self.asm.mov_imm64(dst, imm as u64);
            return;
        }
        let d = self.disp[v.index()];
        if let Some(r) = self.gpr_of(v).or_else(|| self.kept(d)) {
            self.asm.mov_reg(true, dst, r);
        } else {
            let (base, off) = self.frame_at(d);
            self.asm.ldr_off(Size::S64, false, dst, base, off, dst);
        }
    }

    /// Makes `v`, the result of a load, a copy of `x` (`Fold::Fwd`).
    fn take(&mut self, func: &Function, v: Value, x: Value) {
        if func.value_type(v).is_int() {
            let d = self.dst_gpr(v);
            self.load_gpr_into(x, d);
            self.finish_gpr(v, d);
        } else {
            let d = self.dst_fpr(v);
            self.load_fpr_into(x, d);
            self.finish_fpr(v, d);
        }
    }

    /// Stores `src` into `v`'s allocated register or frame slot.
    fn store_gpr(&mut self, v: Value, src: Gpr) {
        if let Some(r) = self.gpr_of(v) {
            self.asm.mov_reg(true, r, src);
            self.kept_regs &= !(1 << r.0);
        } else {
            self.spill_gpr(v, src);
        }
    }

    fn spill_gpr(&mut self, v: Value, src: Gpr) {
        let tmp = if src == SCRATCH0 { SCRATCH1 } else { SCRATCH0 };
        let d = self.disp[v.index()];
        let (base, off) = self.frame_at(d);
        self.asm.str_off(Size::S64, src, base, off, tmp);
        self.keep(d, src);
    }

    /// Returns the destination GPR to compute `v` into (`v`'s register, or
    /// a spare one or `SCRATCH0`).
    fn dst_gpr(&mut self, v: Value) -> Gpr {
        (self.gpr_of(v))
            .or_else(|| self.take_spare())
            .unwrap_or(SCRATCH0)
    }

    /// Finishes defining `v` after computing into `d = self.dst_gpr(v)`.
    fn finish_gpr(&mut self, v: Value, d: Gpr) {
        if self.gpr_of(v).is_none() {
            self.spill_gpr(v, d);
        }
    }

    fn load_fpr(&mut self, v: Value, scratch: Fpr) -> Fpr {
        if let Some(r) = self.fpr_of(v) {
            return r;
        }
        let (base, off) = self.frame_at(self.disp[v.index()]);
        self.asm.fldr_off(scratch, base, off, SCRATCH0);
        scratch
    }

    fn load_fpr_into(&mut self, v: Value, dst: Fpr) {
        if let Some(r) = self.fpr_of(v) {
            self.asm.fmov_reg(dst, r);
        } else {
            let (base, off) = self.frame_at(self.disp[v.index()]);
            self.asm.fldr_off(dst, base, off, SCRATCH0);
        }
    }

    fn store_fpr(&mut self, v: Value, src: Fpr) {
        if let Some(r) = self.fpr_of(v) {
            self.asm.fmov_reg(r, src);
        } else {
            let (base, off) = self.frame_at(self.disp[v.index()]);
            self.asm.fstr_off(src, base, off, SCRATCH0);
        }
    }

    fn dst_fpr(&self, v: Value) -> Fpr {
        self.fpr_of(v).unwrap_or(FSCRATCH0)
    }

    fn finish_fpr(&mut self, v: Value, d: Fpr) {
        if self.fpr_of(v).is_none() {
            let (base, off) = self.frame_at(self.disp[v.index()]);
            self.asm.fstr_off(d, base, off, SCRATCH0);
        }
    }

    /// A register holding `v` as a data operand of an instruction where
    /// register 31 is zero (not an address): `xzr` for the constant 0.
    fn src_gpr(&mut self, v: Value, scratch: Gpr) -> Gpr {
        if self.konst[v.index()] == Some(0) {
            return XZR;
        }
        self.load_gpr(v, scratch)
    }

    /// Where a load or store at `addr + offset` finds its address, with
    /// what was folded into it (`Fold`): a base register, an index register
    /// (shifted by the access size if scaled) or an offset. The base goes
    /// through `SCRATCH0`, the index through `scratch`.
    fn mem_addr(
        &mut self,
        inst: Inst,
        addr: Value,
        offset: i32,
        scratch: Gpr,
    ) -> (Gpr, Option<(Gpr, bool)>, i32) {
        match self.fold[inst.index()] {
            Fold::Slot(ss, o) => {
                let disp = i64::from(self.slot_disp[ss.index()]) + i64::from(o);
                let (base, off) = match self.no_fp {
                    true => (SP, i64::from(self.frame) + i64::from(self.pushed) + disp),
                    false => (FP, disp),
                };
                match i32::try_from(off) {
                    Ok(off) => (base, None, off),
                    Err(_) => {
                        self.asm.add_offset(SCRATCH0, base, off, scratch);
                        (SCRATCH0, None, 0)
                    }
                }
            }
            Fold::Reg(x, off) => (self.load_gpr(x, SCRATCH0), None, off),
            Fold::Index(x, y, scaled) => {
                let base = self.load_gpr(x, SCRATCH0);
                let index = self.load_gpr(y, scratch);
                (base, Some((index, scaled)), 0)
            }
            Fold::None
            | Fold::Tst(..)
            | Fold::Shifted(..)
            | Fold::Rot(..)
            | Fold::Ubfx(..)
            | Fold::Mul(..)
            | Fold::Rem(_)
            | Fold::InFlags
            | Fold::WithFlags(_)
            | Fold::OnFlags(_)
            | Fold::Split(_)
            | Fold::Fwd(_) => (self.load_gpr(addr, SCRATCH0), None, offset),
        }
    }

    /// Sets the flags to compare integers `a` and `b` (or to test the
    /// `band` folded into `inst`); gives the condition true when `a cc b`. With
    /// `on` (a condition and a bool), only if that holds of the flags before;
    /// else they are set so that the condition given is the bool.
    fn int_flags(
        &mut self,
        func: &Function,
        inst: Inst,
        cc: IntCC,
        a: Value,
        b: Value,
        on: Option<(Cond, bool)>,
    ) -> Cond {
        if let Fold::Tst(p, q) = self.fold[inst.index()] {
            self.tst(func.value_type(p), p, q);
            return if cc == IntCC::Eq { Cond::EQ } else { Cond::NE };
        }
        let ty = func.value_type(a);
        let (cc, a, b) = if self.konst[a.index()].is_some() && self.konst[b.index()].is_none() {
            (swap_cc(cc), b, a)
        } else {
            (cc, a, b)
        };
        let w64 = ty == Type::I64;
        let signed = cc.is_signed();
        let ra = self.load_gpr(a, SCRATCH0);
        let ra = self.extend_narrow(ty, signed, ra, SCRATCH0);
        if let Some(k) = self.konst[b.index()] {
            // The constant as the compare sees it: extended like `a`.
            let k = match (ty, signed) {
                (Type::I8, true) => k as i8 as i64,
                (Type::I8, false) => k as u8 as i64,
                (Type::I16, true) => k as i16 as i64,
                (Type::I16, false) => k as u16 as i64,
                (Type::I32, _) => k as i32 as i64,
                _ => k,
            };
            if let Some((on, truth)) = on {
                let c = int_cond(cc);
                let nzcv = c.nzcv(truth);
                match k {
                    0..=31 => self.asm.ccmp_imm(w64, ra, k as u32, nzcv, on),
                    -31..=-1 => self.asm.ccmn_imm(w64, ra, -k as u32, nzcv, on),
                    _ => {
                        self.asm.mov_imm64(SCRATCH1, k as u64);
                        self.asm.ccmp_reg(w64, ra, SCRATCH1, nzcv, on);
                    }
                }
                return c;
            }
            // `cmp x, #k`, or `cmn x, #-k`, which sets the same flags.
            if let Some((imm, sh)) = arith_imm(k as u64) {
                self.asm.subs_imm(w64, XZR, ra, imm, sh);
            } else if let Some((imm, sh)) = arith_imm(k.unsigned_abs()).filter(|_| k < 0) {
                self.asm.adds_imm(w64, XZR, ra, imm, sh);
            } else {
                self.asm.mov_imm64(SCRATCH1, k as u64);
                self.asm.cmp_reg(w64, ra, SCRATCH1);
            }
        } else {
            let rb = self.load_gpr(b, SCRATCH1);
            let rb = self.extend_narrow(ty, signed, rb, SCRATCH1);
            if let Some((on, truth)) = on {
                (self.asm).ccmp_reg(w64, ra, rb, int_cond(cc).nzcv(truth), on);
            } else {
                self.asm.cmp_reg(w64, ra, rb);
            }
        }
        int_cond(cc)
    }

    /// For a compare with `Fold::OnFlags(or)`, after `flags`: when it is made,
    /// and what it is if not.
    fn on_flags(flags: Option<Flags>, or: bool) -> Option<(Cond, bool)> {
        let Some(Flags::Cond(_, c)) = flags else {
            unreachable!("the bool before it is in the flags");
        };
        Some((if or { c.invert() } else { c }, or))
    }

    /// The bool `r`, the result of `inst`, is the condition `c` of the flags:
    /// keeps that for what reads it there, and puts it in its place if something
    /// reads it from there.
    fn flag_result(&mut self, inst: Inst, r: Value, c: Cond) {
        self.flags = Some(match self.fused_as[inst.index()] {
            Some((r, true)) => Flags::Cond(r, c.invert()),
            Some((r, false)) => Flags::Cond(r, c),
            None => Flags::Cond(r, c),
        });
        if self.fused_as[inst.index()].is_none() && !self.fused[inst.index()] {
            let d = self.dst_gpr(r);
            self.asm.cset(false, d, c);
            self.finish_gpr(r, d);
        }
    }

    /// The bit that the compare `inst` (`a cc b`) tells from, if it is one:
    /// the one a folded `band` keeps, or the sign. It is set for `ne` and
    /// `slt`.
    fn bit_test(
        &self,
        func: &Function,
        inst: Inst,
        cc: IntCC,
        a: Value,
        b: Value,
    ) -> Option<(Value, u8)> {
        match self.fold[inst.index()] {
            Fold::Tst(p, q) => self.one_bit(func, p, q),
            _ if matches!(cc, IntCC::Slt | IntCC::Sge)
                && self.konst[b.index()] == Some(0)
                && self.konst[a.index()].is_none()
                && !self.far =>
            {
                Some((a, func.value_type(a).bits() as u8 - 1))
            }
            _ => None,
        }
    }

    /// The bit of one of `p` and `q` that the other, a constant, keeps, if it
    /// keeps one and `tbz` reaches.
    fn one_bit(&self, func: &Function, p: Value, q: Value) -> Option<(Value, u8)> {
        let (x, k) = match (self.konst[p.index()], self.konst[q.index()]) {
            (None, Some(k)) => (p, k),
            (Some(k), None) => (q, k),
            _ => return None,
        };
        let k = k as u64 & width_mask(func.value_type(x));
        (k.is_power_of_two() && !self.far).then_some((x, k.trailing_zeros() as u8))
    }

    /// Sets the zero flag for `p & q == 0`, in the width of `ty`.
    fn tst(&mut self, ty: Type, p: Value, q: Value) {
        let (p, q) = if self.konst[p.index()].is_some() {
            (q, p)
        } else {
            (p, q)
        };
        let w64 = ty == Type::I64;
        let mask = width_mask(ty);
        let rp = self.load_gpr(p, SCRATCH0);
        if let Some(k) = self.konst[q.index()] {
            let k = k as u64 & mask;
            if let Some(imm) = encode_logical_imm(w64, k) {
                self.asm.logical_imm(ANDS_IMM, w64, XZR, rp, imm);
                return;
            }
            self.asm.mov_imm64(SCRATCH1, k);
            self.asm.tst_reg(w64, rp, SCRATCH1);
            return;
        }
        let rq = self.load_gpr(q, SCRATCH1);
        // (With a bool, only the lowest bit is left.)
        if matches!(ty, Type::I8 | Type::I16)
            && !self.is_bool[p.index()]
            && !self.is_bool[q.index()]
        {
            self.asm.and_reg(false, SCRATCH0, rp, rq);
            let imm = encode_logical_imm(false, mask).expect("mask");
            self.asm.logical_imm(ANDS_IMM, false, XZR, SCRATCH0, imm);
        } else {
            self.asm.tst_reg(w64, rp, rq);
        }
    }

    /// Sets the flags so that `cond`, a bool or integer, is true when the
    /// returned condition holds; reads the flags a fused compare left.
    fn select_cond(&mut self, func: &Function, cond: Value, flags: Option<Flags>) -> Cond {
        match flags {
            Some(Flags::Cond(v, cc)) if v == cond => cc,
            Some(Flags::Zero(v, x, ty, zero)) if v == cond => {
                let rx = self.load_gpr(x, SCRATCH2);
                self.test_nonzero(ty, rx);
                if zero { Cond::EQ } else { Cond::NE }
            }
            Some(Flags::Bit(v, ..)) if v == cond => unreachable!("only for a branch"),
            _ => {
                let rc = self.load_gpr(cond, SCRATCH2);
                let ty = func.value_type(cond);
                if self.is_bool[cond.index()] {
                    self.asm.cmp_imm(false, rc, 0);
                } else {
                    self.test_nonzero(ty, rc);
                }
                Cond::NE
            }
        }
    }

    /// Sets the zero flag if the integer of type `ty` in `r` is zero.
    fn test_nonzero(&mut self, ty: Type, r: Gpr) {
        match ty {
            Type::I8 | Type::I16 => {
                let imm = encode_logical_imm(false, width_mask(ty)).expect("mask");
                self.asm.logical_imm(ANDS_IMM, false, XZR, r, imm);
            }
            _ => self.asm.cmp_imm(ty == Type::I64, r, 0),
        }
    }

    /// How a `brif` on `cond` tests it.
    fn branch_test(&mut self, func: &Function, cond: Value, flags: Option<Flags>) -> Test {
        match flags {
            Some(Flags::Cond(v, cc)) if v == cond => Test::Flags(cc),
            Some(Flags::Zero(v, x, ty, zero)) if v == cond => {
                let rx = self.load_gpr(x, SCRATCH0);
                let rx = self.extend_narrow(ty, false, rx, SCRATCH0);
                Test::Zero(rx, ty == Type::I64, zero)
            }
            Some(Flags::Bit(v, x, bit, clear)) if v == cond => {
                Test::Bit(self.load_gpr(x, SCRATCH0), bit, clear)
            }
            _ => {
                // (Left out, it has no place: the flags must still say it.)
                debug_assert!(!self.skip[cond.index()], "{cond} was not computed");
                let ty = func.value_type(cond);
                let rc = self.load_gpr(cond, SCRATCH0);
                if matches!(ty, Type::I32 | Type::I64) || self.is_bool[cond.index()] {
                    Test::Zero(rc, ty == Type::I64, false)
                } else {
                    self.test_nonzero(ty, rc);
                    Test::Flags(Cond::NE)
                }
            }
        }
    }

    /// Branches to `target` if `test` holds (`when` true) or fails.
    fn branch(&mut self, test: Test, when: bool, target: Label) {
        match test {
            Test::Flags(cc) => self.asm.b_cond(if when { cc } else { cc.invert() }, target),
            Test::Zero(r, w64, zero) => {
                if zero == when {
                    self.asm.cbz(w64, r, target);
                } else {
                    self.asm.cbnz(w64, r, target);
                }
            }
            Test::Bit(r, bit, clear) => self.asm.tbz(r, bit, clear == when, target),
        }
    }

    /// Extends a narrow integer (`I8`/`I16`) in `src` into `dst` (32-bit), or
    /// returns `src` unchanged for `I32`/`I64`.
    fn extend_narrow(&mut self, ty: Type, signed: bool, src: Gpr, dst: Gpr) -> Gpr {
        match (ty, signed) {
            (Type::I8, true) => {
                self.asm.sxtb(false, dst, src);
                dst
            }
            (Type::I8, false) => {
                self.asm.uxtb(dst, src);
                dst
            }
            (Type::I16, true) => {
                self.asm.sxth(false, dst, src);
                dst
            }
            (Type::I16, false) => {
                self.asm.uxth(dst, src);
                dst
            }
            _ => src,
        }
    }

    // =========================================================================
    // Instruction emission
    // =========================================================================

    fn emit_inst(
        &mut self,
        func: &Function,
        inst: Inst,
        next_block: Option<Block>,
    ) -> Result<(), Error> {
        let res = func.inst_results(inst);
        self.kept_busy = 0;
        if self.pins_stale != [false; 2] {
            self.restore_pins(func, inst);
        }
        // Flags a fused compare left for a later instruction survive those
        // that keep them.
        let flags = if keeps_flags(func.inst(inst)) {
            None
        } else {
            self.flags.take()
        };
        match *func.inst(inst) {
            InstData::Iconst { imm, .. } => {
                let v = res[0];
                let d = self.dst_gpr(v);
                if func.value_type(v) == Type::I64 {
                    if imm64_insts(imm as u64) > 2 {
                        self.asm.ldr_lit(d.0, false, imm as u64, true);
                    } else {
                        self.asm.mov_imm64(d, imm as u64);
                    }
                } else {
                    self.asm.mov_imm32(d, imm as u32);
                }
                self.finish_gpr(v, d);
            }
            InstData::F64const { bits } => {
                let v = res[0];
                let d = self.dst_fpr(v);
                if bits == 0 {
                    self.asm.fmov_from_gpr(d, XZR);
                } else if let Some(imm8) = encode_fmov_imm(bits) {
                    self.asm.fmov_imm(d, imm8);
                } else {
                    self.asm.ldr_lit(d.0, true, bits, true);
                }
                self.finish_fpr(v, d);
            }
            InstData::Binary { op, args: [a, b] } => match self.fold[inst.index()] {
                Fold::None => self.emit_binary(func, op, res[0], a, b),
                Fold::Rem(q) => {
                    let w64 = func.value_type(a) == Type::I64;
                    let d = self.dst_gpr(res[0]);
                    let ra = self.load_gpr(a, SCRATCH0);
                    let rq = self.load_gpr(q, SCRATCH1);
                    let rb = self.load_gpr(b, SCRATCH2);
                    self.asm.msub(w64, d, rq, rb, ra);
                    self.finish_gpr(res[0], d);
                }
                Fold::InFlags => {
                    let Some(Flags::Cond(_, c)) = self.flags else {
                        unreachable!("{} is in the flags", res[0]);
                    };
                    self.flag_result(inst, res[0], c);
                }
                Fold::WithFlags(x) => {
                    let Some(Flags::Cond(_, c)) = self.flags else {
                        unreachable!("the other bool is in the flags");
                    };
                    let or = op == BinaryOp::Bor;
                    let rx = self.load_gpr(x, SCRATCH0);
                    let on = if or { c.invert() } else { c };
                    self.asm.ccmp_imm(false, rx, 0, Cond::NE.nzcv(or), on);
                    self.flag_result(inst, res[0], Cond::NE);
                }
                fold => self.emit_shift_fold(func, op, res[0], fold),
            },
            InstData::Unary { op, arg: x } => {
                self.emit_unary(func, op, res[0], x);
            }
            InstData::Overflow { op, args: [a, b] } => {
                let fused = self.fused[inst.index()];
                self.emit_overflow(func, op, res[0], res[1], a, b, fused);
                if let Some((r, invert)) = self.fused_as[inst.index()]
                    && let Some(Flags::Cond(_, c)) = self.flags
                {
                    self.flags = Some(Flags::Cond(r, if invert { c.invert() } else { c }));
                }
            }
            InstData::Icmp { cc, args: [a, b] } => {
                if let Fold::OnFlags(or) = self.fold[inst.index()] {
                    let c = self.int_flags(func, inst, cc, a, b, Self::on_flags(flags, or));
                    self.flag_result(inst, res[0], c);
                } else if self.fused_as[inst.index()].is_some() {
                    let c = self.int_flags(func, inst, cc, a, b, None);
                    self.flag_result(inst, res[0], c);
                } else if self.fused[inst.index()] {
                    self.flags = Some(
                        if matches!(cc, IntCC::Eq | IntCC::Ne)
                            && self.konst[b.index()] == Some(0)
                            && self.fold[inst.index()] == Fold::None
                            && self.adjacent[inst.index()]
                        {
                            Flags::Zero(res[0], a, func.value_type(a), cc == IntCC::Eq)
                        } else if self.adjacent[inst.index()]
                            && let Some((x, bit)) = self.bit_test(func, inst, cc, a, b)
                        {
                            Flags::Bit(res[0], x, bit, matches!(cc, IntCC::Eq | IntCC::Sge))
                        } else {
                            Flags::Cond(res[0], self.int_flags(func, inst, cc, a, b, None))
                        },
                    );
                } else {
                    let c = self.int_flags(func, inst, cc, a, b, None);
                    self.flag_result(inst, res[0], c);
                }
            }
            InstData::Fcmp { cc, args: [a, b] } => {
                let fa = self.load_fpr(a, FSCRATCH0);
                let fb = self.load_fpr(b, FSCRATCH1);
                let c = float_cond(cc);
                if let Fold::OnFlags(or) = self.fold[inst.index()] {
                    let (on, truth) = Self::on_flags(flags, or).expect("on flags");
                    self.asm.fccmp(fa, fb, c.nzcv(truth), on);
                } else {
                    self.asm.fcmp(fa, fb);
                }
                self.flag_result(inst, res[0], c);
            }
            InstData::Select { cond, args: [a, b] } => {
                let cc = self.select_cond(func, cond, flags);
                let v = res[0];
                let ty = func.value_type(v);
                if ty.is_int() {
                    let w64 = ty == Type::I64;
                    let d = self.dst_gpr(v);
                    match (self.konst[a.index()], self.konst[b.index()]) {
                        (Some(1), Some(0)) => self.asm.cset(w64, d, cc),
                        (Some(0), Some(1)) => self.asm.cset(w64, d, cc.invert()),
                        (_, Some(1)) => {
                            let ra = self.src_gpr(a, SCRATCH0);
                            self.asm.csinc(w64, d, ra, XZR, cc);
                        }
                        _ => {
                            let ra = self.src_gpr(a, SCRATCH0);
                            let rb = self.src_gpr(b, SCRATCH1);
                            self.asm.csel(w64, d, ra, rb, cc);
                        }
                    }
                    self.finish_gpr(v, d);
                } else {
                    let fa = self.load_fpr(a, FSCRATCH0);
                    let fb = self.load_fpr(b, FSCRATCH1);
                    let d = self.dst_fpr(v);
                    self.asm.fcsel(d, fa, fb, cc);
                    self.finish_fpr(v, d);
                }
            }
            InstData::Convert { op, arg: x, .. } => {
                self.emit_convert(func, op, res[0], x);
            }
            InstData::Load {
                addr,
                offset,
                access,
                signed,
                ..
            } => {
                let v = res[0];
                let ty = func.value_type(v);
                if let Fold::Fwd(x) = self.fold[inst.index()] {
                    self.take(func, v, x);
                    return Ok(());
                }
                let (base, index, off) = self.mem_addr(inst, addr, offset, SCRATCH1);
                if ty.is_int() {
                    let d = self.dst_gpr(v);
                    match index {
                        Some((ri, scaled)) => {
                            self.asm
                                .ldr_reg(type_size(access), signed, d, base, ri, scaled);
                        }
                        None => {
                            self.asm
                                .ldr_off(type_size(access), signed, d, base, off, SCRATCH1);
                        }
                    }
                    self.finish_gpr(v, d);
                } else {
                    let d = self.dst_fpr(v);
                    match index {
                        Some((ri, scaled)) => self.asm.fldr_reg(d, base, ri, scaled),
                        None => self.asm.fldr_off(d, base, off, SCRATCH1),
                    }
                    self.finish_fpr(v, d);
                }
            }
            InstData::Store {
                value,
                addr,
                offset,
                access,
            } => {
                if func.value_type(value).is_int() {
                    let (base, index, off) = self.mem_addr(inst, addr, offset, SCRATCH2);
                    let rv = self.src_gpr(value, SCRATCH1);
                    match index {
                        Some((ri, scaled)) => {
                            self.asm.str_reg(type_size(access), rv, base, ri, scaled);
                        }
                        None => self.asm.str_off(type_size(access), rv, base, off, SCRATCH2),
                    }
                } else {
                    let fv = self.load_fpr(value, FSCRATCH0);
                    let (base, index, off) = self.mem_addr(inst, addr, offset, SCRATCH1);
                    match index {
                        Some((ri, scaled)) => self.asm.fstr_reg(fv, base, ri, scaled),
                        None => self.asm.fstr_off(fv, base, off, SCRATCH1),
                    }
                }
            }
            InstData::StackAddr { slot, offset } => {
                let v = res[0];
                let d = self.dst_gpr(v);
                let (base, off) = self.frame_at(self.slot_disp[slot.index()] + offset);
                self.asm.add_offset(d, base, i64::from(off), SCRATCH1);
                self.finish_gpr(v, d);
            }
            InstData::StackLoad { slot, offset, .. } => {
                let v = res[0];
                let ty = func.value_type(v);
                let (base, off) = self.frame_at(self.slot_disp[slot.index()] + offset);
                let r = self.var_reg[slot.index()];
                if let Fold::Fwd(x) = self.fold[inst.index()] {
                    self.take(func, v, x);
                } else if r != NO_REG && ty.is_int() {
                    let d = self.dst_gpr(v);
                    self.asm.mov_reg(true, d, Gpr(r));
                    self.finish_gpr(v, d);
                } else if r != NO_REG {
                    let d = self.dst_fpr(v);
                    self.asm.fmov_reg(d, Fpr(r));
                    self.finish_fpr(v, d);
                } else if ty.is_int() {
                    let d = self.dst_gpr(v);
                    self.asm
                        .ldr_off(type_size(ty), false, d, base, off, SCRATCH1);
                    self.finish_gpr(v, d);
                } else {
                    let d = self.dst_fpr(v);
                    self.asm.fldr_off(d, base, off, SCRATCH1);
                    self.finish_fpr(v, d);
                }
            }
            InstData::StackStore {
                value,
                slot,
                offset,
            } => {
                let ty = func.value_type(value);
                let (base, off) = self.frame_at(self.slot_disp[slot.index()] + offset);
                let r = self.var_reg[slot.index()];
                if r != NO_REG && ty.is_int() {
                    self.load_gpr_into(value, Gpr(r));
                } else if r != NO_REG {
                    self.load_fpr_into(value, Fpr(r));
                } else if ty.is_int() {
                    let rv = self.src_gpr(value, SCRATCH0);
                    self.asm.str_off(type_size(ty), rv, base, off, SCRATCH1);
                } else {
                    let fv = self.load_fpr(value, FSCRATCH0);
                    self.asm.fstr_off(fv, base, off, SCRATCH0);
                }
            }
            InstData::IsLinked { func: fref } => {
                let id = func.func_ref(fref).id;
                // Right before a branch on it, a jump that the module makes a
                // `nop` while the link is set.
                if self.near.get(id.index()).copied().unwrap_or(false)
                    && self.uses[res[0].index()] == 1
                    && let Some(brif) = self.branch_after(func, inst)
                    && let InstData::Brif {
                        cond,
                        then_dest,
                        else_dest,
                    } = *func.inst(brif)
                    && cond == res[0]
                    && then_dest.args.is_empty()
                    && else_dest.args.is_empty()
                {
                    let stale = std::mem::take(&mut self.pins_stale);
                    self.load_pins(stale);
                    self.link_tests.push((self.asm.pos(), id));
                    self.asm.b(self.goto[else_dest.block.index()]);
                    if next_block != Some(self.goto_block[then_dest.block.index()]) {
                        self.asm.b(self.goto[then_dest.block.index()]);
                    }
                    self.no_code[brif.index()] = true;
                    return Ok(());
                }
                self.links_read.push(id);
                self.emit_address(id);
                self.store_gpr(res[0], X16);
            }
            InstData::GetFramePointer => {
                let v = res[0];
                let d = self.dst_gpr(v);
                let (base, off) = self.frame_at(0);
                self.asm.add_offset(d, base, i64::from(off), SCRATCH1);
                self.finish_gpr(v, d);
            }
            InstData::GetStackPointer => {
                let v = res[0];
                let d = self.dst_gpr(v);
                self.asm.mov_sp(d, SP);
                self.finish_gpr(v, d);
            }
            InstData::AtomicLoad { addr, .. } => {
                let v = res[0];
                let sz = type_size(func.value_type(v));
                let (ra, off) = match self.fold[inst.index()] {
                    Fold::Reg(base, off) => (self.load_gpr(base, SCRATCH0), off),
                    _ => (self.load_gpr(addr, SCRATCH0), 0),
                };
                let d = self.dst_gpr(v);
                if off != 0 {
                    self.asm.ldapur(sz, d, ra, off);
                } else if self.rcpc {
                    self.asm.ldapr(sz, d, ra);
                } else {
                    self.asm.ldar(sz, d, ra);
                }
                self.finish_gpr(v, d);
            }
            InstData::AtomicStore { value, addr } => {
                let sz = type_size(func.value_type(value));
                let (ra, off) = match self.fold[inst.index()] {
                    Fold::Reg(base, off) => (self.load_gpr(base, SCRATCH0), off),
                    _ => (self.load_gpr(addr, SCRATCH0), 0),
                };
                let rv = self.load_gpr(value, SCRATCH1);
                if off != 0 {
                    self.asm.stlur(sz, rv, ra, off);
                } else {
                    self.asm.stlr(sz, rv, ra);
                }
            }
            InstData::AtomicRmw { op, addr, value } => {
                let v = res[0];
                let ty = func.value_type(v);
                let sz = type_size(ty);
                let w64 = ty == Type::I64;
                let ra = self.load_gpr(addr, SCRATCH2);
                let rv = self.load_gpr(value, SCRATCH1);
                let addr_r = if ra == SCRATCH0 || ra == SCRATCH1 {
                    self.asm.mov_reg(true, SCRATCH2, ra);
                    SCRATCH2
                } else {
                    ra
                };
                self.kept_regs &= !ARG_MASK;
                self.emit_atomic_rmw(op, sz, w64, v, addr_r, rv);
            }
            InstData::AtomicCas {
                addr,
                expected,
                replacement,
            } => {
                let v = res[0];
                let ty = func.value_type(v);
                self.emit_atomic_cas(ty, v, addr, expected, replacement);
            }
            InstData::Fence => {
                self.asm.dmb_ish();
            }
            InstData::CompilerFence => {}
            InstData::Call { func: fref, args } => {
                let f = func.func_ref(fref);
                let is_internal = f.sig.call_conv.is_internal();
                let live = self.live_after.get(inst.index()).copied().unwrap_or(0);
                if is_internal {
                    self.sync_vars(true, live);
                }
                self.emit_call_args(func, args, &f.sig);
                self.emit_call_direct(f.id);
                self.kept_after_call(is_internal);
                if is_internal {
                    self.note_internal_call();
                    self.after_internal_call(live);
                }
                self.store_call_result(func, res);
            }
            InstData::CallIndirect { sig, callee, args } => {
                let s = func.sig_ref(sig);
                let is_internal = s.call_conv.is_internal();
                let live = self.live_after.get(inst.index()).copied().unwrap_or(0);
                if is_internal {
                    self.sync_vars(true, live);
                }
                let target = self.call_target(callee, s.call_conv);
                self.emit_call_args(func, args, s);
                self.asm.blr(target);
                self.kept_after_call(is_internal);
                if is_internal {
                    self.note_internal_call();
                    self.after_internal_call(live);
                }
                self.store_call_result(func, res);
            }
            InstData::TryCall {
                func: fref,
                args,
                dests,
            } => {
                let f = func.func_ref(fref);
                let is_internal = f.sig.call_conv.is_internal();
                let has_ret = !f.sig.returns.is_empty();
                let ret_ty = f.sig.returns.first().copied();
                let keep = self.try_keep(func, dests, is_internal);
                self.sync_vars(true, keep);
                self.emit_call_args(func, args, &f.sig);
                self.emit_call_direct(f.id);
                self.kept_after_call(is_internal);
                let ret_addr = self.asm.pos();
                if is_internal {
                    self.note_internal_call();
                }
                self.emit_after_try_call(
                    func,
                    dests,
                    ret_addr,
                    has_ret,
                    ret_ty,
                    is_internal,
                    next_block,
                );
            }
            InstData::TryCallIndirect {
                sig,
                callee,
                args,
                dests,
            } => {
                let s = func.sig_ref(sig);
                let is_internal = s.call_conv.is_internal();
                let has_ret = !s.returns.is_empty();
                let ret_ty = s.returns.first().copied();
                let keep = self.try_keep(func, dests, is_internal);
                self.sync_vars(true, keep);
                let target = self.call_target(callee, s.call_conv);
                self.emit_call_args(func, args, s);
                self.asm.blr(target);
                self.kept_after_call(is_internal);
                let ret_addr = self.asm.pos();
                if is_internal {
                    self.note_internal_call();
                }
                self.emit_after_try_call(
                    func,
                    dests,
                    ret_addr,
                    has_ret,
                    ret_ty,
                    is_internal,
                    next_block,
                );
            }
            InstData::Jump { dest } => {
                if let Some(head) = self.small_head(func, dest.block) {
                    let args = func.list(dest.args);
                    if !args.is_empty() {
                        self.emit_parallel_move(func, args, func.block_params(head));
                    }
                    self.flags = None;
                    for &i in func.block_insts(head) {
                        if !self.no_code[i.index()] {
                            self.emit_inst(func, i, next_block)?;
                            self.forget_results(func, i);
                        }
                    }
                    return Ok(());
                }
                self.emit_edge(func, dest.block, dest.args, next_block);
                if flags.is_some()
                    && func.list(dest.args).is_empty()
                    && self.runs_on(func, dest.block, next_block)
                {
                    self.flags = flags;
                    self.fell_through = true;
                }
            }
            InstData::Brif {
                cond,
                then_dest,
                else_dest,
            } => {
                // Of the two branches of a `Split`, the first.
                let split = match self.fold[inst.index()] {
                    Fold::Split(k) => Some(self.splits[k as usize]),
                    _ => None,
                };
                let (mut cond, mut flags) = (cond, flags);
                let (mut then_dest, mut else_dest) = (then_dest, else_dest);
                if let Some(s) = split {
                    let a = func.inst_results(s.first)[0];
                    self.emit_inst(func, s.first, None)?;
                    let first = self.flags.take();
                    let first = self.branch_test(func, a, first);
                    self.branch(first, s.when, self.goto[s.to.index()]);
                    self.emit_inst(func, s.second, None)?;
                    flags = self.flags.take();
                    cond = func.inst_results(s.second)[0];
                    (then_dest.block, else_dest.block) = (s.then_to, s.else_to);
                }
                let test = match self.fold[inst.index()] {
                    Fold::Tst(p, q) => match self.one_bit(func, p, q) {
                        Some((x, bit)) => Test::Bit(self.load_gpr(x, SCRATCH0), bit, false),
                        None => {
                            self.tst(func.value_type(p), p, q);
                            Test::Flags(Cond::NE)
                        }
                    },
                    _ => self.branch_test(func, cond, flags),
                };
                let then_empty = self.no_moves(func, then_dest.block, then_dest.args);
                let else_empty = self.no_moves(func, else_dest.block, else_dest.args);

                if then_empty && else_empty {
                    if next_block == Some(self.goto_block[then_dest.block.index()]) {
                        self.branch(test, false, self.goto[else_dest.block.index()]);
                    } else if next_block == Some(self.goto_block[else_dest.block.index()]) {
                        self.branch(test, true, self.goto[then_dest.block.index()]);
                    } else {
                        // One branch is enough where control mostly goes: back
                        // in a loop, and not to cold code.
                        let mostly =
                            |b: Block| (self.asm.is_bound(self.goto[b.index()]), !func.is_cold(b));
                        let when = mostly(then_dest.block) >= mostly(else_dest.block);
                        let (first, other) = match when {
                            true => (then_dest.block, else_dest.block),
                            false => (else_dest.block, then_dest.block),
                        };
                        self.branch(test, when, self.goto[first.index()]);
                        self.asm.b(self.goto[other.index()]);
                    }
                } else {
                    // What the registers keep at the branch they also do
                    // where it goes, whatever the moves after it change.
                    let kept = (self.kept_regs, self.kept_at);
                    let taken = if else_empty {
                        self.branch(test, false, self.goto[else_dest.block.index()]);
                        self.emit_edge(func, then_dest.block, then_dest.args, next_block);
                        else_dest.block
                    } else if then_empty {
                        self.branch(test, true, self.goto[then_dest.block.index()]);
                        self.emit_edge(func, else_dest.block, else_dest.args, next_block);
                        then_dest.block
                    } else {
                        let else_stub = self.asm.new_label();
                        self.branch(test, false, else_stub);
                        self.emit_edge(func, then_dest.block, then_dest.args, None);
                        self.asm.bind(else_stub);
                        (self.kept_regs, self.kept_at) = kept;
                        self.emit_edge(func, else_dest.block, else_dest.args, next_block);
                        if next_block == Some(then_dest.block) {
                            self.kept_regs = 0;
                        }
                        return Ok(());
                    };
                    if next_block == Some(taken) {
                        (self.kept_regs, self.kept_at) = kept;
                    }
                    return Ok(());
                }
                // Also where the one not laid out next starts, later.
                if self.kept_regs != 0 {
                    for to in [then_dest.block, else_dest.block] {
                        if next_block != Some(to) && self.only_from_here(func, to) {
                            self.kept_for = Some((to, self.kept_regs, self.kept_at));
                        }
                    }
                }
            }
            InstData::BrTable { index, table } => {
                let ity = func.value_type(index);
                let ri = self.load_gpr(index, SCRATCH0);
                // (Its edges' moves follow each other in the code only.)
                self.kept_regs = 0;
                let ri = match ity {
                    Type::I8 => {
                        self.asm.uxtb(SCRATCH0, ri);
                        SCRATCH0
                    }
                    Type::I16 => {
                        self.asm.uxth(SCRATCH0, ri);
                        SCRATCH0
                    }
                    Type::I32 => {
                        self.asm.mov_reg(false, SCRATCH0, ri);
                        SCRATCH0
                    }
                    Type::I64 => ri,
                    Type::F64 => unreachable!(),
                };
                let jt = func.jump_table(table);
                let len = jt.targets.len() as u64;
                let def_stub = self.asm.new_label();
                if len == 0 {
                    self.emit_edge(func, jt.default.block, jt.default.args, next_block);
                } else if len <= 4 {
                    // A few targets: compare and branch, as a jump table's
                    // indirect branch is the harder one to predict. Targets
                    // with arguments go through stubs after the chain.
                    let mut stubs = [None; 4];
                    for (k, t) in jt.targets.iter().enumerate() {
                        let l = if func.list(t.args).is_empty() {
                            self.goto[t.block.index()]
                        } else {
                            let l = self.asm.new_label();
                            stubs[k] = Some(l);
                            l
                        };
                        if k == 0 {
                            self.asm.cbz(true, ri, l);
                        } else {
                            self.asm.cmp_imm(true, ri, k as u32);
                            self.asm.b_cond(Cond::EQ, l);
                        }
                    }
                    if stubs.iter().any(Option::is_some) {
                        self.asm.b(def_stub);
                        for (k, t) in jt.targets.iter().enumerate() {
                            if let Some(l) = stubs[k] {
                                self.asm.bind(l);
                                self.kept_regs = 0;
                                self.emit_edge(func, t.block, t.args, None);
                            }
                        }
                        self.asm.bind(def_stub);
                    }
                    self.kept_regs = 0;
                    self.emit_edge(func, jt.default.block, jt.default.args, next_block);
                } else {
                    if len < 4096 {
                        self.asm.cmp_imm(true, ri, len as u32);
                    } else {
                        self.asm.mov_imm64(SCRATCH1, len);
                        self.asm.cmp_reg(true, ri, SCRATCH1);
                    }
                    self.asm.b_cond(Cond::HS, def_stub);

                    let tbl_label = self.asm.new_label();
                    self.asm.adr(SCRATCH1, tbl_label);
                    self.asm
                        .ldr_reg(Size::S32, true, SCRATCH2, SCRATCH1, ri, true);
                    self.asm.add_reg(true, SCRATCH1, SCRATCH1, SCRATCH2);
                    self.asm.br(SCRATCH1);

                    // Emit jump table inline so it lies inside this instruction's srcloc span.
                    let mut entry_labels = Vec::with_capacity(jt.targets.len());
                    let mut stubs: Vec<(Label, Block, ValueList)> = Vec::new();
                    for t in &jt.targets {
                        if func.list(t.args).is_empty() {
                            entry_labels.push(self.goto[t.block.index()]);
                        } else {
                            let sl = self.asm.new_label();
                            entry_labels.push(sl);
                            stubs.push((sl, t.block, t.args));
                        }
                    }
                    let tbl_start = self.asm.pos();
                    self.asm.bind(tbl_label);
                    for lbl in entry_labels {
                        self.asm.table_entry(tbl_start, lbl);
                    }
                    let tbl_end = self.asm.pos();
                    self.data_ranges.push((tbl_start, tbl_end));

                    for (sl, blk, args) in stubs {
                        self.asm.bind(sl);
                        self.kept_regs = 0;
                        self.emit_edge(func, blk, args, None);
                    }

                    self.asm.bind(def_stub);
                    self.kept_regs = 0;
                    self.emit_edge(func, jt.default.block, jt.default.args, next_block);
                }
                // The block laid out next may be a target, reached past the
                // moves of the default's edge.
                self.kept_regs = 0;
            }
            InstData::Return { args } => {
                let vals = func.list(args);
                if let Some(&v) = vals.first() {
                    if func.value_type(v).is_int() {
                        self.load_gpr_into(v, X0);
                    } else {
                        self.load_fpr_into(v, D0);
                    }
                }
                self.emit_epilogue();
            }
            InstData::Trap => {
                self.asm.brk(0);
            }
        }
        Ok(())
    }

    /// The last instruction of the block being emitted, if `inst` is the one
    /// before it that makes code.
    fn branch_after(&self, func: &Function, inst: Inst) -> Option<Inst> {
        let mut code =
            (func.block_insts(self.block?).iter().rev()).filter(|i| !self.no_code[i.index()]);
        let last = *code.next()?;
        (code.next() == Some(&inst)).then_some(last)
    }

    /// The block that a jump to `to` goes back to, if that is the head of a
    /// loop that does little but test whether to go on: its code then goes
    /// here again in place of the jump, so that a round of the loop takes one
    /// branch, not two. (Here the registers are as they are at the head, so
    /// the same code does the same.)
    fn small_head(&self, func: &Function, to: Block) -> Option<Block> {
        let head = self.goto_block[to.index()];
        if self.block_start[head.index()] > self.block_at {
            return None;
        }
        self.copied(func, head).then_some(head)
    }

    /// Whether only the block being emitted leads to `to`, from one place.
    fn only_from_here(&self, func: &Function, to: Block) -> bool {
        if func.is_entry(to) || self.preds[to.index()] != 1 {
            return false;
        }
        let from = func.layout()[self.pred_pos[to.index()] as usize];
        self.block_start[from.index()] == self.block_at && !self.copied(func, from)
    }

    /// Whether the code of `block` goes in place of jumps back to it: so what
    /// follows it is reached from there too.
    fn copied(&self, func: &Function, block: Block) -> bool {
        let start = self.block_start[block.index()];
        let from = self.heads.partition_point(|e| e.0 < start);
        self.heads[from..]
            .iter()
            .take_while(|e| e.0 == start)
            .any(|e| e.2)
            && self.small(func, block)
    }

    /// Whether `block` does little but test which way to go on.
    fn small(&self, func: &Function, block: Block) -> bool {
        let mut n = 0;
        for &i in func.block_insts(block) {
            if self.no_code[i.index()] {
                continue;
            }
            n += 1;
            match func.inst(i) {
                InstData::Brif { .. } => return true,
                InstData::Icmp { .. }
                | InstData::Fcmp { .. }
                | InstData::Binary { .. }
                | InstData::Load { .. }
                | InstData::StackLoad { .. }
                    if n < 4 => {}
                _ => return false,
            }
        }
        false
    }

    /// Whether a loop with no other loop in it starts at `block`, by the
    /// layout, and whether all that go back to it are jumps.
    fn heads_innermost_loop(&self, block: Block) -> Option<bool> {
        let start = self.block_start[block.index()];
        let after = self.heads.partition_point(|e| e.0 <= start);
        let (s, end, _) = self.heads[after.checked_sub(1)?];
        let inner = self.heads.get(after).is_none_or(|next| next.0 > end);
        let mut back = self.heads[..after].iter().rev();
        (s == start && inner).then(|| back.by_ref().take_while(|e| e.0 == s).all(|e| e.2))
    }

    fn emit_epilogue(&mut self) {
        // Restore callee-saved FPRs in pairs.
        let mut i = 0;
        while i < self.saved_fpr.len() {
            let off = self.saved_fpr_disp + (i as i32) * 8;
            if i + 1 < self.saved_fpr.len() && (-512..=504).contains(&off) {
                self.asm
                    .fldp_off(self.saved_fpr[i], self.saved_fpr[i + 1], FP, off);
                i += 2;
            } else {
                self.asm.fldr_off(self.saved_fpr[i], FP, off, SCRATCH0);
                i += 1;
            }
        }
        // Restore callee-saved GPRs in pairs.
        let mut i = 0;
        while i < self.saved_gpr.len() {
            let off = self.saved_gpr_disp + (i as i32) * 8;
            if i + 1 < self.saved_gpr.len() && (-512..=504).contains(&off) {
                self.asm
                    .ldp_off(self.saved_gpr[i], self.saved_gpr[i + 1], FP, off);
                i += 2;
            } else {
                self.asm
                    .ldr_off(Size::S64, false, self.saved_gpr[i], FP, off, SCRATCH0);
                i += 1;
            }
        }
        if self.no_fp {
            let frame = self.frame;
            if frame == 8 && self.saves_lr {
                self.asm.ldp_post(XZR, LR, SP, 16);
            } else {
                if self.saves_lr {
                    self.asm.ldr_off(Size::S64, false, LR, SP, frame, SCRATCH0);
                }
                self.asm.add_offset(SP, SP, i64::from(frame + 8), SCRATCH0);
            }
        } else {
            if self.frame > 0 {
                self.asm.mov_sp(SP, FP);
            }
            self.asm.ldp_post(FP, LR, SP, 16);
        }
        self.asm.ret();
    }

    /// An integer binary operation with a fold of `fold_shifts`.
    fn emit_shift_fold(&mut self, func: &Function, op: BinaryOp, res: Value, fold: Fold) {
        let w64 = func.value_type(res) == Type::I64;
        let d = self.dst_gpr(res);
        match fold {
            Fold::Shifted(x, y, kind, n) => {
                let base = match op {
                    BinaryOp::Iadd => ADD_SH,
                    BinaryOp::Isub => SUB_SH,
                    BinaryOp::Band => AND_SH,
                    BinaryOp::Bor => ORR_SH,
                    _ => EOR_SH,
                };
                let rx = self.load_gpr(x, SCRATCH0);
                let ry = self.load_gpr(y, SCRATCH1);
                self.asm.alu_shifted(base, w64, d, rx, ry, kind, n);
            }
            Fold::Rot(x, r) => {
                let rx = self.load_gpr(x, SCRATCH0);
                self.asm.alu_shifted(ORR_SH, w64, d, XZR, rx, Shift::Ror, r);
            }
            Fold::Ubfx(x, lsb, width) => {
                let rx = self.load_gpr(x, SCRATCH0);
                self.asm.ubfm(w64, d, rx, lsb, lsb + width - 1);
            }
            Fold::Mul(a, x, y) => {
                let ra = self.load_gpr(a, SCRATCH0);
                let rx = self.load_gpr(x, SCRATCH1);
                let ry = self.load_gpr(y, SCRATCH2);
                match op {
                    BinaryOp::Iadd => self.asm.madd(w64, d, rx, ry, ra),
                    _ => self.asm.msub(w64, d, rx, ry, ra),
                }
            }
            _ => unreachable!(),
        }
        self.finish_gpr(res, d);
    }

    fn emit_binary(&mut self, func: &Function, op: BinaryOp, res: Value, a: Value, b: Value) {
        let ty = func.value_type(res);
        if op.is_float() {
            let fa = self.load_fpr(a, FSCRATCH0);
            let fb = self.load_fpr(b, FSCRATCH1);
            let d = self.dst_fpr(res);
            match op {
                BinaryOp::Fadd => self.asm.fadd(d, fa, fb),
                BinaryOp::Fsub => self.asm.fsub(d, fa, fb),
                BinaryOp::Fmul => self.asm.fmul(d, fa, fb),
                BinaryOp::Fdiv => self.asm.fdiv(d, fa, fb),
                _ => unreachable!(),
            }
            self.finish_fpr(res, d);
            return;
        }

        let w64 = ty == Type::I64;
        let d = self.dst_gpr(res);
        let (ka, kb) = (self.konst[a.index()], self.konst[b.index()]);
        // The operand that is not a constant, and the constant, for
        // operations where the order does not matter (or the constant is
        // second).
        let with_const = match (ka, kb) {
            (_, Some(k)) => Some((a, k)),
            (Some(k), None) if commutes(op) => Some((b, k)),
            _ => None,
        };
        match op {
            BinaryOp::Iadd | BinaryOp::Isub => {
                if let Some((x, k)) = with_const {
                    let k = if op == BinaryOp::Isub {
                        k.wrapping_neg()
                    } else {
                        k
                    };
                    let rx = self.load_gpr(x, SCRATCH0);
                    self.add_const(w64, d, rx, k);
                } else {
                    let ra = self.src_gpr(a, SCRATCH0);
                    let rb = self.src_gpr(b, SCRATCH1);
                    if op == BinaryOp::Iadd {
                        self.asm.add_reg(w64, d, ra, rb);
                    } else {
                        self.asm.sub_reg(w64, d, ra, rb);
                    }
                }
            }
            BinaryOp::Imul => match with_const {
                Some((x, k)) => {
                    let rx = self.load_gpr(x, SCRATCH0);
                    self.mul_const(w64, d, rx, k);
                }
                None => {
                    let ra = self.load_gpr(a, SCRATCH0);
                    let rb = self.load_gpr(b, SCRATCH1);
                    self.asm.mul(w64, d, ra, rb);
                }
            },
            BinaryOp::Umulhi => {
                let ra = self.load_gpr(a, SCRATCH0);
                let rb = self.load_gpr(b, SCRATCH1);
                self.asm.umulh(d, ra, rb);
            }
            BinaryOp::Band | BinaryOp::Bor | BinaryOp::Bxor => {
                let (sh, imm_op) = match op {
                    BinaryOp::Band => (AND_SH, AND_IMM),
                    BinaryOp::Bor => (ORR_SH, ORR_IMM),
                    _ => (EOR_SH, EOR_IMM),
                };
                let ones = |k: i64| if w64 { k == -1 } else { k as u32 == u32::MAX };
                match with_const {
                    Some((x, k)) => {
                        let rx = self.load_gpr(x, SCRATCH0);
                        let bits = if w64 { k as u64 } else { k as u32 as u64 };
                        match (op, k) {
                            (BinaryOp::Band, 0) => self.asm.mov_reg(w64, d, XZR),
                            (BinaryOp::Bor | BinaryOp::Bxor, 0) => self.asm.mov_reg(w64, d, rx),
                            (BinaryOp::Band, k) if ones(k) => self.asm.mov_reg(w64, d, rx),
                            (BinaryOp::Bxor, k) if ones(k) => self.asm.mvn(w64, d, rx),
                            (BinaryOp::Bor, k) if ones(k) => self.asm.mov_imm64(d, u64::MAX),
                            _ => {
                                if let Some(imm) = encode_logical_imm(w64, bits) {
                                    self.asm.logical_imm(imm_op, w64, d, rx, imm);
                                } else {
                                    self.asm.mov_imm64(SCRATCH1, k as u64);
                                    self.asm
                                        .alu_shifted(sh, w64, d, rx, SCRATCH1, Shift::Lsl, 0);
                                }
                            }
                        }
                    }
                    None => {
                        let ra = self.load_gpr(a, SCRATCH0);
                        let rb = self.load_gpr(b, SCRATCH1);
                        self.asm.alu_shifted(sh, w64, d, ra, rb, Shift::Lsl, 0);
                    }
                }
            }
            BinaryOp::Ishl | BinaryOp::Sshr | BinaryOp::Ushr | BinaryOp::Rotr => {
                let bits = ty.bits() as u8;
                if let Some(k) = kb {
                    let n = (k as u8) & (bits - 1);
                    let ra = self.load_gpr(a, SCRATCH0);
                    match (op, ty) {
                        (BinaryOp::Ishl, _) => self.asm.lsl_imm(w64, d, ra, n),
                        (BinaryOp::Ushr, Type::I8 | Type::I16) => {
                            self.asm.ubfm(false, d, ra, n, bits - 1);
                        }
                        (BinaryOp::Sshr, Type::I8 | Type::I16) => {
                            self.asm.sbfm(false, d, ra, n, bits - 1);
                        }
                        (BinaryOp::Ushr, _) => self.asm.lsr_imm(w64, d, ra, n),
                        (BinaryOp::Rotr, _) => {
                            self.asm.alu_shifted(ORR_SH, w64, d, XZR, ra, Shift::Ror, n);
                        }
                        _ => self.asm.asr_imm(w64, d, ra, n),
                    }
                } else {
                    let ra = self.load_gpr(a, SCRATCH0);
                    let rb = self.load_gpr(b, SCRATCH1);
                    let mask = match ty {
                        Type::I8 => 7u64,
                        Type::I16 => 15u64,
                        _ => 0,
                    };
                    let shift_r = if mask != 0 {
                        let imm = encode_logical_imm(false, mask).unwrap();
                        self.asm.logical_imm(AND_IMM, false, SCRATCH1, rb, imm);
                        SCRATCH1
                    } else {
                        rb
                    };
                    let lhs = match op {
                        BinaryOp::Sshr => self.extend_narrow(ty, true, ra, SCRATCH0),
                        BinaryOp::Ushr => self.extend_narrow(ty, false, ra, SCRATCH0),
                        _ => ra,
                    };
                    match op {
                        BinaryOp::Ishl => self.asm.lslv(w64, d, lhs, shift_r),
                        BinaryOp::Sshr => self.asm.asrv(w64, d, lhs, shift_r),
                        BinaryOp::Rotr => self.asm.rorv(w64, d, lhs, shift_r),
                        _ => self.asm.lsrv(w64, d, lhs, shift_r),
                    }
                }
            }
            BinaryOp::Sdiv | BinaryOp::Udiv | BinaryOp::Srem | BinaryOp::Urem => {
                let signed = matches!(op, BinaryOp::Sdiv | BinaryOp::Srem);
                let is_rem = matches!(op, BinaryOp::Srem | BinaryOp::Urem);
                if let Some(k) = kb
                    && matches!(ty, Type::I32 | Type::I64)
                    && self.divide_by_const(w64, signed, is_rem, d, a, k)
                {
                    self.finish_gpr(res, d);
                    return;
                }
                let ra = self.load_gpr(a, SCRATCH0);
                let rb = self.load_gpr(b, SCRATCH1);
                let lhs = self.extend_narrow(ty, signed, ra, SCRATCH0);
                let rhs = self.extend_narrow(ty, signed, rb, SCRATCH1);
                // Trap on division by zero, unless dividing by a constant.
                let k = kb.map(|k| ext(k, ty, signed));
                if k.is_none_or(|k| k == 0) {
                    let trap = self.trap();
                    self.asm.cbz(w64, rhs, trap);
                }
                // For signed 32/64-bit `sdiv`, trap on INT_MIN / -1 (`srem` gives 0).
                if signed
                    && !is_rem
                    && matches!(ty, Type::I32 | Type::I64)
                    && k.is_none_or(|k| k == -1)
                {
                    // If `rhs` is -1, `lhs - 1` overflows for the minimum only.
                    let trap = self.trap();
                    self.asm.cmn_imm(w64, rhs, 1);
                    self.asm.ccmp_imm(w64, lhs, 1, 0, Cond::EQ);
                    self.asm.b_cond(Cond::VS, trap);
                }
                if is_rem {
                    if signed {
                        self.asm.sdiv(w64, SCRATCH2, lhs, rhs);
                    } else {
                        self.asm.udiv(w64, SCRATCH2, lhs, rhs);
                    }
                    self.asm.msub(w64, d, SCRATCH2, rhs, lhs);
                } else if signed {
                    self.asm.sdiv(w64, d, lhs, rhs);
                } else {
                    self.asm.udiv(w64, d, lhs, rhs);
                }
            }
            _ => unreachable!(),
        }
        self.finish_gpr(res, d);
    }

    /// Where to branch to trap.
    fn trap(&mut self) -> Label {
        let asm = &mut self.asm;
        *self.trap.get_or_insert_with(|| asm.new_label())
    }

    /// `d = k`, from the literal pool if that is fewer instructions.
    fn const_into(&mut self, d: Gpr, k: u64) {
        if imm64_insts(k) > 2 {
            self.asm.ldr_lit(d.0, false, k, true);
        } else {
            self.asm.mov_imm64(d, k);
        }
    }

    /// `d = x + k`.
    fn add_const(&mut self, w64: bool, d: Gpr, x: Gpr, k: i64) {
        if k == 0 {
            self.asm.mov_reg(w64, d, x);
        } else if let Some((imm, sh)) = arith_imm(k as u64) {
            self.asm.add_imm(w64, d, x, imm, sh);
        } else if let Some((imm, sh)) = arith_imm(k.unsigned_abs()).filter(|_| k < 0) {
            self.asm.sub_imm(w64, d, x, imm, sh);
        } else {
            self.asm.mov_imm64(SCRATCH1, k as u64);
            self.asm.add_reg(w64, d, x, SCRATCH1);
        }
    }

    /// `d = x * k`, with shifts where they do.
    fn mul_const(&mut self, w64: bool, d: Gpr, x: Gpr, k: i64) {
        let k = if w64 { k } else { k as i32 as i64 };
        match k {
            0 => self.asm.mov_reg(w64, d, XZR),
            1 => self.asm.mov_reg(w64, d, x),
            -1 => self.asm.neg(w64, d, x),
            _ if k > 0 && (k as u64).is_power_of_two() => {
                self.asm.lsl_imm(w64, d, x, k.trailing_zeros() as u8);
            }
            _ if k > 2 && ((k - 1) as u64).is_power_of_two() => {
                let s = (k - 1).trailing_zeros() as u8;
                self.asm.alu_shifted(ADD_SH, w64, d, x, x, Shift::Lsl, s);
            }
            _ if k > 2 && (k as u64 + 1).is_power_of_two() => {
                let s = (k as u64 + 1).trailing_zeros() as u8;
                self.asm.lsl_imm(w64, SCRATCH1, x, s);
                self.asm.sub_reg(w64, d, SCRATCH1, x);
            }
            // -(2^s): `neg d, x, lsl #s`.
            _ if k < 0 && k.unsigned_abs().is_power_of_two() => {
                let s = k.unsigned_abs().trailing_zeros() as u8;
                self.asm.alu_shifted(SUB_SH, w64, d, XZR, x, Shift::Lsl, s);
            }
            // (2^s + 1) << t, as 40 is: `add d, x, x, lsl #s; lsl d, d, #t`.
            _ if k > 0 && {
                let m = k >> k.trailing_zeros();
                m > 2 && ((m - 1) as u64).is_power_of_two()
            } =>
            {
                let t = k.trailing_zeros() as u8;
                let s = ((k >> t) - 1).trailing_zeros() as u8;
                self.asm.alu_shifted(ADD_SH, w64, d, x, x, Shift::Lsl, s);
                self.asm.lsl_imm(w64, d, d, t);
            }
            _ => {
                self.asm.mov_imm64(SCRATCH1, k as u64);
                self.asm.mul(w64, d, x, SCRATCH1);
            }
        }
    }

    /// Division (or remainder, `is_rem`) of `a` by the constant `k` into `d`
    /// without a divide instruction, if `k` is not one it must trap on (0,
    /// or -1 for a signed quotient). Gives whether it did.
    fn divide_by_const(
        &mut self,
        w64: bool,
        signed: bool,
        is_rem: bool,
        d: Gpr,
        a: Value,
        k: i64,
    ) -> bool {
        let bits: u32 = if w64 { 64 } else { 32 };
        let k = if w64 { k } else { k as i32 as i64 };
        let unit = if signed {
            k == 1 || (k == -1 && is_rem)
        } else {
            (if w64 { k as u64 } else { k as u32 as u64 }) == 1
        };
        if unit {
            let x = self.load_gpr(a, SCRATCH0);
            if is_rem {
                self.asm.mov_reg(w64, d, XZR);
            } else {
                self.asm.mov_reg(w64, d, x);
            }
            return true;
        }
        let x = self.load_gpr(a, SCRATCH0);
        let q = if is_rem { SCRATCH1 } else { d };
        if signed {
            let Some(how) = divide::signed(k, bits) else {
                return false;
            };
            match how {
                divide::Signed::Pow2 { k: s, neg } => {
                    // (x + (x < 0 ? 2^s - 1 : 0)) >> s, rounding toward zero.
                    let s = s as u8;
                    let b = bits as u8;
                    self.asm.asr_imm(w64, SCRATCH2, x, b - 1);
                    self.asm
                        .alu_shifted(ADD_SH, w64, SCRATCH2, x, SCRATCH2, Shift::Lsr, b - s);
                    if is_rem {
                        // x - (t & -2^s)
                        let mask = if w64 {
                            (1i64 << s).wrapping_neg() as u64
                        } else {
                            (1i64 << s).wrapping_neg() as u32 as u64
                        };
                        let imm = encode_logical_imm(w64, mask).expect("mask");
                        self.asm.logical_imm(AND_IMM, w64, SCRATCH2, SCRATCH2, imm);
                        self.asm.sub_reg(w64, d, x, SCRATCH2);
                        return true;
                    }
                    if neg {
                        self.asm
                            .alu_shifted(SUB_SH, w64, q, XZR, SCRATCH2, Shift::Asr, s);
                    } else {
                        self.asm.asr_imm(w64, q, SCRATCH2, s);
                    }
                }
                divide::Signed::Magic {
                    magic,
                    shift,
                    add,
                    neg,
                } => {
                    let mut shift = shift;
                    if w64 {
                        self.const_into(SCRATCH2, magic as u64);
                        self.asm.smulh(SCRATCH2, x, SCRATCH2);
                    } else {
                        // The high half of the 64-bit product, shifted too if
                        // nothing comes between.
                        self.asm.mov_imm32(SCRATCH2, magic as u32);
                        self.asm.smull(SCRATCH2, x, SCRATCH2);
                        let n = if add { 0 } else { std::mem::take(&mut shift) };
                        self.asm.asr_imm(true, SCRATCH2, SCRATCH2, 32 + n as u8);
                    }
                    if add {
                        if neg {
                            self.asm.sub_reg(w64, SCRATCH2, SCRATCH2, x);
                        } else {
                            self.asm.add_reg(w64, SCRATCH2, SCRATCH2, x);
                        }
                    }
                    if shift > 0 {
                        self.asm.asr_imm(w64, SCRATCH2, SCRATCH2, shift as u8);
                    }
                    // Plus one if negative.
                    let b = bits as u8;
                    self.asm
                        .alu_shifted(ADD_SH, w64, q, SCRATCH2, SCRATCH2, Shift::Lsr, b - 1);
                }
            }
        } else {
            let du = if w64 { k as u64 } else { k as u32 as u64 };
            let Some(how) = divide::unsigned(du, bits) else {
                return false;
            };
            match how {
                divide::Unsigned::Pow2 { k: s } => {
                    if is_rem {
                        let imm = encode_logical_imm(w64, du - 1).expect("mask");
                        self.asm.logical_imm(AND_IMM, w64, d, x, imm);
                        return true;
                    }
                    self.asm.lsr_imm(w64, q, x, s as u8);
                }
                divide::Unsigned::Magic { magic, shift, add } => {
                    if w64 {
                        self.const_into(SCRATCH2, magic);
                        self.asm.umulh(SCRATCH2, x, SCRATCH2);
                    } else {
                        self.asm.mov_imm32(SCRATCH2, magic as u32);
                        self.asm.umull(SCRATCH2, x, SCRATCH2);
                        let n = if add { 0 } else { shift as u8 };
                        self.asm
                            .lsr_imm(true, if add { SCRATCH2 } else { q }, SCRATCH2, 32 + n);
                    }
                    if add {
                        // ((x - q) >> 1) + q
                        self.asm.sub_reg(w64, SCRATCH1, x, SCRATCH2);
                        self.asm.alu_shifted(
                            ADD_SH,
                            w64,
                            SCRATCH2,
                            SCRATCH2,
                            SCRATCH1,
                            Shift::Lsr,
                            1,
                        );
                    }
                    if w64 || add {
                        self.asm.lsr_imm(w64, q, SCRATCH2, shift as u8);
                    }
                }
            }
        }
        if is_rem {
            // x - q * k
            self.asm.mov_imm64(SCRATCH2, k as u64);
            self.asm.msub(w64, d, q, SCRATCH2, x);
        }
        true
    }

    fn emit_unary(&mut self, func: &Function, op: UnaryOp, res: Value, x: Value) {
        let ty = func.value_type(res);
        if op.is_float() {
            let fx = self.load_fpr(x, FSCRATCH0);
            let d = self.dst_fpr(res);
            match op {
                UnaryOp::Fneg => self.asm.fneg(d, fx),
                UnaryOp::Fabs => self.asm.fabs(d, fx),
                UnaryOp::Sqrt => self.asm.fsqrt(d, fx),
                UnaryOp::Trunc => self.asm.frintz(d, fx),
                UnaryOp::Nearest => self.asm.frintn(d, fx),
                UnaryOp::Floor => self.asm.frintm(d, fx),
                UnaryOp::Ceil => self.asm.frintp(d, fx),
                _ => unreachable!(),
            }
            self.finish_fpr(res, d);
        } else {
            let w64 = ty == Type::I64;
            let rx = self.load_gpr(x, SCRATCH0);
            let d = self.dst_gpr(res);
            match op {
                UnaryOp::Ineg => self.asm.neg(w64, d, rx),
                UnaryOp::Bnot => self.asm.mvn(w64, d, rx),
                _ => unreachable!(),
            }
            self.finish_gpr(res, d);
        }
    }

    /// An overflow check: the result into `val`, and the flag into `flag`,
    /// or only into the flags when `fused` (for the `brif` after it).
    #[allow(clippy::too_many_arguments)]
    fn emit_overflow(
        &mut self,
        func: &Function,
        op: OverflowOp,
        val: Value,
        flag: Value,
        a: Value,
        b: Value,
        fused: bool,
    ) {
        let w64 = func.value_type(val) == Type::I64;
        // A result in a register is computed there; flags survive the
        // move or store of one that is not.
        let d = if self.uses[val.index()] == 0 {
            SCRATCH2
        } else {
            (self.gpr_of(val))
                .or_else(|| self.take_spare())
                .unwrap_or(SCRATCH2)
        };
        let cc = match op {
            OverflowOp::Sadd | OverflowOp::Ssub => {
                let (a, b) = if op == OverflowOp::Sadd
                    && self.konst[a.index()].is_some()
                    && self.konst[b.index()].is_none()
                {
                    (b, a)
                } else {
                    (a, b)
                };
                let ra = self.load_gpr(a, SCRATCH0);
                // `x + k` overflows when `x - (-k)` does.
                // (Not for `i64::MIN`, which has no negation.)
                let k = self.konst[b.index()].and_then(|k| {
                    if op == OverflowOp::Ssub {
                        if w64 {
                            k.checked_neg()
                        } else {
                            (k as i32).checked_neg().map(i64::from)
                        }
                    } else {
                        Some(k)
                    }
                });
                if let Some((imm, sh)) = k.and_then(|k| arith_imm(k as u64)) {
                    self.asm.adds_imm(w64, d, ra, imm, sh);
                } else if let Some((imm, sh)) = k
                    .filter(|&k| k < 0)
                    .and_then(|k| arith_imm(k.unsigned_abs()))
                {
                    self.asm.subs_imm(w64, d, ra, imm, sh);
                } else {
                    let rb = self.src_gpr(b, SCRATCH1);
                    if op == OverflowOp::Sadd {
                        self.asm.adds_reg(w64, d, ra, rb);
                    } else {
                        self.asm.subs_reg(w64, d, ra, rb);
                    }
                }
                Cond::VS
            }
            OverflowOp::Smul => {
                let ra = self.load_gpr(a, SCRATCH0);
                let rb = self.load_gpr(b, SCRATCH1);
                if !w64 {
                    self.asm.smull(d, ra, rb);
                    self.asm.cmp_extended_sxtw(d, d);
                } else {
                    // The low half first, as more waits for it, and the high
                    // one keeps the multiplier busy for longer: where it is to
                    // go, unless that is the register of an operand.
                    let low = if d == ra || d == rb { SCRATCH2 } else { d };
                    let high = if low == SCRATCH2 { SCRATCH1 } else { SCRATCH2 };
                    self.asm.mul(true, low, ra, rb);
                    self.asm.smulh(high, ra, rb);
                    self.asm.cmp_shifted(true, high, low, Shift::Asr, 63);
                    if low != d {
                        self.asm.mov_reg(true, d, low);
                    }
                }
                Cond::NE
            }
        };
        if self.uses[val.index()] > 0 && self.gpr_of(val).is_none() {
            self.store_gpr(val, d);
        }
        if fused {
            self.flags = Some(Flags::Cond(flag, cc));
        } else if self.uses[flag.index()] > 0 {
            let f = self.dst_gpr(flag);
            self.asm.cset(false, f, cc);
            self.finish_gpr(flag, f);
            self.flags = Some(Flags::Cond(flag, cc));
        }
    }

    fn emit_convert(&mut self, func: &Function, op: ConvertOp, res: Value, x: Value) {
        let from = func.value_type(x);
        let to = func.value_type(res);
        match op {
            ConvertOp::Uextend => {
                let rx = self.load_gpr(x, SCRATCH0);
                let d = self.dst_gpr(res);
                match from {
                    _ if self.is_bool[x.index()] => self.asm.mov_reg(true, d, rx),
                    Type::I8 => self.asm.uxtb(d, rx),
                    Type::I16 => self.asm.uxth(d, rx),
                    Type::I32 => self.asm.mov_reg(false, d, rx), // 32-bit mov zero-extends to 64
                    _ => unreachable!(),
                }
                self.finish_gpr(res, d);
            }
            ConvertOp::Sextend => {
                let rx = self.load_gpr(x, SCRATCH0);
                let d = self.dst_gpr(res);
                let w64 = to == Type::I64;
                match from {
                    Type::I8 => self.asm.sxtb(w64, d, rx),
                    Type::I16 => self.asm.sxth(w64, d, rx),
                    Type::I32 => self.asm.sxtw(d, rx),
                    _ => unreachable!(),
                }
                self.finish_gpr(res, d);
            }
            ConvertOp::Ireduce => {
                let rx = self.load_gpr(x, SCRATCH0);
                let d = self.dst_gpr(res);
                // (The upper bits of a narrower integer mean nothing.)
                self.asm.mov_reg(true, d, rx);
                self.finish_gpr(res, d);
            }
            ConvertOp::FcvtFromSint => {
                let rx = self.load_gpr(x, SCRATCH0);
                let rx = self.extend_narrow(from, true, rx, SCRATCH0);
                let d = self.dst_fpr(res);
                self.asm.scvtf(from == Type::I64, d, rx);
                self.finish_fpr(res, d);
            }
            ConvertOp::FcvtToSint => {
                let fx = self.load_fpr(x, FSCRATCH0);
                let d = self.dst_gpr(res);
                let w64 = to == Type::I64;
                self.asm.fcvtzs(w64, d, fx);
                if matches!(to, Type::I32 | Type::I64) {
                    // Match `ir.rs` (x86's `cvttsd2si`): NaN and values `>= 2^(bits-1)`
                    // yield `MIN`, whereas `fcvtzs` yields `0` or `MAX`.
                    // `fcmp fx, 2^(bits-1)` sets `MI` iff `fx < 2^(bits-1)` (ordered).
                    let limit_top = if w64 { 0x43e0 } else { 0x41e0 };
                    self.asm.movz(true, SCRATCH1, limit_top, 3);
                    self.asm.fmov_from_gpr(FSCRATCH1, SCRATCH1);
                    self.asm.fcmp(fx, FSCRATCH1);
                    if w64 {
                        self.asm.movz(true, SCRATCH1, 0x8000, 3);
                    } else {
                        self.asm.movz(false, SCRATCH1, 0x8000, 1);
                    }
                    self.asm.csel(w64, d, d, SCRATCH1, Cond::MI);
                }
                self.finish_gpr(res, d);
            }
            ConvertOp::Bitcast => {
                if to == Type::F64 {
                    let rx = self.load_gpr(x, SCRATCH0);
                    let d = self.dst_fpr(res);
                    self.asm.fmov_from_gpr(d, rx);
                    self.finish_fpr(res, d);
                } else {
                    let fx = self.load_fpr(x, FSCRATCH0);
                    let d = self.dst_gpr(res);
                    self.asm.fmov_to_gpr(d, fx);
                    self.finish_gpr(res, d);
                }
            }
        }
    }

    fn emit_atomic_rmw(
        &mut self,
        op: AtomicRmwOp,
        sz: Size,
        w64: bool,
        res: Value,
        addr: Gpr,
        val: Gpr,
    ) {
        // The loop needs five registers: the address and the operand, and three
        // that it writes, which are the scratch registers. (`stlxr` must not
        // write its status over the address or what it stores.) An address or
        // operand in one of those, as it was in the frame, goes to `x0` or
        // `x1`, which are saved around the loop.
        let scratch = |r: Gpr| r == SCRATCH0 || r == SCRATCH1 || r == SCRATCH2;
        let need_spill_pair = scratch(addr) || scratch(val);
        if need_spill_pair {
            self.asm.stp_pre(X0, X1, SP, -16);
            // One of the two may be in `x0` or `x1` itself: a value in the
            // frame that the register keeps still (`kept`). The other one is
            // in a scratch register then, so one order is always right.
            if val == X0 {
                self.asm.mov_reg(true, X1, val);
                self.asm.mov_reg(true, X0, addr);
            } else {
                self.asm.mov_reg(true, X0, addr);
                self.asm.mov_reg(true, X1, val);
            }
        }
        let (r_addr, r_val) = if need_spill_pair {
            (X0, X1)
        } else {
            (addr, val)
        };
        let r_old = SCRATCH0;
        let r_new = SCRATCH1;
        let r_st = SCRATCH2;

        let loop_lbl = self.asm.new_label();
        self.asm.bind(loop_lbl);
        self.asm.ldaxr(sz, r_old, r_addr);
        match op {
            AtomicRmwOp::Add => self.asm.add_reg(w64, r_new, r_old, r_val),
            AtomicRmwOp::Sub => self.asm.sub_reg(w64, r_new, r_old, r_val),
            AtomicRmwOp::And => self.asm.and_reg(w64, r_new, r_old, r_val),
            AtomicRmwOp::Or => self.asm.orr_reg(w64, r_new, r_old, r_val),
            AtomicRmwOp::Xor => self.asm.eor_reg(w64, r_new, r_old, r_val),
            AtomicRmwOp::Xchg => self.asm.mov_reg(w64, r_new, r_val),
        }
        self.asm.stlxr(sz, r_st, r_new, r_addr);
        self.asm.cbnz(false, r_st, loop_lbl);

        if need_spill_pair {
            self.asm.ldp_post(X0, X1, SP, 16);
        }
        self.store_gpr(res, r_old);
    }

    fn emit_atomic_cas(
        &mut self,
        ty: Type,
        res: Value,
        addr: Value,
        expected: Value,
        desired: Value,
    ) {
        let sz = type_size(ty);
        let w64 = ty == Type::I64;
        self.kept_regs &= !ARG_MASK;
        // Save X0, X1, X2, X3? Only X0, X1, X2 (2 pairs = 32 bytes, 16-byte aligned)
        // so `addr`, `expected`, `desired` can never alias `old`/`status`.
        self.asm.stp_pre(X0, X1, SP, -32);
        self.asm.stp_off(X2, X3, SP, 16);
        self.pushed = 32;
        self.load_gpr_into(addr, X0);
        self.load_gpr_into(expected, X1);
        self.load_gpr_into(desired, X2);
        self.pushed = 0;
        match ty {
            Type::I8 => self.asm.uxtb(X1, X1),
            Type::I16 => self.asm.uxth(X1, X1),
            _ => {}
        }

        let loop_lbl = self.asm.new_label();
        let done_lbl = self.asm.new_label();
        self.asm.bind(loop_lbl);
        self.asm.ldaxr(sz, SCRATCH0, X0);
        self.asm.cmp_reg(w64, SCRATCH0, X1);
        self.asm.b_cond(Cond::NE, done_lbl);
        self.asm.stlxr(sz, SCRATCH1, X2, X0);
        self.asm.cbnz(false, SCRATCH1, loop_lbl);
        self.asm.bind(done_lbl);

        self.asm.ldp_off(X2, X3, SP, 16);
        self.asm.ldp_post(X0, X1, SP, 32);
        self.store_gpr(res, SCRATCH0);
    }

    // =========================================================================
    // Calls & edges
    // =========================================================================

    /// The register to call `callee` through: its own, or `x8`. Setting up
    /// the arguments writes only the argument registers, which hold no value
    /// live after the call (`args_ok`), so a callee in one moves to `x8`.
    /// So does one in a register that `conv` passes an argument in.
    fn call_target(&mut self, callee: Value, conv: CallConv) -> Gpr {
        if let Some(r) = self.gpr_of(callee)
            && self.konst[callee.index()].is_none()
            && !INT_ARGS.contains(&r)
            && !(conv == CallConv::Pinned && PINS.contains(&r))
        {
            return r;
        }
        self.load_gpr_into(callee, SCRATCH2);
        SCRATCH2
    }

    /// Moves `args` into the argument registers. A value in an argument
    /// register is used last by the call (`args_ok`); when there are such,
    /// the moves are made as one parallel move: those into a register no
    /// pending move reads first, a cycle through `x17` or `d17`. So are the
    /// moves into `PINS` with `CallConv::Pinned`, but for this function's own
    /// second pinned parameter plus a constant, which is added last.
    fn emit_call_args(&mut self, func: &Function, args: ValueList, sig: &Signature) {
        let conv = sig.call_conv;
        self.kept_regs &= !ARG_MASK;
        let step = match conv {
            CallConv::Pinned => func.pinned_step(args),
            _ => None,
        };
        self.lost = (func.pins_lost(conv, args), step.unwrap_or(0));
        let args = func.list(args);
        let pins = pins_of(conv);
        let in_args = pins > 0
            || args.iter().any(|&v| {
                self.gpr_of(v).is_some_and(|r| INT_ARGS.contains(&r))
                    || self.fpr_of(v).is_some_and(|r| FLOAT_ARGS.contains(&r))
            });
        let mut gi = 0usize;
        let mut fi = 0usize;
        if !in_args {
            for (&v, &t) in args.iter().zip(&sig.params) {
                if t.is_int() {
                    self.load_gpr_into(v, INT_ARGS[gi]);
                    gi += 1;
                } else {
                    self.load_fpr_into(v, FLOAT_ARGS[fi]);
                    fi += 1;
                }
            }
            return;
        }
        // Pending moves: destination register number, whether a float, the
        // value, and its register now if one (`x17`/`d17` once a cycle is
        // broken), else `NO_REG`.
        // At most 8 integer and 8 float arguments, and the pinned.
        let mut buf = [(0u8, false, Value::from_index(0), 0u8); 16 + PINS.len()];
        let mut n = 0;
        for (k, (&v, &t)) in args.iter().zip(&sig.params).enumerate() {
            if k < pins && k == 1 && step.is_some() {
                continue;
            }
            let (dst, float) = if k < pins {
                (PINS[k].0, false)
            } else if t.is_int() {
                gi += 1;
                (INT_ARGS[gi - 1].0, false)
            } else {
                fi += 1;
                (FLOAT_ARGS[fi - 1].0, true)
            };
            let at = if float {
                self.fpr_of(v).map_or(NO_REG, |r| r.0)
            } else if self.konst[v.index()].is_some() {
                NO_REG
            } else {
                self.gpr_of(v).map_or(NO_REG, |r| r.0)
            };
            if at != dst {
                buf[n] = (dst, float, v, at);
                n += 1;
            }
        }
        while n > 0 {
            let moves = &buf[..n];
            let ready = (0..n).find(|&i| {
                let (d, f, ..) = moves[i];
                !moves
                    .iter()
                    .enumerate()
                    .any(|(j, m)| j != i && m.1 == f && m.3 == d)
            });
            match ready {
                Some(i) => {
                    let (d, f, v, at) = buf[i];
                    n -= 1;
                    buf[i] = buf[n];
                    if f {
                        if at == NO_REG {
                            self.load_fpr_into(v, Fpr(d));
                        } else {
                            self.asm.fmov_reg(Fpr(d), Fpr(at));
                        }
                    } else if at == NO_REG {
                        self.load_gpr_into(v, Gpr(d));
                    } else {
                        self.asm.mov_reg(true, Gpr(d), Gpr(at));
                    }
                }
                None => {
                    // Every destination is read by another move: a cycle.
                    let (d, f, ..) = buf[0];
                    let tmp = if f {
                        self.asm.fmov_reg(FSCRATCH1, Fpr(d));
                        FSCRATCH1.0
                    } else {
                        self.asm.mov_reg(true, SCRATCH1, Gpr(d));
                        SCRATCH1.0
                    };
                    for m in buf[..n].iter_mut() {
                        if m.1 == f && m.3 == d {
                            m.3 = tmp;
                        }
                    }
                }
            }
        }
        if self.lost.1 != 0 {
            let step = i64::from(self.lost.1);
            self.asm.add_offset(PINS[1], PINS[1], step, SCRATCH0);
        }
    }

    /// Calls function `id`.
    fn emit_call_direct(&mut self, id: FuncId) {
        if self.near.get(id.index()).copied().unwrap_or(false) {
            self.relocs.push(Reloc {
                offset: self.asm.pos(),
                func: id,
                near: true,
            });
            self.asm.bl();
            return;
        }
        self.emit_address(id);
        self.asm.blr(X16);
    }

    /// Puts the address of function `id` in `x16`: 0 for a link that stands for
    /// none.
    fn emit_address(&mut self, id: FuncId) {
        let offset = self.asm.pos();
        self.relocs.push(Reloc {
            offset,
            func: id,
            near: false,
        });
        // `ldr x16, lit` of the address `patch_call` writes, then
        // `ldapr`/`ldar x16, [x16]` (through a function's cell) or `nop`.
        self.asm.ldr_lit(X16.0, false, 0, false);
        if self.rcpc {
            self.asm.ldapr(Size::S64, X16, X16);
        } else {
            self.asm.ldar(Size::S64, X16, X16);
        }
    }

    /// `sub sp, sp, #frame`.
    fn make_frame(&mut self, frame: i32) {
        if cfg!(windows) && frame >= 4096 {
            self.probe_stack(frame as u32);
        } else if frame > 0 {
            self.asm.add_offset(SP, SP, -i64::from(frame), SCRATCH0);
        }
    }

    /// `sub sp, sp, #frame` on Windows, which maps a thread's stack a page
    /// at a time as the page below the lowest one touched is reached: the
    /// frame is made a page at a time, each page touched as it comes.
    fn probe_stack(&mut self, frame: u32) {
        let (pages, rest) = (frame / 4096, frame % 4096);
        if pages <= 8 {
            for _ in 0..pages {
                self.asm.sub_imm(true, SP, SP, 1, true);
                self.asm.str_off(Size::S64, XZR, SP, 0, SCRATCH0);
            }
        } else {
            self.asm.mov_imm64(SCRATCH0, u64::from(pages));
            self.asm.sub_imm(true, SP, SP, 1, true);
            self.asm.str_off(Size::S64, XZR, SP, 0, SCRATCH1);
            self.asm.sub_imm(true, SCRATCH0, SCRATCH0, 1, false);
            self.asm.cbnz_rel(true, SCRATCH0, -3);
        }
        if rest > 0 {
            self.asm.sub_imm(true, SP, SP, rest, false);
            self.asm.str_off(Size::S64, XZR, SP, 0, SCRATCH0);
        }
    }

    /// Of what the registers keep, a call leaves what is in the callee-saved
    /// ones if it is of a C function.
    fn kept_after_call(&mut self, is_internal: bool) {
        self.kept_regs &= if is_internal { 0 } else { !((1 << X19.0) - 1) };
    }

    /// Notes the internal call just made, which returns here.
    fn note_internal_call(&mut self) {
        let &(_, loc) = self.starts.last().expect("the call's own");
        self.internal_calls.push((self.asm.pos(), loc));
    }

    /// After a call that clobbers the callee-saved registers: the pinned
    /// parameters it lost and the variables in registers come back.
    fn after_internal_call(&mut self, live: u16) {
        let (lost, step) = self.lost;
        if !self.no_fp {
            // It may have come back with another: a landing pad in it does.
            self.asm.add_offset(FP, SP, i64::from(self.frame), SCRATCH0);
        }
        if step != 0 {
            let back = -i64::from(step);
            self.asm.add_offset(PINS[1], PINS[1], back, SCRATCH0);
        }
        // Not yet read back if they may not be needed (`emit_inst`).
        self.pins_stale = match self.pinned_kept {
            true => [false; 2],
            false => lost,
        };
        if self.pinned_kept {
            self.load_pins(lost);
        }
        self.sync_vars(false, live);
    }

    /// Reads back the pinned parameters that a call lost (`pins_stale`)
    /// before `inst` if it reads one, or is a call or leads to another block:
    /// so not if the function returns without them.
    fn restore_pins(&mut self, func: &Function, inst: Inst) {
        let mut needed = matches!(
            func.inst(inst),
            InstData::Jump { .. } | InstData::Brif { .. } | InstData::BrTable { .. }
        ) || call_of(func, inst).is_some();
        let pinned = self.pinned;
        for_each_operand(func, inst, |v| needed |= pinned.contains(&Some(v)));
        self.fold[inst.index()].for_each(|v| needed |= pinned.contains(&Some(v)));
        if needed {
            let lost = std::mem::take(&mut self.pins_stale);
            self.load_pins(lost);
        }
    }

    /// Reads back those of the pinned parameters in `which` from their slots.
    fn load_pins(&mut self, which: [bool; 2]) {
        for (k, r) in PINS.into_iter().enumerate() {
            if which[k] && self.pinned[k].is_some() {
                let (base, off) = self.frame_at(self.pinned_disp[k]);
                self.asm.ldr_off(Size::S64, false, r, base, off, SCRATCH0);
            }
        }
    }

    /// The variables in registers a try_call must store before it: those
    /// live into its landing pad, and those live into its normal successor
    /// if the call clobbers their registers.
    fn try_keep(&self, func: &Function, dests: TryDests, is_internal: bool) -> u16 {
        if self.var_slots.is_empty() {
            return 0;
        }
        let d = func.try_dests(dests);
        let pad = self.var_live_in[d.pad.block.index()];
        let normal = self.var_live_in[d.normal.block.index()];
        if is_internal { pad | normal } else { pad }
    }

    fn store_call_result(&mut self, func: &Function, res: &[Value]) {
        if let Some(&v) = res.first() {
            if func.value_type(v).is_int() {
                self.store_gpr(v, X0);
            } else {
                self.store_fpr(v, D0);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_after_try_call(
        &mut self,
        func: &Function,
        dests: TryDests,
        ret_addr: u32,
        has_ret: bool,
        ret_ty: Option<Type>,
        is_internal: bool,
        next_block: Option<Block>,
    ) {
        let d = func.try_dests(dests);
        let normal_block = d.normal.block;
        let normal_args = d.normal.args;

        // Normal return path.
        if is_internal {
            let live = self
                .var_live_in
                .get(normal_block.index())
                .copied()
                .unwrap_or(0);
            self.after_internal_call(live);
            let lost = std::mem::take(&mut self.pins_stale);
            self.load_pins(lost);
        }
        let normal_params = func.block_params(normal_block);
        let extra = func.list(normal_args);
        if has_ret && !extra.is_empty() {
            let (base, off) = self.frame_at(self.ret_disp);
            // Save return value to `ret_disp` while parallel-moving extra args.
            if ret_ty.unwrap().is_int() {
                self.asm.str_off(Size::S64, X0, base, off, SCRATCH0);
            } else {
                self.asm.fstr_off(D0, base, off, SCRATCH0);
            }
            self.emit_parallel_move(func, extra, &normal_params[1..]);
            let rparam = normal_params[0];
            if ret_ty.unwrap().is_int() {
                self.asm
                    .ldr_off(Size::S64, false, SCRATCH0, base, off, SCRATCH0);
                self.store_gpr(rparam, SCRATCH0);
            } else {
                self.asm.fldr_off(FSCRATCH0, base, off, SCRATCH0);
                self.store_fpr(rparam, FSCRATCH0);
            }
        } else if has_ret {
            let rparam = normal_params[0];
            if ret_ty.unwrap().is_int() {
                self.store_gpr(rparam, X0);
            } else {
                self.store_fpr(rparam, D0);
            }
        } else if !extra.is_empty() {
            self.emit_parallel_move(func, extra, normal_params);
        }

        if next_block != Some(self.goto_block[normal_block.index()]) {
            self.asm.b(self.goto[normal_block.index()]);
        }
        // The pad's block may be laid out next, but it is reached from the
        // unwinder, which overwrites every register.
        if next_block != Some(normal_block) {
            self.kept_regs = 0;
        }
        // The pad's code comes after the function's (`emit_pads`).
        self.landing_pads.push((ret_addr, 0));
        let &(_, loc) = self.starts.last().expect("the call's own");
        self.pads.push((dests, loc));
    }

    /// The landing pads: the unwinder jumps to one with FP restored, SP
    /// unknown, and all other registers clobbered.
    fn emit_pads(&mut self, func: &Function) {
        for k in 0..self.pads.len() {
            self.kept_regs = 0;
            let (dests, loc) = self.pads[k];
            let pad = func.try_dests(dests).pad;
            let at = self.asm.pos();
            self.starts.push((at, loc));
            self.landing_pads[k].1 = at;
            if self.frame > 0 {
                self.asm.add_offset(SP, FP, -(self.frame as i64), SCRATCH0);
            } else {
                self.asm.mov_sp(SP, FP);
            }
            if self.pinned_saved {
                self.load_pins([true; 2]);
            }
            let live = (self.var_live_in.get(pad.block.index()).copied()).unwrap_or(0);
            self.sync_vars(false, live);
            self.emit_edge(func, pad.block, pad.args, None);
        }
        self.pads.clear();
    }

    /// Whether every argument of an edge to `target` is already in its
    /// parameter's place.
    fn no_moves(&self, func: &Function, target: Block, args: ValueList) -> bool {
        let params = func.block_params(target);
        func.list(args)
            .iter()
            .zip(params)
            .all(|(&a, &p)| a == p || self.same_place(func, a, p))
    }

    fn emit_edge(
        &mut self,
        func: &Function,
        target: Block,
        args: ValueList,
        next_block: Option<Block>,
    ) {
        let a = func.list(args);
        if !a.is_empty() {
            let params = func.block_params(target);
            self.emit_parallel_move(func, a, params);
        }
        if next_block != Some(self.goto_block[target.index()]) {
            self.asm.b(self.goto[target.index()]);
        }
    }

    /// Moves `args` into `params`, all at once. Moves whose destination no
    /// other move still reads go first; a cycle is broken by keeping what
    /// one destination holds in `x8` or `d17` for the moves that read it.
    fn emit_parallel_move(&mut self, func: &Function, args: &[Value], params: &[Value]) {
        self.pm_src.clear();
        self.pm_dst.clear();
        self.pm_tmp.clear();
        for (&a, &p) in args.iter().zip(params) {
            if a == p || self.same_place(func, a, p) {
                continue;
            }
            self.pm_src.push(a);
            self.pm_dst.push(p);
            self.pm_tmp.push(false);
            let r = self.reg[p.index()];
            if r != NO_REG {
                self.kept_regs &= !(1 << r);
            }
        }
        while !self.pm_dst.is_empty() {
            self.kept_busy = 0;
            let n = self.pm_dst.len();
            let ready = (0..n).find(|&i| {
                let d = self.pm_dst[i];
                !(0..n)
                    .any(|j| j != i && !self.pm_tmp[j] && self.same_place(func, self.pm_src[j], d))
            });
            match ready {
                Some(i) => {
                    let (s, d, tmp) = (self.pm_src[i], self.pm_dst[i], self.pm_tmp[i]);
                    if func.value_type(d).is_int() {
                        match self.gpr_of(d) {
                            _ if tmp => self.store_gpr(d, SCRATCH2),
                            Some(g) => {
                                self.load_gpr_into(s, g);
                                self.kept_regs &= !(1 << g.0);
                            }
                            None => {
                                let r = self.src_gpr(s, SCRATCH0);
                                self.store_gpr(d, r);
                            }
                        }
                    } else {
                        match self.fpr_of(d) {
                            _ if tmp => self.store_fpr(d, FSCRATCH1),
                            Some(g) => self.load_fpr_into(s, g),
                            None => {
                                let f = self.load_fpr(s, FSCRATCH0);
                                self.store_fpr(d, f);
                            }
                        }
                    }
                    self.pm_src.swap_remove(i);
                    self.pm_dst.swap_remove(i);
                    self.pm_tmp.swap_remove(i);
                }
                None => {
                    // Every destination is read by another move: a cycle.
                    let d = self.pm_dst[0];
                    if func.value_type(d).is_int() {
                        let r = self.load_gpr(d, SCRATCH0);
                        self.asm.mov_reg(true, SCRATCH2, r);
                    } else {
                        let f = self.load_fpr(d, FSCRATCH0);
                        self.asm.fmov_reg(FSCRATCH1, f);
                    }
                    for j in 0..n {
                        if !self.pm_tmp[j] && self.same_place(func, self.pm_src[j], d) {
                            self.pm_tmp[j] = true;
                        }
                    }
                }
            }
        }
    }

    fn same_place(&self, func: &Function, a: Value, b: Value) -> bool {
        if self.konst[a.index()].is_some() || self.konst[b.index()].is_some() {
            return false;
        }
        if func.value_type(a).is_int() != func.value_type(b).is_int() {
            return false;
        }
        if func.value_type(a).is_int() {
            match (self.gpr_of(a), self.gpr_of(b)) {
                (Some(ra), Some(rb)) => ra == rb,
                (None, None) => self.disp[a.index()] == self.disp[b.index()],
                _ => false,
            }
        } else {
            match (self.fpr_of(a), self.fpr_of(b)) {
                (Some(fa), Some(fb)) => fa == fb,
                (None, None) => self.disp[a.index()] == self.disp[b.index()],
                _ => false,
            }
        }
    }
}

/// How a branch decides.
#[derive(Clone, Copy)]
enum Test {
    /// On the flags: taken if the condition holds.
    Flags(Cond),
    /// On a register (64-bit if the `bool`): taken if it is zero (`true`)
    /// or not (`false`).
    Zero(Gpr, bool, bool),
    /// On a bit of a register: taken if it is clear (`true`) or set.
    Bit(Gpr, u8, bool),
}

/// The compare of the same operands swapped: `a cc b` is `b swap_cc(cc) a`.
fn swap_cc(cc: IntCC) -> IntCC {
    match cc {
        IntCC::Eq | IntCC::Ne => cc,
        IntCC::Slt => IntCC::Sgt,
        IntCC::Sgt => IntCC::Slt,
        IntCC::Sle => IntCC::Sge,
        IntCC::Sge => IntCC::Sle,
        IntCC::Ult => IntCC::Ugt,
        IntCC::Ugt => IntCC::Ult,
        IntCC::Ule => IntCC::Uge,
        IntCC::Uge => IntCC::Ule,
    }
}

/// The bits of an integer type, as a mask.
fn width_mask(ty: Type) -> u64 {
    match ty {
        Type::I8 => 0xff,
        Type::I16 => 0xffff,
        Type::I32 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

/// Whether the code of `inst` leaves the condition flags as they were, so
/// that a compare before it can still be read after it. Not an instruction
/// that is itself a compare.
fn keeps_flags(inst: &InstData) -> bool {
    match *inst {
        InstData::Iconst { .. }
        | InstData::F64const { .. }
        | InstData::Unary { .. }
        | InstData::Load { .. }
        | InstData::Store { .. }
        | InstData::StackAddr { .. }
        | InstData::StackLoad { .. }
        | InstData::StackStore { .. }
        | InstData::IsLinked { .. }
        | InstData::GetFramePointer
        | InstData::GetStackPointer => true,
        InstData::Convert { op, .. } => op != ConvertOp::FcvtToSint,
        InstData::Binary { op, .. } => !matches!(
            op,
            BinaryOp::Sdiv | BinaryOp::Udiv | BinaryOp::Srem | BinaryOp::Urem
        ),
        _ => false,
    }
}

/// Whether `x op y` is `y op x`.
fn commutes(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Iadd | BinaryOp::Imul | BinaryOp::Band | BinaryOp::Bor | BinaryOp::Bxor
    )
}

/// The constant `k` of type `ty` as a 64-bit integer, zero- or
/// sign-extended from its width.
fn ext(k: i64, ty: Type, signed: bool) -> i64 {
    match (ty, signed) {
        (Type::I8, true) => k as i8 as i64,
        (Type::I8, false) => k as u8 as i64,
        (Type::I16, true) => k as i16 as i64,
        (Type::I16, false) => k as u16 as i64,
        (Type::I32, true) => k as i32 as i64,
        (Type::I32, false) => k as u32 as i64,
        _ => k,
    }
}

/// Whether a call with `sig` has more than 8 integer or 8 float arguments,
/// or more than one result.
/// How many of the first arguments `conv` passes in `PINS`.
fn pins_of(conv: CallConv) -> usize {
    match conv {
        CallConv::Pinned => PINS.len(),
        _ => 0,
    }
}

/// The signature and arguments of `inst`, if it is a call.
fn call_of(f: &Function, inst: Inst) -> Option<(&Signature, ValueList)> {
    match *f.inst(inst) {
        InstData::Call { func, args } | InstData::TryCall { func, args, .. } => {
            Some((&f.func_ref(func).sig, args))
        }
        InstData::CallIndirect { sig, args, .. } | InstData::TryCallIndirect { sig, args, .. } => {
            Some((f.sig_ref(sig), args))
        }
        _ => None,
    }
}

fn win64(f: &Function) -> Error {
    Error::Unsupported(format!(
        "%{}: `CallConv::Win64` is not supported on aarch64",
        f.name
    ))
}

fn unsupported_call(sig: &Signature) -> bool {
    let ints = sig.params.iter().filter(|t| t.is_int()).count();
    ints > INT_ARGS.len()
        || sig.params.len() - ints > FLOAT_ARGS.len()
        || sig.returns.len() > 1
        || sig.call_conv == CallConv::Win64
}

fn type_size(t: Type) -> Size {
    match t {
        Type::I8 => Size::S8,
        Type::I16 => Size::S16,
        Type::I32 => Size::S32,
        Type::I64 | Type::F64 => Size::S64,
    }
}

fn int_cond(cc: IntCC) -> Cond {
    match cc {
        IntCC::Eq => Cond::EQ,
        IntCC::Ne => Cond::NE,
        IntCC::Slt => Cond::LT,
        IntCC::Sge => Cond::GE,
        IntCC::Sgt => Cond::GT,
        IntCC::Sle => Cond::LE,
        IntCC::Ult => Cond::LO,
        IntCC::Uge => Cond::HS,
        IntCC::Ugt => Cond::HI,
        IntCC::Ule => Cond::LS,
    }
}

fn float_cond(cc: FloatCC) -> Cond {
    match cc {
        FloatCC::Eq => Cond::EQ,
        FloatCC::Ne => Cond::NE,
        FloatCC::Lt => Cond::MI,
        FloatCC::Le => Cond::LS,
        FloatCC::Gt => Cond::GT,
        FloatCC::Ge => Cond::GE,
        FloatCC::Ordered => Cond::VC,
        FloatCC::Unordered => Cond::VS,
    }
}

fn is_pure(inst: &InstData) -> bool {
    match *inst {
        InstData::Iconst { .. }
        | InstData::F64const { .. }
        | InstData::Unary { .. }
        | InstData::Overflow { .. }
        | InstData::Icmp { .. }
        | InstData::Fcmp { .. }
        | InstData::Select { .. }
        | InstData::StackAddr { .. }
        | InstData::IsLinked { .. }
        | InstData::GetFramePointer
        | InstData::GetStackPointer => true,
        InstData::Binary { op, .. } => !matches!(
            op,
            BinaryOp::Sdiv | BinaryOp::Udiv | BinaryOp::Srem | BinaryOp::Urem
        ),
        InstData::Convert { op, .. } => op != ConvertOp::FcvtToSint,
        InstData::StackLoad { .. } => true,
        InstData::Load { notrap, .. } => notrap,
        _ => false,
    }
}

fn for_each_target_block(func: &Function, inst: Inst, mut f: impl FnMut(Block)) {
    match *func.inst(inst) {
        InstData::Jump { dest } => f(dest.block),
        InstData::Brif {
            then_dest,
            else_dest,
            ..
        } => {
            f(then_dest.block);
            f(else_dest.block);
        }
        InstData::BrTable { table, .. } => {
            let jt = func.jump_table(table);
            f(jt.default.block);
            for t in &jt.targets {
                f(t.block);
            }
        }
        InstData::TryCall { dests, .. } | InstData::TryCallIndirect { dests, .. } => {
            let d = func.try_dests(dests);
            f(d.normal.block);
            f(d.pad.block);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When a Windows ARM64 stack frame has a trailing partial page
    /// (`frame % 4096 != 0`), `probe_stack` must probe `[sp]` after the final
    /// `sub sp, sp, #rest` so `sp` does not cross into an unprobed guard page.
    #[test]
    fn probe_stack_probes_trailing_partial_page() {
        let mut cg = Codegen::new();
        cg.probe_stack(4096 + 64);
        let mut out = Vec::new();
        cg.asm.finish_into(&mut out).unwrap();
        let last = u32::from_le_bytes(out[out.len() - 4..].try_into().unwrap());
        // `str xzr, [sp]` = 0xf900_03ff
        assert_eq!((4096 + 64, last), (4096 + 64, 0xf900_03ff));
    }

    /// Verifies `AtomicLoad` / `AtomicStore` emission across ARMv8.0 (`ldar`/`stlr`),
    /// ARMv8.3 RCPC (`ldapr`/`stlr`), and ARMv8.4 RCPC2 (`ldapur`/`stlur` folding
    /// signed 9-bit offsets in `-256..=255`).
    #[test]
    fn atomic_rcpc_codegen_modes() {
        use crate::builder::FunctionBuilder;
        let sig = Signature::new(&[Type::I64, Type::I64], &[Type::I64]);
        let mut func = Function::new("atomics", sig);
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let base = b.block_params(entry)[0];
        let val = b.block_params(entry)[1];
        let a0 = b.ins().iadd_imm(base, 0);
        let a16 = b.ins().iadd_imm(base, 16);
        let v0 = b.ins().atomic_load(Type::I64, a0);
        let v16 = b.ins().atomic_load(Type::I64, a16);
        let s_addr = b.ins().iadd_imm(base, -8);
        b.ins().atomic_store(val, s_addr);
        let sum = b.ins().iadd(v0, v16);
        b.ins().return_(&[sum]);
        b.finalize();

        let compile_with = |rcpc: bool, rcpc2: bool| -> Vec<u32> {
            let mut cg = Codegen::new();
            cg.rcpc = rcpc;
            cg.rcpc2 = rcpc2;
            let mut out = CompiledFunction::default();
            cg.compile(&func, &mut out).unwrap();
            out.code
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&c| u32::from_le_bytes(c))
                .collect()
        };

        let is_ldar = |w: u32| (w & 0x3fff_fc00) == 0x08df_fc00;
        let is_ldapr = |w: u32| (w & 0x3fff_fc00) == 0x38bf_c000;
        let is_ldapur = |w: u32| (w & 0x3fe0_0c00) == 0x1940_0000;
        let is_stlr = |w: u32| (w & 0x3fff_fc00) == 0x089f_fc00;
        let is_stlur = |w: u32| (w & 0x3fe0_0c00) == 0x1900_0000;

        // Baseline ARMv8.0: two ldar, one stlr, zero ldapr/ldapur/stlur.
        let v80 = compile_with(false, false);
        assert_eq!(
            (
                v80.iter().filter(|&&w| is_ldar(w)).count(),
                v80.iter().filter(|&&w| is_ldapr(w)).count(),
                v80.iter().filter(|&&w| is_ldapur(w)).count(),
                v80.iter().filter(|&&w| is_stlr(w)).count(),
                v80.iter().filter(|&&w| is_stlur(w)).count(),
            ),
            (2, 0, 0, 1, 0)
        );

        // RCPC only (ARMv8.3): two ldapr, one stlr.
        let v83 = compile_with(true, false);
        assert_eq!(
            (
                v83.iter().filter(|&&w| is_ldar(w)).count(),
                v83.iter().filter(|&&w| is_ldapr(w)).count(),
                v83.iter().filter(|&&w| is_ldapur(w)).count(),
                v83.iter().filter(|&&w| is_stlr(w)).count(),
                v83.iter().filter(|&&w| is_stlur(w)).count(),
            ),
            (0, 2, 0, 1, 0)
        );

        // RCPC2 (ARMv8.4): offset 0 -> ldapr, offset +16 -> ldapur, offset -8 -> stlur!
        let v84 = compile_with(true, true);
        assert_eq!(
            (
                v84.iter().filter(|&&w| is_ldar(w)).count(),
                v84.iter().filter(|&&w| is_ldapr(w)).count(),
                v84.iter().filter(|&&w| is_ldapur(w)).count(),
                v84.iter().filter(|&&w| is_stlr(w)).count(),
                v84.iter().filter(|&&w| is_stlur(w)).count(),
            ),
            (0, 1, 1, 0, 1)
        );
    }

    #[test]
    fn call_cell_load_uses_ldapr_when_rcpc() {
        use crate::FunctionBuilder;

        let mut func = Function::new("call_cell", Signature::new(&[Type::I64], &[Type::I64]));
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        let fref = b.import_function(FuncId(0), Signature::new(&[Type::I64], &[Type::I64]));
        let call = b.ins().call(fref, &[x]);
        let r = b.inst_results(call)[0];
        b.ins().return_(&[r]);
        b.finalize();

        let compile_with = |rcpc: bool| -> CompiledFunction {
            let mut cg = Codegen::new();
            cg.rcpc = rcpc;
            cg.rcpc2 = false;
            let mut out = CompiledFunction::default();
            cg.compile(&func, &mut out).unwrap();
            out
        };

        let v80 = compile_with(false);
        let off80 = v80.relocs[0].offset as usize;
        assert_eq!(
            u32::from_le_bytes(v80.code[off80 + 4..off80 + 8].try_into().unwrap()),
            0xc8df_fe10 // ldar x16, [x16]
        );

        let mut v83 = compile_with(true);
        let off83 = v83.relocs[0].offset as usize;
        assert_eq!(
            u32::from_le_bytes(v83.code[off83 + 4..off83 + 8].try_into().unwrap()),
            0xf8bf_c210 // ldapr x16, [x16]
        );

        patch_call(&mut v83.code, off83, 0x1234_5678, false);
        let expected = if has_rcpc() { 0xf8bf_c210 } else { 0xc8df_fe10 };
        assert_eq!(
            u32::from_le_bytes(v83.code[off83 + 4..off83 + 8].try_into().unwrap()),
            expected
        );

        patch_call(&mut v83.code, off83, 0x1234_5678, true);
        assert_eq!(
            u32::from_le_bytes(v83.code[off83 + 4..off83 + 8].try_into().unwrap()),
            0xd503_201f // nop
        );
    }
}
