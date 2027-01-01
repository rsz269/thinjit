//! x86-64 code generation, System V calling convention.
//!
//! One pass over the blocks in layout order, each instruction loading its
//! operands into fixed scratch registers (`rax`, `rcx`, `rdx`), computing, and
//! moving its result to its place: a register or a slot in the frame. A prepass
//! notes constants, where each value is first and last met, and loops; from
//! that, values get places by linear scan over the function (`place_values`).
//! There is no second pass besides patching jumps. See docs/design.md.
//!
//! Cheap improvements that keep it one pass:
//! - A constant that fits in 32 bits has no slot: each use takes it as an
//!   immediate (`add rax, 31`) or moves it into a register.
//! - Most instructions compute their result in `rax`. The next instruction
//!   takes it from there instead of loading it from its slot again (`rax`,
//!   below). Every result is still stored, so a slot is always current.
//! - A `brif` or `select` right after the comparison it tests uses the flags
//!   the comparison left (`setcc`, `movzx` and the store keep them), not the
//!   bool: `cmp; setcc; …; jcc` instead of reloading the bool and testing it.
//!   So do overflow flags (`jo`), and `icmp eq/ne` of such a bool with 0.
//!   Constants without a slot, which make no code, do not come between.
//! - Integers, block parameters included, live in registers while one is
//!   free: `r10`, `r11`, and `rsi`, `rdi`, `r8`, `r9` where no call or atomic
//!   meets them (`clobbers`), or a callee-saved one for values live across a
//!   call. A pinned parameter (`Function::pin_param`) has `rbx` throughout
//!   (and `CallConv::Pinned`'s second one `r15`),
//!   read back from its slot at landing pads and after internal calls. Floats live in `xmm8` up while no call comes inside their interval
//!   (`xreg`); the others, and values live across a `try_call`, have slots.
//! - Up to three float variables live in `xmm15` down for the whole function,
//!   written to their slots around each call and read back after it
//!   (`var_xreg`).
//! - Values whose intervals do not overlap share slots (`place_values`).
//! - A result used only by the next instruction, which reads it from `rax` or
//!   the flags, is not stored at all (`unread`); nor is one used nowhere.
//! - A `brif` whose else block comes next is one `jcc` to the then block.
//! - A block that only jumps on makes no code: branches to it go where it
//!   jumps (`thread_jumps`).
//! - An `iadd`, `icmp` and the like of two constants is folded: it makes no
//!   code, and its result is a constant too.
//! - Division and remainder by a constant use shifts, or a multiply by a
//!   magic number (`divide`), and no `div`. An `sdiv` and `srem` (or `udiv`
//!   and `urem`) of the same operands, one right after the other, share one.
//! - `x & c` only compared with 0 next is `test`; a bool read only by its
//!   low byte (branches, selects, narrow compares) needs no `movzx`.
//! - A constant is stored as an immediate, and a store's address stays in
//!   `rax` when the value does not need it.
//! - A `br_table` with no entries but the default, or one, is a compare.
//! - Up to three variables (zeroed 8-byte slots used only whole) live in
//!   `r13` to `r15` for the whole function (`choose_var_regs`).
//!
//! Integers narrower than 64 bits are kept in their slot with the upper bits
//! unspecified; the instructions that observe those bits (comparisons, division,
//! right shifts, extensions, conversions) extend first.
//!
//! The frame: `push rbp; mov rbp, rsp; sub rsp, N`, then value slots, stack
//! slots, a scratch area for branch arguments (if a block has many), and the
//! callee-saved registers the function uses. An internal function (`CallConv::is_internal`) keeps no
//! frame pointer in a register: `sub rsp, N`, the frame addressed from `rsp`,
//! and `add rsp, N; ret`. Its frame pointer is where its return address is,
//! and its slots start right under that. A walker of the stack
//! goes by the frames' sizes (`Module::frame_at`). A `SystemV`
//! function that calls an internal one makes its own `rbp` again after it,
//! `lea rbp, [rsp + N]`: an unwinder may have set it on the way.

pub(crate) mod asm;

use crate::Error;
use crate::compiled::{CompiledFunction, LOOP_ALIGN, Reloc, SeenCallees, SrcSpan};
use crate::divide;
use crate::fold::{fold_binary, fold_icmp, stored_const};
use crate::ir::*;
use crate::split::{self, Split};
use crate::verify::for_each_operand;
use asm::*;

/// How installing patches a call: `movabs rax, imm64` then `call [rax]`
/// (`FF 10`). The relocation is at the immediate; installing writes the address
/// of the callee's cell there, or for an external function its address, and
/// then makes the call `call rax` (`FF D0`) by changing the ModRM byte, this
/// many bytes after the immediate's start.
const CALL_MODRM_AFTER_IMM: usize = 9;
const MODRM_CALL_THROUGH_RAX: u8 = 0x10;
const MODRM_CALL_RAX: u8 = 0xd0;

pub(crate) fn patch_call(code: &mut [u8], offset: usize, addr: usize, is_extern: bool) {
    code[offset..offset + 8].copy_from_slice(&(addr as u64).to_le_bytes());
    // (Not for the test of a link, which only reads its cell.)
    if code[offset + 8] == 0xff {
        code[offset + CALL_MODRM_AFTER_IMM] = if is_extern {
            MODRM_CALL_RAX
        } else {
            MODRM_CALL_THROUGH_RAX
        };
    }
}

/// `Codegen::home` of a value not met yet, and of one met in several blocks;
/// `UNSEEN` also marks positions not known yet. Registers for values are
/// `r10` and `r11`, for values live across no call, and `CALLEE_SAVED`:
/// `rax`, `rcx` and `rdx` stay scratch, and the argument registers stay free
/// for calls.
const UNSEEN: u32 = u32::MAX;
const SHARED: u32 = u32::MAX - 1;

const INT_ARGS: [Gpr; 6] = [RDI, RSI, RDX, RCX, R8, R9];

/// `CallConv::Win64`'s: by an argument's place among all, those in `xmm0` to
/// `xmm3` too. The rest are on the stack, above room for these four, which is
/// the callee's to use.
const WIN64_ARGS: [Gpr; 4] = [RCX, RDX, R8, R9];

/// `sub rsp, frame`. Windows maps a thread's stack a page at a time, as the page
/// below the lowest one touched is reached: there each page of a frame of one or
/// more is touched first. (`rsp` moves once, after that, so that Windows can
/// unwind a stack overflow here.) Uses `rax` and `r11`.
fn make_frame(a: &mut Asm, frame: i32) {
    const PAGE: i32 = 4096;
    let pages = if cfg!(windows) { frame / PAGE } else { 0 };
    if pages <= 8 {
        for k in 1..=pages {
            a.mov_imm32(true, mem(RSP, -PAGE * k), 0);
        }
    } else {
        a.lea(true, RAX, mem(RSP, 0));
        a.lea(true, R11, mem(RSP, -PAGE * pages));
        let again = a.new_label();
        a.bind(again);
        a.alu_imm(true, Alu::Sub, RAX, PAGE);
        a.mov_imm32(true, mem(RAX, 0), 0);
        a.alu(true, Alu::Cmp, RAX, R11);
        a.jcc(Cond::NE, again);
    }
    a.alu_imm(true, Alu::Sub, RSP, frame);
}

/// The registers System V has a callee keep. Tier 0 never uses them, but a
/// landing pad is reached with every register clobbered, so a function with a
/// `try_call` saves them in its prologue and restores them before returning,
/// as its caller expects.
const CALLEE_SAVED: [Gpr; 5] = [RBX, R12, R13, R14, R15];

/// Where the parameters kept in registers throughout are
/// (`Function::pinned_params`), which `CallConv::Pinned` passes there.
const PINS: [Gpr; 2] = [RBX, R15];

/// `Codegen::reg` of a value without a register.
const NO_REG: u8 = u8::MAX;
const FLOAT_ARGS: usize = 8;

/// A code generator, kept between functions to reuse its allocations.
#[derive(Default)]
pub struct Codegen {
    /// Whether the processor has SSE4.1, for `roundsd`.
    pub sse41: bool,
    /// Which functions are called with `call rel32` (`Compiler::set_near_calls`).
    near: Vec<bool>,
    seen_callees: SeenCallees,
    asm: Asm,
    labels: Vec<Label>,
    slot_disp: Vec<i32>,
    scratch_disp: i32,
    /// Where a `try_call`'s result waits while the normal edge's arguments move.
    ret_disp: i32,
    /// The parameters kept in registers throughout (`PINS`), if they are
    /// used or the convention keeps them, and their slots, which landing pads
    /// read them back from.
    pinned: [Option<Value>; 2],
    pinned_disp: [i32; 2],
    /// Whether the function has landing pads or calls that lose a pinned
    /// parameter (`Function::pins_lost`), and so they need slots.
    pinned_saved: bool,
    /// Whether the function's own convention gives them back.
    pinned_kept: bool,
    /// Whether it is saved there before each internal call that needs it read
    /// back, not in the prologue: where all of them are in cold code, and
    /// there is no landing pad.
    pinned_late: bool,
    /// The bytes at the frame's low end that calls with `CallConv::Win64` need:
    /// room for their arguments.
    outgoing: i64,
    /// What the prologue did (`unwind_info`).
    #[cfg(all(windows, target_arch = "x86_64"))]
    unwind: crate::unwind::Prologue,
    /// Whether there are calls with an internal convention, which clobber
    /// the callee-saved registers, and the block of each that loses a pinned
    /// parameter.
    internal_calls: bool,
    pin_calls: Vec<Block>,
    /// Whether the function, of another convention, calls one with
    /// `CallConv::Pinned`: no value is then kept in `PINS`, which are set
    /// before the call.
    sets_pins: bool,
    /// For the call just made: the pinned parameters it lost, and what it
    /// added to the second.
    lost: ([bool; 2], i32),
    frame: i32,
    /// Where the callee-saved registers are kept, if the function has a
    /// `try_call` (`CALLEE_SAVED`).
    saved_disp: Option<i32>,
    /// For each `try_call`: the return address's offset and its landing stub.
    pads: Vec<(u32, Label)>,
    /// Landing stubs to emit after the blocks: their label and the `try_call`.
    pad_stubs: Vec<(Label, Inst)>,
    /// Links tested by `is_linked` in the current function (recorded during
    /// `analyze`, even if unused and eliminated).
    links_read: Vec<FuncId>,
    /// Where each instruction's code starts, and its source location, in the
    /// order emitted.
    starts: Vec<(u32, SourceLoc)>,
    /// For each value defined by an `iconst` whose slot would hold a 32-bit
    /// signed number: that number. Such values have no slot.
    konst: Vec<Option<i32>>,
    /// Whether the function keeps no frame pointer: an internal one.
    no_rbp: bool,
    /// Whether only the blocks that call make the frame (`frame_late`); and how
    /// much of it is made where the code being generated runs.
    late: bool,
    made: i32,
    /// Each value's slot, as an offset from `rbp`.
    disp: Vec<i32>,
    /// What is known of each value, together so that a value's is
    /// in one cache line.
    span: Vec<Span>,
    /// The position of each block's first instruction.
    block_start: Vec<u32>,
    /// The ranges of positions loops cover, merged where they overlap.
    loops: Vec<(u32, u32)>,
    /// The `try_call`s' positions.
    try_calls: Vec<u32>,
    /// Scratch for `place_values`: values by their interval's start; slots in
    /// use by their interval's end; free slots.
    order: Vec<u32>,
    ends: std::collections::BinaryHeap<std::cmp::Reverse<(u32, i32)>>,
    free: Vec<i32>,
    /// Each value's register (`Gpr` number), or `NO_REG`: then its slot.
    reg: Vec<u8>,
    /// Each double's register (`Xmm` number), or `NO_REG`: then its slot (or
    /// `reg`, never both).
    xreg: Vec<u8>,
    /// The instructions that are calls other than `try_call` (numbered as
    /// `last` numbers them), in order: a value live across one needs a
    /// register a callee keeps.
    calls: Vec<u32>,
    /// `(block, inst_index)` for each entry in `calls`.
    call_sites: Vec<(Block, u32)>,
    /// Whether the function reads the stack pointer.
    reads_sp: bool,
    /// Reusable scratch for selective call-liveness checks.
    visited: Vec<u32>,
    visit_gen: u32,
    worklist: Vec<Block>,
    /// For each `StackLoad` forwarded from an earlier `StackStore`, the stored
    /// `Value`'s index (`UNSEEN` if not forwarded). Empty when there are no
    /// stack slots.
    fwd_load: Vec<u32>,
    /// Loads that may take a value instead (`take_known`), and what is known
    /// while looking for them.
    taken: Vec<Taken>,
    known: Known,
    slot_val: Vec<Option<Value>>,
    slot_fwd: Vec<u32>,
    fwd_stores: Vec<(Inst, u32)>,
    /// Where the argument registers (`rsi`, `rdi`, `r8`, `r9`) are written
    /// other than by values in them: calls and `try_call`s (their arguments),
    /// and atomic read-modify-writes (`rsi`, scratch).
    clobbers: Vec<u32>,
    /// Additional positions that use `rdx` as scratch (`div`/`rem`, `select`,
    /// and SIB loads/stores).
    rdx_clobbers: Vec<u32>,
    /// The callee-saved registers the function saves in its prologue and
    /// restores before returning.
    saved: Vec<Gpr>,
    /// The value `rax` holds (all 64 bits, as in its slot) at the end of the
    /// instruction just emitted, if known.
    rax: Option<Value>,
    /// The last value left only in `rax`, its register not written (`put`).
    only_rax: Option<Value>,
    /// The same as `rax`, during an instruction: what `rax` held when it started, until
    /// the instruction writes `rax` (an `ld` into it, or a call).
    avail: Option<Value>,
    /// The comparison just emitted and the condition its flags still hold.
    flags: Option<(Value, Cond)>,
    /// The `fcmp ne` (`true`) or `eq` just emitted that has its bool only in the
    /// flags, for the branch that comes next.
    unequal: Option<(Value, bool)>,
    /// For `xmm8` to `xmm15`: the private stack slot whose double it holds too,
    /// where `slot_xmms` has its bit.
    xmm_slot: [u32; 8],
    slot_xmms: u8,
    /// The integer result whose flags are still live from an ALU op (`add`/`sub`
    /// set `ZF` for `== 0`/`!= 0`; `and`/`or`/`xor` also clear `OF`/`CF` for all
    /// zero comparisons, indicated by `true`).
    zero_flags: Option<(Value, bool)>,
    /// An `x & m` whose comparison, the next instruction, is in the flags
    /// already (`masked_equal`).
    compared: Option<Value>,
    /// Each `and`, `or` and `xor` with a constant with one bit set or one
    /// clear, too high for an immediate: its block, and its place in it.
    bit_tests: Vec<(Block, u32)>,
    /// Whether the function has such a constant.
    bit_consts: bool,
    /// Each `get_frame_pointer` and `get_stack_pointer`.
    pointers: Vec<Inst>,
    /// The number of the instruction being emitted, counted through the
    /// function as `last` counts, its block and its place there.
    ord: u32,
    block: Option<Block>,
    /// Whether the block is a cold one.
    cold: bool,
    /// The value the function returns right after the block's other code
    /// (`returned`).
    returned: Option<Value>,
    /// The first position where `to_return` can be true (`return_from`).
    return_from: u32,
    pos: usize,
    /// An instruction handled earlier (a paired division or an empty
    /// jump that passes flags to the next block).
    skip: Option<Inst>,
    /// The branches made as two jumps, with their blocks; and the number of the
    /// one that ends the block being emitted (or `NO_SPLIT`).
    splits: Vec<(Block, Split)>,
    split: usize,
    /// By block, including edges from unreachable blocks.
    entered: Vec<Incoming>,
    /// By block, where a branch to it goes: to itself, or, for a block that
    /// only jumps on, which is left out, to where that leads (`thread_jumps`).
    goto: Vec<Block>,
    /// Whether every block comes after its dominators in the layout.
    dom_order: bool,
    /// The loops as `loops`, before merging: one per back edge, by start.
    back_edges: Vec<(u32, u32)>,
    /// The values whose intervals start before they are first met, and all
    /// values by start when there are any of those (`place_values`).
    early: Vec<u32>,
    sorted: Vec<u32>,
    /// The values the register scan leaves without a register, by start, and
    /// those it takes a register back from (`place_values`).
    unplaced: Vec<u32>,
    evicted: Vec<u32>,
    /// Values read before too, that the first step to what a `return` gives
    /// starts from, with that step (`place_returned`).
    returned_from: Vec<(Value, Inst)>,
    merged: Vec<u32>,
    /// By instruction: it makes no code (a constant without a slot, or one
    /// folded).
    no_code: Vec<bool>,
    /// Whether the division being emitted is the quotient's (`divide`).
    q_first: bool,
    /// For each stack slot: how often it is read or written whole, at one
    /// integer type and offset 0, or `u32::MAX` if used any other way; and
    /// that type. Variables used so get registers (`var_reg`).
    slot_uses: Vec<u32>,
    /// For each stack slot, how often it is read whole (`StackLoad` at offset
    /// 0), and which entry blocks write it whole before reading it, a bit for
    /// each (`entry_bit`): a zeroed slot read nowhere needs no code at all, and
    /// one an entry block writes first needs no zeroing in its prologue, as
    /// the entry block runs first.
    slot_reads: Vec<u32>,
    read_first: Vec<u64>,
    set_first: Vec<u64>,
    /// For each block, its bit if it is an entry: 1 for the first, the next
    /// for each of `Function::entries` (none past the 63rd, whose prologues
    /// zero every slot).
    entry_bit: Vec<u64>,
    slot_ty: Vec<Option<Type>>,
    /// Scratch for `br_table`: argument stubs and target labels.
    jt_stubs: Vec<(Label, BlockCall)>,
    jt_targets: Vec<Label>,
    /// `Load` and `Store` instructions whose address is an `iadd`, candidates
    /// for folding into `[base + index*scale + disp]`.
    addr_insts: Vec<(Inst, u32)>,
    /// The register a stack slot (a variable) lives in, or `NO_REG`.
    var_reg: Vec<u8>,
    /// The `xmm` register a stack slot holding a double lives in, or
    /// `NO_REG`; its slot holds it across calls, which clobber every `xmm`.
    var_xreg: Vec<u8>,
    /// How many `xmm` registers, from `xmm15` down, variables keep.
    var_xmms: u8,
    /// The registers kept for variables, as a mask over `place_values`'
    /// registers.
    var_mask: u8,
    /// Every `stack_load` of a whole slot: the instruction, its result, the
    /// slot and the position; and every `stack_store`'s position, slot and value.
    slot_loads: Vec<(Inst, Value, u32, u32)>,
    slot_stores: Vec<(u32, u32, Value)>,
    /// By slot: 1 when nothing reads it and its stores' values have lost
    /// the use each store gave them (`drop_unread_stores`), 2 while that is
    /// being done.
    unread: Vec<u8>,
    /// Each variable in a register, as a bit of the masks below: integer
    /// variables 0-2, `xmm` ones 3-5 (`var_bit` by slot, `var_slot_of` by
    /// bit).
    var_bit: Vec<u8>,
    var_slot_of: [u32; 6],
    /// Loads aliased to their variable's register (`alias_variables`): the
    /// last use of the result, where the variable is read, and its bit.
    alias_reads: Vec<(u32, u8)>,
    /// Every `call` and `call_indirect`: position and instruction.
    call_insts: Vec<(u32, Inst)>,
    /// The variables live into each block, and after each call
    /// (`var_liveness`): only those are stored before a call that clobbers
    /// their registers, and loaded after it.
    var_live_in: Vec<u8>,
    live_after: Vec<u8>,
    /// Scratch for `var_liveness`: each block's reads before writes, and
    /// writes.
    var_block: Vec<(u8, u8)>,
    /// The values computed in the place of the block parameter they are passed
    /// for at the end of their block, and that parameter (`join_params`).
    joined: Vec<(Value, Value)>,
    /// The blocks with a branch to one whose parameters have been met before;
    /// twice if they have two.
    join_blocks: Vec<Block>,
    /// Scratch for `drop_joins`.
    joins_bad: Vec<usize>,
}

/// The bits of `var_bit` for variables in `xmm` registers.
const XMM_VARS: u8 = 0b11_1000;

/// What a call calls.
#[derive(Clone, Copy)]
enum Target {
    Func(FuncId),
    Value(Value),
}

fn size_of(ty: Type) -> Size {
    match ty {
        Type::I8 => Size::S8,
        Type::I16 => Size::S16,
        Type::I32 => Size::S32,
        Type::I64 | Type::F64 => Size::S64,
    }
}

fn int_cond(cc: IntCC) -> Cond {
    match cc {
        IntCC::Eq => Cond::E,
        IntCC::Ne => Cond::NE,
        IntCC::Slt => Cond::L,
        IntCC::Sge => Cond::GE,
        IntCC::Sgt => Cond::G,
        IntCC::Sle => Cond::LE,
        IntCC::Ult => Cond::B,
        IntCC::Uge => Cond::AE,
        IntCC::Ugt => Cond::A,
        IntCC::Ule => Cond::BE,
    }
}

fn swap_cc(cc: IntCC) -> IntCC {
    match cc {
        IntCC::Eq => IntCC::Eq,
        IntCC::Ne => IntCC::Ne,
        IntCC::Slt => IntCC::Sgt,
        IntCC::Sle => IntCC::Sge,
        IntCC::Sgt => IntCC::Slt,
        IntCC::Sge => IntCC::Sle,
        IntCC::Ult => IntCC::Ugt,
        IntCC::Ule => IntCC::Uge,
        IntCC::Ugt => IntCC::Ult,
        IntCC::Uge => IntCC::Ule,
    }
}

/// The one condition after `float_flags` that is `x cc y`, if there is one.
fn float_cond(cc: FloatCC) -> Option<Cond> {
    match cc {
        FloatCC::Gt | FloatCC::Lt => Some(Cond::A),
        FloatCC::Ge | FloatCC::Le => Some(Cond::AE),
        FloatCC::Ordered => Some(Cond::NP),
        FloatCC::Unordered => Some(Cond::P),
        FloatCC::Eq | FloatCC::Ne => None,
    }
}

/// How many values `moves` moves at once without the scratch area.
const MOST_MOVES: usize = 16;
const NO_SPLIT: usize = usize::MAX;

/// What a branch tests in the flags.
#[derive(Clone, Copy)]
enum Test {
    One(Cond),
    /// After `float_flags`: whether the two are unequal or unordered (`true`),
    /// or the opposite. That takes two flags.
    Unequal(bool),
}

impl Test {
    fn invert(self) -> Test {
        match self {
            Test::One(c) => Test::One(c.invert()),
            Test::Unequal(yes) => Test::Unequal(!yes),
        }
    }
}

/// What is at `$disp` from the frame pointer, as a memory operand: from `rsp`
/// where the function keeps no `rbp`.
macro_rules! frame_at {
    ($me:expr, $disp:expr) => {
        match $me.no_rbp {
            true => mem(RSP, $me.made + $disp),
            false => mem(RBP, $disp),
        }
    };
}

/// The slot of value `$v` (`Codegen::disp`), as a memory operand. A macro, so
/// that it borrows only that field while `self.asm` is borrowed.
macro_rules! slot {
    ($me:expr, $v:expr) => {{
        debug_assert!(
            $me.xreg[$v.index()] == NO_REG,
            "a double in a register has no slot"
        );
        frame_at!($me, $me.disp[$v.index()])
    }};
}

impl Codegen {
    pub(crate) fn new() -> Codegen {
        Codegen {
            sse41: std::arch::is_x86_feature_detected!("sse4.1"),
            ..Codegen::default()
        }
    }

    pub(crate) fn set_near(&mut self, near: &[bool]) {
        self.near.clear();
        self.near.extend_from_slice(near);
    }

    /// The code at the start of `entry`, an entry block with signature `sig`:
    /// the frame, the registers it saves, the variables zeroed, and the
    /// parameters taken from the registers they arrive in.
    fn prologue(&mut self, func: &Function, entry: Block, sig: &Signature) -> Result<(), Error> {
        let frame = self.frame;
        self.made = if self.late { 0 } else { frame };
        let a = &mut self.asm;
        if self.late {
            // The blocks that call make it.
        } else if self.no_rbp {
            make_frame(a, frame);
        } else {
            a.push_rbp();
            a.mov_rbp_rsp();
            if frame > 0 {
                make_frame(a, frame);
            }
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        let made = a.pos() as u32;
        if let Some(disp) = self.saved_disp {
            for (k, &r) in self.saved.iter().enumerate() {
                a.store64(frame_at!(self, disp + 8 * k as i32), r);
            }
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        if func.layout()[0] == entry {
            self.unwind = self.unwind_info(made);
        }
        for &ss in func.zeroed_stack_slots() {
            // Read nowhere, or written whole by the entry block first.
            if self.write_only(ss)
                || self.set_first[ss.index()] & self.entry_bit[entry.index()] != 0
            {
                continue;
            }
            if self.var_reg[ss.index()] != NO_REG {
                let g = Gpr(self.var_reg[ss.index()]);
                self.asm.alu(false, Alu::Xor, g, g);
                continue;
            }
            if self.var_xreg[ss.index()] != NO_REG {
                let x = Xmm(self.var_xreg[ss.index()]);
                self.asm.xorps(x, x);
                continue;
            }
            let size = func.stack_slot_size(ss) as i32;
            for k in (0..size).step_by(8) {
                self.asm
                    .mov_imm32(true, frame_at!(self, self.slot_disp[ss.index()] + k), 0);
            }
        }
        // The entry's parameters: an entry besides the first has no
        // parameter of its own for the pinned one.
        let first = func.layout()[0] == entry;
        let mut params = func.block_params(entry).iter().copied();
        let (mut ints, mut floats) = (0, 0);
        for n in 0..sig.params.len() {
            let pin = func.pinned_params().iter().position(|&k| k == n);
            let p = match pin {
                Some(k) if !first => func.pinned_values()[k].expect("a pinned parameter"),
                _ => params
                    .next()
                    .expect("a parameter for each of the signature's"),
            };
            // It comes in its register.
            if sig.call_conv == CallConv::Pinned && pin.is_some() {
                continue;
            }
            if func.value_type(p) == Type::F64 {
                if floats == FLOAT_ARGS {
                    return Err(too_many_args(func, "parameters"));
                }
                if self.span[p.index()].first != UNSEEN {
                    self.fdef(p, Xmm(floats as u8));
                }
                floats += 1;
            } else {
                let Some(&r) = INT_ARGS.get(ints) else {
                    return Err(too_many_args(func, "parameters"));
                };
                // Unused parameters have no place.
                if self.span[p.index()].first != UNSEEN {
                    self.def(p, r);
                }
                ints += 1;
            }
        }
        if self.pinned_saved && !self.pinned_late {
            self.save_pins();
        }
        Ok(())
    }

    /// What the prologue did, just after it did it: the frame made at `made`.
    #[cfg(all(windows, target_arch = "x86_64"))]
    fn unwind_info(&self, made: u32) -> crate::unwind::Prologue {
        let mut saved = [0; CALLEE_SAVED.len()];
        for (to, r) in saved.iter_mut().zip(&self.saved) {
            *to = r.0;
        }
        crate::unwind::Prologue {
            rbp: !self.no_rbp,
            frame: self.frame as u32,
            made,
            saved,
            num_saved: self.saved.len(),
            saved_at: self.saved_disp.map_or(0, |d| (self.frame + d) as u32),
            end: self.asm.pos() as u32,
        }
    }

    /// Compiles `func`, which must have been verified, into `out`: machine code
    /// valid at any address once its relocations are patched.
    pub fn compile(&mut self, func: &Function, out: &mut CompiledFunction) -> Result<(), Error> {
        out.clear();
        self.seen_callees.next_round();
        let entries = func.entries().iter().map(|(_, sig)| sig);
        for sig in std::iter::once(&func.signature).chain(entries) {
            if sig.call_conv == CallConv::Win64 {
                return Err(Error::Unsupported(format!(
                    "%{}: compiling a function with `CallConv::Win64` is not supported yet",
                    func.name
                )));
            }
        }
        if func.signature.returns.len() > 1 {
            return Err(Error::Unsupported(format!(
                "%{}: more than one return value is not supported yet",
                func.name
            )));
        }
        self.no_rbp = func.signature.call_conv.is_internal();
        self.skip = None;
        self.only_rax = None;
        self.zero_flags = None;
        self.asm.clear();
        self.labels.clear();
        self.pads.clear();
        self.pad_stubs.clear();
        self.starts.clear();
        self.starts.push((0, SourceLoc::default()));
        for _ in 0..func.num_blocks() {
            let l = self.asm.new_label();
            self.labels.push(l);
        }
        self.analyze(func);
        self.layout_frame(func)?;
        self.var_liveness(func);
        self.thread_jumps(func);
        self.ord = 0;

        self.prologue(func, func.layout()[0], &func.signature)?;

        // In the order of the code, which may not be the layout's: each
        // block's positions are the layout's, as `analyze` counts them.
        let order = func.code_order();
        let mut before = None;
        let mut top = false;
        (self.unequal, self.slot_xmms) = (None, 0);
        for (i, &block) in order.iter().enumerate() {
            if self.goto[block.index()] != block {
                continue;
            }
            if i >= func.hot_blocks() && out.cold_start.is_none() {
                out.cold_start = Some(self.asm.pos() as u32);
            }
            let next = order[i + 1..]
                .iter()
                .copied()
                .find(|b| self.goto[b.index()] == *b);
            // An innermost loop starts where its rounds do: at its head, or
            // after it if its code goes in place of every branch back to it. (A
            // round must not run into the padding.)
            self.cold = i >= func.hot_blocks();
            let hot = i > 0 && !self.cold;
            let mut align = std::mem::take(&mut top) && hot;
            if hot && self.heads_innermost_loop(block) {
                let back = &self.entered[block.index()];
                top = !back.back_branch && self.copied(func, block);
                align |= !top;
            }
            if align {
                self.asm.align_code(LOOP_ALIGN);
                out.loops_aligned = true;
            }
            self.asm.bind(self.labels[block.index()]);
            // Reached from elsewhere: nothing known about the flags and `rax`,
            // unless the block before left in it what this one returns
            // (`returned`).
            if (self.slot_xmms != 0 || self.flags.is_some() || self.zero_flags.is_some())
                && !self.falls_into(func, before, block)
            {
                self.slot_xmms = 0;
                (self.flags, self.zero_flags) = (None, None);
            }
            self.rax = self.returned.filter(|&v| self.only_rax == Some(v));
            before = Some(block);
            // An entry of its own: its prologue.
            if i > 0
                && let Some((_, sig)) = func.entries().iter().find(|e| e.0 == block)
            {
                (self.avail, self.rax, self.only_rax, self.flags) = (None, None, None, None);
                // The prologue is listed with the block's first instruction.
                let first = func.block_insts(block).first();
                let loc = first.map_or(SourceLoc::default(), |&i| func.srcloc(i));
                self.starts.push((self.asm.pos() as u32, loc));
                self.prologue(func, block, sig)?;
            }
            let insts = func.block_insts(block);
            if self.late {
                self.made = 0;
                if self.calls_in(block) {
                    let loc = insts.first().map(|&i| func.srcloc(i));
                    let at = self.asm.pos() as u32;
                    self.starts.push((at, loc.unwrap_or_default()));
                    // (Not `sub`: the flags may still be read.)
                    self.asm.lea(true, RSP, mem(RSP, -self.frame));
                    self.made = self.frame;
                }
            }
            self.returned = self.returned(func, insts, next);
            self.return_from = self.return_from(func, block);
            self.block_code(func, block, next, out)?;
        }
        // Landing stubs: an unwinder resumes here with this frame's `rbp`.
        if !self.pad_stubs.is_empty() {
            out.cold_start.get_or_insert(self.asm.pos() as u32);
        }
        for n in 0..self.pad_stubs.len() {
            let (label, inst) = self.pad_stubs[n];
            let (InstData::TryCall { dests, .. } | InstData::TryCallIndirect { dests, .. }) =
                *func.inst(inst)
            else {
                unreachable!("only try_call has a landing stub")
            };
            let pad = func.try_dests(dests).pad;
            self.starts.push((self.asm.pos() as u32, func.srcloc(inst)));
            (self.avail, self.rax, self.only_rax) = (None, None, None);
            self.asm.bind(label);
            self.asm.lea(true, RSP, mem(RBP, -self.frame));
            if self.pinned_saved {
                self.load_pins([true; 2]);
            }
            let live = self.var_live_in.get(pad.block.index()).copied();
            self.sync_vars(false, live.unwrap_or(0));
            self.block_args(func, pad);
            self.asm.jmp(self.labels[pad.block.index()]);
        }
        self.asm.finish();
        for &(ret, stub) in &self.pads {
            out.landing_pads.push((ret, self.asm.offset(stub)));
        }
        for (b, sig) in func.entries() {
            out.entries.push(self.asm.offset(self.labels[b.index()]));
            out.entry_sigs.push(sig.clone());
        }
        for i in 0..func.num_func_refs() {
            let ext = func.func_ref(FuncRef::new(i));
            out.callees.add(ext.id, &ext.sig, &mut self.seen_callees);
        }
        out.links_read.extend_from_slice(&self.links_read);
        out.code.extend_from_slice(&self.asm.buf);
        #[cfg(all(windows, target_arch = "x86_64"))]
        (out.prologue = self.unwind);
        // The return address, the saved `rbp` if there is one, and the frame.
        out.frame.return_at = if self.no_rbp { 0 } else { 8 };
        out.frame.size = 8 + out.frame.return_at + self.frame as u32;
        // Spans of code by source location, neighbours with the same one merged.
        let end = self.asm.buf.len() as u32;
        for (n, &(start, loc)) in self.starts.iter().enumerate() {
            let stop = self.starts.get(n + 1).map_or(end, |s| s.0);
            if start == stop {
                continue;
            }
            match out.srclocs.last_mut() {
                Some(last) if last.loc == loc && last.end == start => last.end = stop,
                _ => out.srclocs.push(SrcSpan {
                    start,
                    end: stop,
                    loc,
                }),
            }
        }
        out.signature.clone_from(&func.signature);
        out.name.push_str(&func.name);
        Ok(())
    }

    /// What code generation needs to know about values before it starts.
    fn analyze(&mut self, f: &Function) {
        let n = f.num_values();
        refill(&mut self.konst, n, None);
        refill(&mut self.no_code, f.num_insts(), false);
        refill(
            &mut self.span,
            n,
            Span {
                home: UNSEEN,
                first: UNSEEN,
                hint: UNSEEN,
                arg_hint: (NO_REG, 0),
                ..Span::default()
            },
        );
        self.calls.clear();
        self.call_sites.clear();
        self.reads_sp = false;
        self.try_calls.clear();
        self.pin_calls.clear();
        (self.internal_calls, self.sets_pins) = (false, false);
        let own = f.signature.call_conv;
        let (internal_calls, pin_calls, sets_pins) = (
            &mut self.internal_calls,
            &mut self.pin_calls,
            &mut self.sets_pins,
        );
        self.outgoing = 0;
        let outgoing = &mut self.outgoing;
        let mut internal_call = |conv: CallConv, b: Block, args: ValueList| {
            if conv == CallConv::Win64 {
                let n = f.list(args).len().max(WIN64_ARGS.len());
                *outgoing = (*outgoing).max(8 * n as i64);
            }
            *internal_calls |= conv.is_internal();
            *sets_pins |= conv == CallConv::Pinned && own != conv;
            if f.pins_lost(conv, args).contains(&true) {
                pin_calls.push(b);
            }
            // Made in its register by the call (`Function::pinned_step`): the
            // call will count it as used, which it is not.
            let made = conv == CallConv::Pinned && f.pinned_step(args).is_some_and(|k| k != 0);
            made.then(|| f.list(args)[1])
        };
        self.clobbers.clear();
        self.rdx_clobbers.clear();
        self.loops.clear();
        self.slot_loads.clear();
        self.slot_stores.clear();
        refill(&mut self.unread, f.num_stack_slots(), 0);
        self.call_insts.clear();
        self.addr_insts.clear();
        self.bit_tests.clear();
        self.compared = None;
        self.fwd_load.clear();
        self.links_read.clear();
        let links_read = &mut self.links_read;
        self.taken.clear();
        let taken = &mut self.taken;
        let known = &mut self.known;
        known.clear();
        let bit_tests = &mut self.bit_tests;
        let addr_insts = &mut self.addr_insts;
        let (slot_loads, slot_stores) = (&mut self.slot_loads, &mut self.slot_stores);
        let call_insts = &mut self.call_insts;
        self.pointers.clear();
        let pointers = &mut self.pointers;
        self.bit_consts = false;
        let bit_consts = &mut self.bit_consts;
        refill(&mut self.block_start, f.num_blocks(), UNSEEN);
        let (konst, span) = (&mut self.konst, &mut self.span[..]);
        let no_code = &mut self.no_code[..];
        refill(&mut self.entered, f.num_blocks(), Incoming::default());
        let entered = &mut self.entered[..];
        self.order.clear();
        self.join_blocks.clear();
        let join_blocks = &mut self.join_blocks;
        let order = &mut self.order;
        let clobbers = &mut self.clobbers;
        let rdx_clobbers = &mut self.rdx_clobbers;
        let reads_sp = &mut self.reads_sp;
        let (calls, call_sites, try_calls, loops, block_start) = (
            &mut self.calls,
            &mut self.call_sites,
            &mut self.try_calls,
            &mut self.loops,
            &mut self.block_start[..],
        );
        // Where a value is met, numbering instructions in layout order: the
        // first and the last time make its interval.
        // Positions only grow, so `order` lists values by their first one.
        // It leaves out constants met first at their definition (`konst`):
        // they get neither a register nor a slot. `here` is the block, or
        // `SHARED` for a block parameter. Gives whether it was met before.
        let mut at = |span: &mut [Span], v: Value, ord: u32, here: u32, konst: bool, as_: Met| {
            let k = v.index();
            let s = &mut span[k];
            s.uses = s.uses.wrapping_add(u32::from(as_ == Met::Read));
            if as_ == Met::Written {
                if s.last != s.wrote {
                    s.read = s.last;
                }
                s.wrote = ord;
            }
            let met = s.first != UNSEEN;
            if !met {
                s.first = ord;
                if !konst {
                    order.push(k as u32);
                }
            }
            s.last = ord;
            if s.home == UNSEEN {
                s.home = here;
            } else if s.home != here {
                s.home = SHARED;
            }
            met
        };
        refill(&mut self.slot_uses, f.num_stack_slots(), 0);
        refill(&mut self.slot_reads, f.num_stack_slots(), 0);
        refill(&mut self.set_first, f.num_stack_slots(), 0);
        // In the entry block: slots read there so far, before any write.
        refill(&mut self.read_first, f.num_stack_slots(), 0);
        let read_first = &mut self.read_first[..];
        refill(&mut self.entry_bit, f.num_blocks(), 0);
        if let Some(&first) = f.layout().first() {
            self.entry_bit[first.index()] = 1;
        }
        for (n, e) in f.entries().iter().enumerate() {
            self.entry_bit[e.0.index()] = 2u64.checked_shl(n as u32).unwrap_or(0);
        }
        let entry_bit = &self.entry_bit[..];
        refill(&mut self.slot_ty, f.num_stack_slots(), None);
        let (slot_uses, slot_ty) = (&mut self.slot_uses[..], &mut self.slot_ty[..]);
        let (slot_reads, set_first) = (&mut self.slot_reads[..], &mut self.set_first[..]);
        if let Some(slot) = f.frame_slot {
            slot_uses[slot.index()] = u32::MAX;
            slot_reads[slot.index()] += 1;
        }
        let mut slot_use = |slot: StackSlot, ty: Option<Type>, whole: bool| {
            let k = slot.index();
            let same = ty.is_some() && slot_ty[k].is_none_or(|t| Some(t) == ty);
            if whole && same && slot_uses[k] != u32::MAX {
                slot_uses[k] += 1;
                slot_ty[k] = ty;
            } else {
                slot_uses[k] = u32::MAX;
            }
        };
        let mut ord = 0;
        // Whether the block had no branch to it before the last one.
        let mut unmet = false;
        for (n, &b) in f.layout().iter().enumerate() {
            let here = b.index() as u32;
            // The block's start has a position of its own, before its first
            // instruction: what is live into the block is live there.
            block_start[b.index()] = ord;
            // Block parameters are written by the branches to the block, and
            // live from the start of the block.
            for &p in f.block_params(b) {
                at(span, p, ord, SHARED, false, Met::Made);
            }
            // Whether the block before is the only way here. (That no branch
            // from after it comes here is seen at the end.)
            if entered[b.index()].count != 1 || !unmet || f.is_entry(b) {
                known.clear();
            }
            ord += 1;
            for (inst_pos, &inst) in f.block_insts(b).iter().enumerate() {
                match *f.inst(inst) {
                    InstData::Iconst { ty, imm } => {
                        if let Ok(c) = i32::try_from(stored_const(ty, imm)) {
                            konst[f.inst_results(inst)[0].index()] = Some(c);
                            no_code[inst.index()] = true;
                        } else if imm.count_ones() == 1 || imm.count_zeros() == 1 {
                            *bit_consts = true;
                        }
                    }
                    InstData::Binary { op, args: [x, y] } => {
                        if matches!(
                            op,
                            BinaryOp::Sdiv
                                | BinaryOp::Srem
                                | BinaryOp::Udiv
                                | BinaryOp::Urem
                                | BinaryOp::Umulhi
                        ) {
                            rdx_clobbers.push(ord);
                        }
                        if let (Some(a), Some(b)) = (konst[x.index()], konst[y.index()]) {
                            let r = f.inst_results(inst)[0];
                            konst[r.index()] = fold_binary(op, f.value_type(x), a, b);
                            no_code[inst.index()] = konst[r.index()].is_some();
                        } else if matches!(op, BinaryOp::Band | BinaryOp::Bor | BinaryOp::Bxor)
                            && (f.value_type(x) == Type::I8
                                || *bit_consts && (is_bit_const(f, y) || is_bit_const(f, x)))
                            || op == BinaryOp::Umulhi && wide_const(f, y).is_some()
                            || op == BinaryOp::Band
                                && konst[y.index()] == Some(1)
                                && shifted_bit(f, x).is_some()
                        {
                            bit_tests.push((b, inst_pos as u32));
                        }
                    }
                    InstData::Select { .. } => rdx_clobbers.push(ord),
                    InstData::Icmp { cc, args: [x, y] } => {
                        if let (Some(a), Some(b)) = (konst[x.index()], konst[y.index()]) {
                            let r = f.inst_results(inst)[0];
                            konst[r.index()] = fold_icmp(cc, f.value_type(x), a, b);
                            no_code[inst.index()] = konst[r.index()].is_some();
                        }
                    }
                    InstData::StackLoad { ty, slot, offset } => {
                        let r = f.inst_results(inst)[0];
                        if offset == 0 && ty == Type::I64 {
                            known.read(slot, r, ord);
                        }
                        slot_use(slot, Some(ty), offset == 0);
                        slot_loads.push((inst, r, slot.index() as u32, ord));
                        slot_reads[slot.index()] += 1;
                        read_first[slot.index()] |= entry_bit[b.index()];
                    }
                    InstData::StackStore {
                        value,
                        slot,
                        offset,
                    } => {
                        let ty = f.value_type(value);
                        known.slot_written(slot);
                        slot_use(slot, Some(ty), offset == 0);
                        slot_stores.push((ord, slot.index() as u32, value));
                        let whole = offset == 0 && ty.bytes() == f.stack_slot_size(slot);
                        if whole {
                            let e = entry_bit[b.index()] & !read_first[slot.index()];
                            set_first[slot.index()] |= e;
                        }
                    }
                    InstData::StackAddr { slot, .. } => {
                        slot_use(slot, None, false);
                        slot_reads[slot.index()] += 1;
                        read_first[slot.index()] |= entry_bit[b.index()];
                    }
                    InstData::Call { func, args } => {
                        known.clear();
                        calls.push(ord);
                        call_sites.push((b, inst_pos as u32));
                        call_insts.push((ord, inst));
                        clobbers.push(ord);
                        let conv = f.func_ref(func).sig.call_conv;
                        if conv.is_internal() {
                            try_calls.push(ord);
                        }
                        if let Some(v) = internal_call(conv, b, args) {
                            let uses = &mut span[v.index()].uses;
                            *uses = uses.wrapping_sub(1);
                        }
                        record_arg_hints(f, (args, conv), None, ord, span);
                    }
                    InstData::CallIndirect { sig, callee, args } => {
                        known.clear();
                        calls.push(ord);
                        call_sites.push((b, inst_pos as u32));
                        call_insts.push((ord, inst));
                        clobbers.push(ord);
                        let conv = f.sig_ref(sig).call_conv;
                        if conv.is_internal() {
                            try_calls.push(ord);
                        }
                        if let Some(v) = internal_call(conv, b, args) {
                            let uses = &mut span[v.index()].uses;
                            *uses = uses.wrapping_sub(1);
                        }
                        record_arg_hints(f, (args, conv), Some(callee), ord, span);
                    }
                    InstData::AtomicRmw { .. } | InstData::AtomicCas { .. } => {
                        known.clear();
                        clobbers.push(ord);
                    }
                    InstData::AtomicLoad { .. }
                    | InstData::AtomicStore { .. }
                    | InstData::Fence
                    | InstData::CompilerFence => known.clear(),
                    InstData::TryCall { func, args, dests } => {
                        known.clear();
                        try_calls.push(ord);
                        clobbers.push(ord);
                        let conv = f.func_ref(func).sig.call_conv;
                        if let Some(v) = internal_call(conv, b, args) {
                            let uses = &mut span[v.index()].uses;
                            *uses = uses.wrapping_sub(1);
                        }
                        record_arg_hints(f, (args, conv), None, ord, span);
                        let TryDestsData { normal, pad } = f.try_dests(dests);
                        // Read after the call or at the landing pad, where no
                        // register is left.
                        for &v in f.list(normal.args).iter().chain(f.list(pad.args)) {
                            span[v.index()].slot_only = true;
                        }
                    }
                    InstData::TryCallIndirect {
                        sig,
                        callee,
                        args,
                        dests,
                    } => {
                        known.clear();
                        try_calls.push(ord);
                        clobbers.push(ord);
                        let conv = f.sig_ref(sig).call_conv;
                        if let Some(v) = internal_call(conv, b, args) {
                            let uses = &mut span[v.index()].uses;
                            *uses = uses.wrapping_sub(1);
                        }
                        record_arg_hints(f, (args, conv), Some(callee), ord, span);
                        let TryDestsData { normal, pad } = f.try_dests(dests);
                        for &v in f.list(normal.args).iter().chain(f.list(pad.args)) {
                            span[v.index()].slot_only = true;
                        }
                    }
                    InstData::Load {
                        ty,
                        access,
                        addr,
                        offset,
                        ..
                    } => {
                        if stack_addr_fold(f, addr, offset).is_some() {
                            // Folded directly into `[rbp + disp]` at emission;
                            // `addr` is not read by this load.
                            for &r in f.inst_results(inst) {
                                at(span, r, ord, here, konst[r.index()].is_some(), Met::Made);
                            }
                            ord += 1;
                            continue;
                        }
                        if is_iadd(f, addr) {
                            addr_insts.push((inst, ord));
                            rdx_clobbers.push(ord);
                        }
                        if access == ty && ty.bytes() == 8 {
                            let (place, from) = known.place(addr, ord);
                            let r = f.inst_results(inst)[0];
                            match known.find(place, offset) {
                                Some(&held) if f.value_type(held.value) == ty => {
                                    let from = from.min(held.from);
                                    let held = Held { from, ..held };
                                    let load = inst;
                                    taken.push(Taken { load, ord, held });
                                }
                                _ => known.note(place, offset, r, from),
                            }
                        }
                    }
                    InstData::Store {
                        access,
                        value,
                        addr,
                        offset,
                    } => {
                        if stack_addr_fold(f, addr, offset).is_some() {
                            known.clear();
                            at(span, value, ord, here, false, Met::Read);
                            ord += 1;
                            continue;
                        }
                        let (place, from) = known.place(addr, ord);
                        known.written(place, offset, access.bytes(), from);
                        if access.bytes() == 8 && f.value_type(value) == access {
                            known.note(place, offset, value, from);
                        }
                        if value != addr && is_iadd(f, addr) {
                            addr_insts.push((inst, ord));
                            rdx_clobbers.push(ord);
                        }
                    }
                    InstData::IsLinked { func } => {
                        links_read.push(f.func_ref(func).id);
                    }
                    InstData::GetFramePointer => pointers.push(inst),
                    InstData::GetStackPointer => {
                        pointers.push(inst);
                        *reads_sp = true;
                    }
                    _ => {}
                }
                for_each_operand(f, inst, |v| {
                    at(span, v, ord, here, false, Met::Read);
                });
                for &r in f.inst_results(inst) {
                    at(span, r, ord, here, konst[r.index()].is_some(), Met::Made);
                }
                ord += 1;
            }
            // The branch that ends the block writes its targets' parameters; one
            // to a block laid out before it, or to its own, closes a loop: what
            // is live anywhere in it may be live everywhere in it.
            if let Some(&inst) = f.block_insts(b).last() {
                let ord = ord - 1;
                // Not where both ways go to one block: they write the same
                // parameters.
                let hints = match *f.inst(inst) {
                    InstData::Jump { .. } => true,
                    InstData::Brif {
                        then_dest,
                        else_dest,
                        ..
                    } => then_dest.block != else_dest.block,
                    _ => false,
                };
                // A block reached only from blocks it dominates, or not at
                // all, marks nothing (`dom_order`).
                let reached = f.is_entry(b) || entered[b.index()].reach & 1 != 0;
                unmet = (f.layout().get(n + 1)).is_some_and(|b| entered[b.index()].count == 0);
                for_each_target(f, inst, |c| {
                    for (n, &p) in f.block_params(c.block).iter().enumerate() {
                        if at(span, p, ord, SHARED, false, Met::Written) && n == 0 {
                            join_blocks.push(b);
                        }
                        let hint = &mut span[p.index()].hint;
                        if hints && *hint == UNSEEN {
                            *hint = f.list(c.args)[n].index() as u32;
                        }
                    }
                    let edges = &mut entered[c.block.index()];
                    edges.count = edges.count.saturating_add(1);
                    let start = block_start[c.block.index()];
                    // Bit 1: reached from a block laid out before it; bit 2:
                    // from one at or after it.
                    if start != UNSEEN {
                        // A `try_call` is in the loop it closes: a value live
                        // round it is live after the call too.
                        let is_call = matches!(
                            f.inst(inst),
                            InstData::TryCall { .. } | InstData::TryCallIndirect { .. }
                        );
                        loops.push((start, ord + u32::from(is_call)));
                        match f.inst(inst) {
                            InstData::Jump { .. } => edges.back_jump = true,
                            _ => edges.back_branch = true,
                        }
                        if reached {
                            edges.reach |= 2;
                        }
                    } else if reached {
                        edges.reach |= 1;
                    }
                });
            }
        }
        // Dominators come first in the layout if every reachable block after
        // the entry is entered from a reachable block laid out before it (by
        // induction over the layout: a block's dominator also dominates its
        // earlier predecessor). Only blocks entered from the entry, through
        // blocks laid out in order, mark the blocks they branch to; one
        // marked by none (`e == 0`) is unreachable, and does not count. One
        // marked only from after it (`e == 2`) may be reachable, and fails
        // the test.
        self.dom_order = f
            .layout()
            .iter()
            .skip(1)
            .all(|b| self.entered[b.index()].reach != 2);
        // Overlapping loops merged, in order.
        loops.sort_unstable();
        self.back_edges.clear();
        self.back_edges.extend_from_slice(loops);
        let mut merged = 0;
        for k in 0..loops.len() {
            let (a, b) = loops[k];
            if merged > 0 && a <= loops[merged - 1].1 {
                loops[merged - 1].1 = loops[merged - 1].1.max(b);
            } else {
                loops[merged] = (a, b);
                merged += 1;
            }
        }
        loops.truncate(merged);
        if !self.taken.is_empty() {
            self.take_known(f);
        }
        // Unused loads first, so that addresses are folded only into the
        // loads and stores that make code.
        self.drop_unused(f);
        self.fold_addrs(f);
        self.forward_loads(f);
        self.fold_bit_tests(f);
    }

    /// Takes the use of `c` off each `x & c` that will be a `bt`
    /// (`bit_tests`): one whose result only the next instruction uses, from
    /// the flags. Likewise off each that sets, clears or flips one bit
    /// (`changed_bit`). A constant with no other use makes no code. A test of
    /// the bit that a value `n` says, `(a >> n) & 1`, is a `bt` too, and the
    /// shift makes no code (`shifted_bit`).
    ///
    /// Also finds the branches on two compares joined that take two jumps
    /// (`split::find`). The bools are then in the flags only.
    fn fold_bit_tests(&mut self, f: &Function) {
        self.splits.clear();
        for at in 0..self.bit_tests.len() {
            let (b, k) = self.bit_tests[at];
            let insts = &f.block_insts(b)[k as usize..];
            let InstData::Binary { op, args: [x, y] } = *f.inst(insts[0]) else {
                continue;
            };
            if f.value_type(x) == Type::I8
                && let &[.., last] = insts
                && let InstData::Brif { cond, .. } = *f.inst(last)
                && cond == f.inst_results(insts[0])[0]
                && let Some(s) = split::find(
                    f,
                    b,
                    |i| !self.no_code[i.index()],
                    |v| self.span[v.index()].uses,
                    |b| self.entered[b.index()].count.into(),
                )
            {
                for i in [s.first, s.second, s.join] {
                    self.span[f.inst_results(i)[0].index()].uses = 0;
                }
                self.entered[b.index()].split = true;
                self.splits.push((b, s));
                continue;
            }
            if op == BinaryOp::Umulhi {
                // Its constant is made in `rax`, and needs no register.
                if !self.no_code[insts[0].index()] {
                    self.drop_constant(f, y);
                }
                continue;
            }
            let (x, y) = self.mask_last(f, x, y);
            let r = f.inst_results(insts[0])[0];
            if self.no_code[insts[0].index()] || x == y || self.konst[x.index()].is_some() {
                continue;
            }
            let next = insts[1..]
                .iter()
                .enumerate()
                .find(|(_, i)| !self.no_code[i.index()]);
            let in_flags = next.is_some_and(|(j, &i)| {
                let next_ord = self.block_start[b.index()] + k + 2 + j as u32;
                let Span { home, last, .. } = self.span[r.index()];
                home < SHARED
                    && last == next_ord
                    && match *f.inst(i) {
                        InstData::Brif { cond, .. } => cond == r,
                        InstData::Select { cond, .. } => cond == r,
                        InstData::Icmp {
                            cc: IntCC::Eq | IntCC::Ne,
                            args: [t, z],
                        } => t == r && self.konst[z.index()] == Some(0),
                        _ => false,
                    }
            });
            let in_flags = op == BinaryOp::Band && in_flags && self.span[r.index()].uses == 1;
            if in_flags
                && self.konst[y.index()] == Some(1)
                && let Some((shift, a, n)) = shifted_bit(f, x)
                && !self.no_code[shift.index()]
                && self.konst[n.index()].is_none()
                && self.span[x.index()].uses == 1
                && self.span[x.index()].home < SHARED
            {
                // `(a >> n) & 1`: a `bt` reads `a` and `n` here instead.
                self.no_code[shift.index()] = true;
                self.span[x.index()].uses = 0;
                let ord = self.block_start[b.index()] + k + 1;
                self.span[a.index()].reach(ord);
                self.span[n.index()].reach(ord);
                continue;
            }
            let y = if in_flags {
                high_bit(f, y).is_some().then_some(y)
            } else {
                self.changed_bit(f, op, x, y).map(|(_, y, ..)| y)
            };
            if let Some(y) = y {
                self.drop_constant(f, y);
            }
        }
    }

    /// One use fewer of `y`, a constant that the code for the use holds itself:
    /// none is made where that was the last.
    fn drop_constant(&mut self, f: &Function, y: Value) {
        self.span[y.index()].uses -= 1;
        if self.span[y.index()].uses == 0
            && let ValueDef::Result(c, 0) = f.value_def(y)
        {
            self.no_code[c.index()] = true;
        }
    }

    /// Emits the instructions of `block`, where the `next` block follows.
    fn block_code(
        &mut self,
        func: &Function,
        block: Block,
        next: Option<Block>,
        out: &mut CompiledFunction,
    ) -> Result<(), Error> {
        self.block = Some(block);
        self.ord = self.block_start[block.index()] + 1; // the block's start
        self.split = NO_SPLIT;
        if self.entered[block.index()].split {
            self.split = self.split_of(block);
        }
        let mut last_loc = self.starts.last().map(|s| s.1);
        for (k, &inst) in func.block_insts(block).iter().enumerate() {
            self.pos = k;
            if self.no_code[inst.index()] {
                // A constant that needs no code (`konst`), or nothing uses it.
                // `rax` and the flags stay as they are.
                if self.slot_xmms != 0 {
                    self.forget_written(func, inst);
                }
                self.ord += 1;
                continue;
            }
            // A new span where the source location changes: neighbours
            // with the same one would be merged anyway.
            let loc = func.srcloc(inst);
            if last_loc != Some(loc) {
                last_loc = Some(loc);
                self.starts.push((self.asm.pos() as u32, loc));
            }
            if self.skip == Some(inst) {
                self.skip = None;
            } else {
                self.inst(func, inst, next, out)?;
            }
            if self.slot_xmms != 0 {
                self.forget_written(func, inst);
            }
            self.ord += 1;
        }
        Ok(())
    }

    /// The number of the branch that ends `block` in `splits`, which are in the
    /// order of the layout.
    #[inline(never)]
    fn split_of(&self, block: Block) -> usize {
        let start = |b: Block| self.block_start[b.index()];
        (self.splits).partition_point(|s| start(s.0) < start(block))
    }

    /// The block that a jump to `to` goes back to, if that is the head of a
    /// loop that does little but test whether to go on: its code then goes
    /// here again in place of the jump, so that a round of the loop takes one
    /// branch, not two. (The registers are as they are at the head, so the
    /// same code does the same.) Not from a cold block, as that is rare.
    fn small_head(&self, f: &Function, to: Block) -> Option<Block> {
        let head = self.goto[to.index()];
        let here = self.block_start[self.block.expect("in a block").index()];
        (!self.cold && self.block_start[head.index()] <= here && self.copied(f, head))
            .then_some(head)
    }

    /// Whether the code of `block` may go in place of jumps back to it: what
    /// follows it is then reached from there too.
    fn copied(&self, f: &Function, block: Block) -> bool {
        self.entered[block.index()].back_jump && self.small(f, block)
    }

    /// Whether `block` does little but test which way to go on.
    fn small(&self, f: &Function, block: Block) -> bool {
        let mut n = 0;
        for &i in f.block_insts(block) {
            if self.no_code[i.index()] {
                continue;
            }
            n += 1;
            match f.inst(i) {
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

    /// Fills `goto`: a branch to a block whose only code is a `jump` to
    /// another, with no parameters or arguments, goes to that one, whose label
    /// the block gets. Nothing then goes to the block, which is left out.
    fn thread_jumps(&mut self, f: &Function) {
        self.goto.clear();
        self.goto.extend((0..f.num_blocks()).map(Block::new));
        let forward = |me: &Self, b: Block| -> Option<Block> {
            let (&last, before) = f.block_insts(b).split_last()?;
            match f.inst(last) {
                InstData::Jump { dest }
                    if dest.args.is_empty()
                        && f.block_params(b).is_empty()
                        && before.iter().all(|i| me.no_code[i.index()])
                        && !f.is_entry(b) =>
                {
                    Some(dest.block)
                }
                _ => None,
            }
        };
        for &b in f.layout() {
            let mut to = b;
            // A few steps. At the end of a longer chain, or in a cycle of such
            // blocks, the block stays as it is.
            for _ in 0..4 {
                match forward(self, to) {
                    Some(on) => to = on,
                    None => {
                        if to != b && self.block_start[to.index()] < self.block_start[b.index()] {
                            self.entered[to.index()].back_branch = true;
                        }
                        self.goto[b.index()] = to;
                        self.labels[b.index()] = self.labels[to.index()];
                        break;
                    }
                }
            }
        }
        for (_, s) in &self.splits {
            if let Some(b) = s.past {
                self.goto[b.index()] = s.to;
            }
        }
    }

    /// Forwards private whole-width stack stores to loads in the same block or
    /// along single-predecessor fall-through chains, for slots with fewer than 4
    /// uses (leaving hotter slots to `choose_var_regs`).
    fn forward_loads(&mut self, f: &Function) {
        let n_slots = f.num_stack_slots();
        if n_slots == 0
            || !(0..n_slots).any(|k| {
                let u = self.slot_uses[k];
                u != u32::MAX && u < 4 && self.slot_reads[k] > 0
            })
        {
            return;
        }
        self.fwd_load.resize(f.num_insts(), UNSEEN);
        refill(&mut self.slot_val, n_slots, None);
        refill(&mut self.slot_fwd, n_slots, 0);
        self.fwd_stores.clear();
        let mut prev_targets: [Option<Block>; 2] = [None, None];
        for &b in f.layout() {
            let carry = !f.is_entry(b)
                && self.entered[b.index()].count == 1
                && (prev_targets[0] == Some(b) || prev_targets[1] == Some(b));
            if !carry {
                self.slot_val.fill(None);
            }
            let insts = f.block_insts(b);
            let bs = self.block_start[b.index()];
            for (pos, &inst) in insts.iter().enumerate() {
                if self.no_code[inst.index()] {
                    continue;
                }
                match *f.inst(inst) {
                    InstData::StackStore {
                        slot,
                        value,
                        offset: 0,
                    } => {
                        let k = slot.index();
                        let u = self.slot_uses[k];
                        if u != u32::MAX && u < 4 && self.slot_reads[k] > 0 {
                            self.slot_val[k] = Some(value);
                            self.fwd_stores.push((inst, k as u32));
                        }
                    }
                    InstData::StackLoad {
                        slot, offset: 0, ..
                    } => {
                        let k = slot.index();
                        let u = self.slot_uses[k];
                        if u != u32::MAX
                            && u < 4
                            && self.slot_reads[k] > 0
                            && let Some(v) = self.slot_val[k]
                        {
                            let ord = bs + 1 + pos as u32;
                            self.fwd_load[inst.index()] = v.index() as u32;
                            self.slot_fwd[k] += 1;
                            self.span[v.index()].uses += 1;
                            self.span[v.index()].reach(ord);
                            if self.span[v.index()].home != b.index() as u32 {
                                self.span[v.index()].home = SHARED;
                            }
                        }
                    }
                    _ => {}
                }
            }
            prev_targets = match insts.last().map(|&i| f.inst(i)) {
                Some(InstData::Jump { dest }) => [Some(dest.block), None],
                Some(InstData::Brif {
                    then_dest,
                    else_dest,
                    ..
                }) => [Some(then_dest.block), Some(else_dest.block)],
                _ => [None, None],
            };
        }
        for &(st, k) in &self.fwd_stores {
            let k = k as usize;
            if self.slot_fwd[k] > 0 && self.slot_fwd[k] == self.slot_reads[k] {
                self.no_code[st.index()] = true;
            }
        }
        for k in 0..n_slots {
            if self.slot_fwd[k] > 0 && self.slot_fwd[k] == self.slot_reads[k] {
                self.slot_reads[k] = 0;
            }
        }
    }

    /// Folds single-use `iadd` (and optional `ishl`/`imul` by 2, 4, or 8)
    /// into a `Load` or `Store` in the same block, marking the address
    /// instructions `no_code` and extending their operands' lifetimes to the
    /// memory instruction.
    fn fold_addrs(&mut self, f: &Function) {
        for n in 0..self.addr_insts.len() {
            let (mem_inst, mem_ord) = self.addr_insts[n];
            if self.no_code[mem_inst.index()] {
                continue;
            }
            let addr = match *f.inst(mem_inst) {
                InstData::Load { addr, .. } | InstData::Store { addr, .. } => addr,
                _ => continue,
            };
            if self.span[addr.index()].uses == 0
                || self.span[addr.index()].home >= SHARED
                || self.span[addr.index()].first >= mem_ord
                || self.konst[addr.index()].is_some()
            {
                continue;
            }
            let ValueDef::Result(ai, 0) = f.value_def(addr) else {
                continue;
            };
            if self.no_code[ai.index()] {
                continue;
            }
            let InstData::Binary {
                op: BinaryOp::Iadd,
                args: [a, b],
            } = *f.inst(ai)
            else {
                continue;
            };
            // Case 1: `base + const` folded into `[base + (c + offset)]`, at
            // every use if each is the address of a load or store (they
            // are in its block, so among the next in `addr_insts`).
            if let Some((base, c)) = match (self.konst[a.index()], self.konst[b.index()]) {
                (None, Some(c)) => Some((a, c)),
                (Some(c), None) => Some((b, c)),
                _ => None,
            } {
                let last = self.span[addr.index()].last;
                let mut left = self.span[addr.index()].uses;
                for &(i, o) in &self.addr_insts[n..] {
                    if o > last {
                        break;
                    }
                    if !self.no_code[i.index()]
                        && let InstData::Load {
                            addr: x, offset, ..
                        }
                        | InstData::Store {
                            addr: x, offset, ..
                        } = *f.inst(i)
                        && x == addr
                        && c.checked_add(offset).is_some()
                    {
                        left -= 1;
                    }
                }
                if left == 0 {
                    self.no_code[ai.index()] = true;
                    self.span[addr.index()].uses = 0;
                    self.span[base.index()].reach(last);
                }
                continue;
            }
            if self.span[addr.index()].uses != 1 {
                continue;
            }
            if self.konst[a.index()].is_some() || self.konst[b.index()].is_some() {
                continue;
            }
            // Case 2: `base + (idx << 1|2|3)` or `base + idx` into `[base + idx*scale + offset]`.
            let scaled = |v: Value| -> Option<(Inst, Value)> {
                if self.span[v.index()].uses != 1
                    || self.span[v.index()].home >= SHARED
                    || self.konst[v.index()].is_some()
                {
                    return None;
                }
                let ValueDef::Result(si, 0) = f.value_def(v) else {
                    return None;
                };
                if self.no_code[si.index()] {
                    return None;
                }
                let (idx, _) = scale_of(f, &self.konst, si)?;
                Some((si, idx))
            };
            let (base, idx, scale_inst) = if let Some((si, idx)) = scaled(b) {
                (a, idx, Some((b, si)))
            } else if let Some((si, idx)) = scaled(a) {
                (b, idx, Some((a, si)))
            } else {
                (a, b, None)
            };
            self.no_code[ai.index()] = true;
            self.span[addr.index()].uses = 0;
            if let Some((sv, si)) = scale_inst {
                self.no_code[si.index()] = true;
                self.span[sv.index()].uses = 0;
            }
            self.span[base.index()].reach(mem_ord);
            self.span[idx.index()].reach(mem_ord);
        }
    }

    /// Marks the instructions whose results nothing uses, and which do nothing
    /// else, as making no code. The last first, as one may leave an earlier
    /// one's result unused.
    fn drop_unused(&mut self, f: &Function) {
        // A store into a slot nothing reads (a variable set but never used) is
        // no use of its value either; dropping a read of a slot may leave
        // another slot's stores so, until none is.
        self.drop_unused_values(f);
        while self.drop_unread_stores() {
            self.drop_unused_values(f);
        }
    }

    /// Takes a use off each value stored into a slot nothing reads
    /// (`write_only`): such a store makes no code. Gives whether there were
    /// any such slots not done before.
    fn drop_unread_stores(&mut self) -> bool {
        let mut any = false;
        for k in 0..self.unread.len() {
            if self.unread[k] == 0 && self.write_only(StackSlot::new(k)) {
                self.unread[k] = 2;
                any = true;
            }
        }
        if any {
            for &(_, slot, value) in &self.slot_stores {
                if self.unread[slot as usize] == 2 {
                    self.span[value.index()].uses -= 1;
                }
            }
            for u in &mut self.unread {
                *u = (*u).min(1);
            }
        }
        any
    }

    /// The values nothing uses, from the last: their instructions make no
    /// code where they do nothing else.
    fn drop_unused_values(&mut self, f: &Function) {
        for &v in self.order.iter().rev() {
            if self.span[v as usize].uses != 0 {
                continue;
            }
            let ValueDef::Result(inst, 0) = f.value_def(Value::new(v as usize)) else {
                continue;
            };
            if self.no_code[inst.index()] {
                continue;
            }
            let pure = match *f.inst(inst) {
                InstData::Iconst { .. }
                | InstData::F64const { .. }
                | InstData::Unary { .. }
                | InstData::Convert { .. }
                | InstData::Icmp { .. }
                | InstData::Fcmp { .. }
                | InstData::Select { .. }
                | InstData::StackAddr { .. }
                | InstData::StackLoad { .. }
                | InstData::GetFramePointer
                | InstData::IsLinked { .. }
                | InstData::GetStackPointer => true,
                // A division may trap.
                InstData::Binary { op, .. } => !matches!(
                    op,
                    BinaryOp::Sdiv | BinaryOp::Srem | BinaryOp::Udiv | BinaryOp::Urem
                ),
                InstData::Overflow { .. } => self.span[f.inst_results(inst)[1].index()].uses == 0,
                // Memory the front end promises is there, or not read.
                InstData::Load { notrap, .. } => notrap || self.forwarded(inst).is_some(),
                _ => false,
            };
            if pure {
                self.no_code[inst.index()] = true;
                if let InstData::StackLoad { slot, .. } = *f.inst(inst) {
                    self.slot_reads[slot.index()] -= 1;
                }
                if let Some(v) = self.forwarded(inst) {
                    // (It does not read its address: `take_known`.)
                    self.span[v.index()].uses -= 1;
                    continue;
                }
                // (A load from a stack slot's address, folded into
                // `[rbp + disp]`, did not count the address as a use.)
                if let InstData::Load { addr, offset, .. } = *f.inst(inst)
                    && stack_addr_fold(f, addr, offset).is_some()
                {
                    continue;
                }
                let span = &mut self.span;
                for_each_operand(f, inst, |x| span[x.index()].uses -= 1);
            }
        }
    }

    /// Puts the result of a load of a variable that lives in a register in that
    /// same register, with no code, if it is used only in its block and nothing
    /// writes the variable before its last use.
    /// Each such load is a read of the variable at the result's last use
    /// too (`alias_reads`), so the register is kept over calls till then.
    fn alias_variables(&mut self) {
        self.alias_reads.clear();
        if self.var_mask == 0 && self.var_xmms == 0 {
            return;
        }
        for &(inst, v, slot, ord) in &self.slot_loads {
            let (g, x) = (self.var_reg[slot as usize], self.var_xreg[slot as usize]);
            let Span { last, home, .. } = self.span[v.index()];
            if g == x || home >= SHARED || self.span[v.index()].slot_only {
                continue;
            }
            let after = self.slot_stores.partition_point(|&(at, ..)| at <= ord);
            let written = self.slot_stores[after..]
                .iter()
                .take_while(|&&(at, ..)| at < last)
                .any(|&(_, s, _)| s == slot);
            if !written {
                self.reg[v.index()] = g;
                self.xreg[v.index()] = x;
                self.no_code[inst.index()] = true;
                self.alias_reads.push((last, self.var_bit[slot as usize]));
            }
        }
        self.alias_reads.sort_unstable_by_key(|&(at, _)| at);
    }

    /// Puts a value whose last use is a store to a variable in a register
    /// in that register, so that it is computed there and the store needs
    /// no code: when the value is made by an instruction in the store's
    /// block, and from there to the store nothing reads the variable (a
    /// load, or a load aliased to its register whose result is still
    /// live), writes it, or calls. No operand of an instruction is in a
    /// variable's register but such aliased results, so the instruction
    /// may write its result before it has read its operands, as others do.
    /// A parameter of the function stored first thing arrives there.
    fn compute_into_vars(&mut self, f: &Function) {
        if self.var_mask == 0 && self.var_xmms == 0 {
            return;
        }
        for i in 0..self.slot_stores.len() {
            let (at, slot, v) = self.slot_stores[i];
            let (g, x) = (self.var_reg[slot as usize], self.var_xreg[slot as usize]);
            if g == x || self.konst[v.index()].is_some() || self.span[v.index()].slot_only {
                continue;
            }
            let Span {
                first, last, home, ..
            } = self.span[v.index()];
            // An entry's parameter is made by the prologue, which moves it
            // from the register it arrives in, after zeroing the variables.
            let home = match f.value_def(v) {
                ValueDef::Result(def, _) if first < at && !self.no_code[def.index()] => home,
                // (It may be met before its entry, in a block only that entry
                // leads to; stores there are not looked for.)
                ValueDef::Param(b, _)
                    if f.is_entry(b)
                        && first == self.block_start[b.index()]
                        && at.wrapping_sub(self.block_start[b.index()]) as usize
                            <= f.block_insts(b).len() =>
                {
                    b.index() as u32
                }
                _ => continue,
            };
            if home >= SHARED || last != at {
                continue;
            }
            if self.reg[v.index()] != NO_REG || self.xreg[v.index()] != NO_REG {
                continue;
            }
            let call = |calls: &[u32]| {
                let k = calls.partition_point(|&c| c < first);
                calls.get(k).is_some_and(|&c| c < at)
            };
            if call(&self.calls) || call(&self.try_calls) {
                continue;
            }
            let j = self.slot_stores.partition_point(|&(o, ..)| o <= first);
            if self.slot_stores[j..i].iter().any(|&(_, s, _)| s == slot) {
                continue;
            }
            // Loads of the variable from the start of the block to the store.
            let start = self.block_start[home as usize];
            let j = self.slot_loads.partition_point(|&(.., o)| o < start);
            let read = self.slot_loads[j..]
                .iter()
                .take_while(|&&(.., o)| o < at)
                .any(|&(load, r, s, o)| {
                    s == slot
                        && (o >= first
                            || self.no_code[load.index()] && self.span[r.index()].last >= first)
                });
            if !read {
                self.reg[v.index()] = g;
                self.xreg[v.index()] = x;
            }
        }
    }

    /// Finds the values to compute in the place of a block parameter: those
    /// whose last use is to be passed for it at the end of the block they are
    /// in, as `i + 1` is for a loop's `i`. The branch then has no move to
    /// make, and the two take one register. From the value's definition on
    /// the parameter must not be read any more: either nowhere, or, when the
    /// block ends in a jump, which writes the parameter, not in the block.
    /// The instruction that makes the value may read the parameter where it
    /// could take over its register (`dying`).
    fn join_params(&mut self, f: &Function) {
        self.joined.clear();
        if !self.dom_order || self.join_blocks.is_empty() {
            return;
        }
        for n in 0..self.join_blocks.len() {
            let b = self.join_blocks[n];
            if n > 0 && self.join_blocks[n - 1] == b {
                continue;
            }
            let Some(&term) = f.block_insts(b).last() else {
                continue;
            };
            let (edges, always) = match *f.inst(term) {
                InstData::Jump { dest } => ([Some(dest), None], true),
                InstData::Brif {
                    then_dest,
                    else_dest,
                    ..
                } if then_dest.block != else_dest.block => {
                    ([Some(then_dest), Some(else_dest)], false)
                }
                _ => continue,
            };
            let from = self.joined.len();
            // Where the first value is made whose parameter is read after.
            let mut first = u32::MAX;
            for dest in edges.into_iter().flatten() {
                if f.is_entry(dest.block) {
                    continue;
                }
                let params = f.block_params(dest.block);
                for (&v, &p) in f.list(dest.args).iter().zip(params) {
                    let sv = &self.span[v.index()];
                    if sv.home != b.index() as u32 || self.konst[v.index()].is_some() {
                        continue;
                    }
                    let ValueDef::Result(def, _) = f.value_def(v) else {
                        continue;
                    };
                    let sp = &self.span[p.index()];
                    // (Without code: a load that is in its variable's register.)
                    if self.no_code[def.index()]
                        || self.span[v.index()].join != 0
                        || self.span[p.index()].uses == 0
                        // The parameter has its place to itself all along.
                        || sp.lo >= sv.first
                        || sp.hi < sv.last
                        || !self.may_join(f, def, v, p)
                    {
                        continue;
                    }
                    // Around the loops the parameter is live through.
                    let mut read = sp.last_read();
                    if read <= sv.first {
                        let start = self.block_start[dest.block.index()];
                        let mut j = self.back_edges.partition_point(|e| e.0 <= start);
                        while let Some(&(start, end)) = self.back_edges.get(j)
                            && start <= read
                        {
                            read = read.max(end);
                            j += 1;
                        }
                    }
                    if read > sv.first {
                        if !always {
                            continue;
                        }
                        first = first.min(sv.first);
                    }
                    // The parameter's register may be one a call clobbers, as
                    // it is not live there.
                    let call = |calls: &[u32]| {
                        let k = calls.partition_point(|&c| c <= sv.first);
                        calls.get(k).is_some_and(|&c| c < sv.last)
                    };
                    if call(&self.calls) {
                        continue;
                    }
                    self.joined.push((v, p));
                    self.span[v.index()].join = self.joined.len() as u32;
                }
            }
            if first != u32::MAX {
                self.drop_joins(f, b, from, first);
            }
        }
    }

    /// Whether `def` can make `v` in the register of `p`, which no one reads
    /// afterwards: it does not read `p`, or does so before it writes `v`.
    fn may_join(&self, f: &Function, def: Inst, v: Value, p: Value) -> bool {
        let mut reads = false;
        for_each_operand(f, def, |x| reads |= x == p);
        !reads
            || match *f.inst(def) {
                // Made in `rax` and `rdx`.
                InstData::Binary {
                    op:
                        BinaryOp::Sdiv
                        | BinaryOp::Srem
                        | BinaryOp::Udiv
                        | BinaryOp::Urem
                        | BinaryOp::Umulhi,
                    ..
                } => true,
                _ => self.dying(f, v, |x| (x == p).then_some(())).is_some(),
            }
    }

    /// Drops from `joined[from..]` those of block `b` whose parameter is read
    /// in it after the value's definition; none is before `first`.
    fn drop_joins(&mut self, f: &Function, b: Block, from: usize, first: u32) {
        // For the reads, the parameters have their joins too.
        for (k, &(_, p)) in self.joined.iter().enumerate().skip(from) {
            self.span[p.index()].join = k as u32 + 1;
        }
        let mut bad = std::mem::take(&mut self.joins_bad);
        bad.clear();
        let start = self.block_start[b.index()] + 1;
        let skip = (first + 1 - start) as usize;
        for (k, &inst) in f.block_insts(b).iter().enumerate().skip(skip) {
            if self.no_code[inst.index()] {
                continue;
            }
            let ord = start + k as u32;
            let mut read = |x: Value| {
                let k = self.span[x.index()].join;
                if k as usize > from {
                    let (v, p) = self.joined[k as usize - 1];
                    if p == x && ord > self.span[v.index()].first {
                        bad.push(k as usize - 1);
                    }
                }
            };
            if let Some(&fwd) = self.fwd_load.get(inst.index())
                && fwd != UNSEEN
            {
                read(Value::new(fwd as usize));
            }
            match f.inst(inst) {
                InstData::Load { .. }
                | InstData::Store { .. }
                | InstData::Binary {
                    op: BinaryOp::Band, ..
                } => {
                    for_each_operand(f, inst, |x| self.each_read(f, x, 2, &mut read));
                }
                _ => for_each_operand(f, inst, read),
            }
        }
        for &(_, p) in &self.joined[from..] {
            self.span[p.index()].join = 0;
        }
        // (A value may itself be a parameter's, but is never a parameter.)
        for &k in &bad {
            self.span[self.joined[k].0.index()].join = 0;
        }
        self.joins_bad = bad;
    }

    /// Calls `read` for `x`, and for what is read in its place where its
    /// instruction makes no code, being folded into the address of a load or
    /// store (`fold_addrs`) or into a bit test (`fold_bit_tests`).
    fn each_read(&self, f: &Function, x: Value, depth: u32, read: &mut impl FnMut(Value)) {
        read(x);
        if depth > 0
            && self.konst[x.index()].is_none()
            && let ValueDef::Result(def, _) = f.value_def(x)
            && self.no_code[def.index()]
        {
            for_each_operand(f, def, |y| self.each_read(f, y, depth - 1, read));
        }
    }

    /// The register `v` can take over, by `reg`, from a value whose interval
    /// ends where `v`'s starts: an operand the instruction that makes `v` reads
    /// before it writes `v`, or the argument a branch passes for `v`, a block
    /// parameter. Then no move is needed.
    fn dying<R>(&self, f: &Function, v: Value, reg: impl Fn(Value) -> Option<R>) -> Option<R> {
        let inst = match f.value_def(v) {
            ValueDef::Param(..) => {
                let x = self.span[v.index()].hint;
                return (x != UNSEEN).then(|| reg(Value::new(x as usize))).flatten();
            }
            ValueDef::Result(inst, 0) => inst,
            ValueDef::Result(..) => return None,
        };
        match *f.inst(inst) {
            InstData::StackLoad { .. } => self.forwarded(inst).and_then(reg),
            InstData::Load { .. } if let Some(v) = self.forwarded(inst) => reg(v),
            InstData::Binary { op, args: [x, y] } => {
                if op.is_float() {
                    // `y` is read after `x` is in the result's register.
                    return reg(x);
                }
                match op {
                    // By a constant, the dividend is read last by the `sub`
                    // that makes the remainder, and its register is not
                    // written before (`divide_by_const`).
                    BinaryOp::Srem | BinaryOp::Urem
                        if self.konst[y.index()].is_some_and(|c| c != 0) =>
                    {
                        reg(x)
                    }
                    BinaryOp::Sdiv | BinaryOp::Srem | BinaryOp::Udiv | BinaryOp::Urem => None,
                    // Both are read before the result's register is written.
                    BinaryOp::Umulhi => reg(x).or_else(|| reg(y)),
                    _ => reg(x).or_else(|| if commutes(op) { reg(y) } else { None }),
                }
            }
            InstData::Overflow { op, args: [x, y] } => match op {
                OverflowOp::Ssub => reg(x),
                _ => reg(x).or_else(|| reg(y)),
            },
            InstData::Unary {
                op: UnaryOp::Ineg | UnaryOp::Bnot | UnaryOp::Fneg | UnaryOp::Fabs,
                arg: x,
            }
            | InstData::Convert {
                op: ConvertOp::Uextend | ConvertOp::Sextend | ConvertOp::Ireduce,
                arg: x,
                ..
            }
            | InstData::Load { addr: x, .. }
            | InstData::Select { args: [x, _], .. } => reg(x),
            _ => None,
        }
    }

    /// The operands of `x op y`, which may be swapped, in the order that puts
    /// the one that has register `d` first.
    fn ordered(&self, d: Gpr, x: Value, y: Value) -> (Value, Value) {
        if x != y && self.reg_of(y) == Some(d) && self.konst[y.index()].is_none() {
            (y, x)
        } else {
            (x, y)
        }
    }

    /// Gives each value a place: none if it is a constant without one
    /// (`konst`); a register if it is an integer and one is free over its
    /// interval; else a slot. This is linear scan (Poletto and Sarkar) over the
    /// whole function. A value's interval runs from the first to the last
    /// position, in layout order, that defines, reads or (for a block
    /// parameter) writes it, widened over loops for a value met in several
    /// blocks:
    ///
    /// - If every block comes after its dominators in the layout
    ///   (`dom_order`), a value defined in a loop is not live around that
    ///   loop: from its header, every path to a use passes the definition. So
    ///   only the loops that start after the value is first met (one per back
    ///   edge, `back_edges`) and overlap its interval extend it to their ends.
    /// - Otherwise a use may come before the definition in the layout, and
    ///   the value is widened to the whole of any loop it overlaps (`loops`,
    ///   merged): it may be live around the loop, and before its definition.
    ///
    /// Values are taken in the order the prepass first met them, so no sort
    /// is needed. That ignores how far the second kind of widening moves a
    /// start, which is sound: two values that overlap the same loop both get
    /// its end, so they never share a place. The widened start only matters
    /// for which calls an interval contains. A value that finds no register free takes the one
    /// of the interval that ends last, if that ends after its own, and that
    /// interval moves to a slot. A value live across a call takes a register
    /// the callee keeps (`CALLEE_SAVED`), which the function then saves; one
    /// live across a `try_call` a slot, as the landing pad is reached with
    /// every register clobbered. Slots are given by a second scan over the
    /// values left without a register, each slot reused once its interval
    /// ends. Gives the size of the slots' area.
    fn place_values(&mut self, f: &Function) -> i64 {
        let n = f.num_values();
        refill(&mut self.disp, n, 0);
        refill(&mut self.reg, n, NO_REG);
        refill(&mut self.xreg, n, NO_REG);
        self.alias_variables();
        self.compute_into_vars(f);
        // Intervals. A value met in one block only lives from its definition
        // to its last use there, and is not live across any branch.
        self.early.clear();
        let mut next_loop = 0;
        for &v in &self.order {
            let v = v as usize;
            let Span {
                first, last, home, ..
            } = self.span[v];
            let (mut lo, mut hi) = (first, last);
            let shared = home == SHARED && self.konst[v].is_none();
            if shared && self.dom_order {
                let back = &self.back_edges;
                let mut j = back.partition_point(|&(start, _)| start <= first);
                while let Some(&(start, end)) = back.get(j)
                    && start <= hi
                {
                    hi = hi.max(end);
                    j += 1;
                }
            } else if shared {
                // The first loop that ends at or after `first`.
                while self
                    .loops
                    .get(next_loop)
                    .is_some_and(|&(_, end)| end < first)
                {
                    next_loop += 1;
                }
                if let Some(&(start, _)) = self.loops.get(next_loop)
                    && start <= hi
                {
                    lo = lo.min(start);
                    let j = self.loops.partition_point(|&(start, _)| start <= hi);
                    hi = hi.max(self.loops[j - 1].1);
                }
            }
            self.span[v].lo = lo;
            self.span[v].hi = hi;
            if lo < first {
                self.early.push(v as u32);
            }
        }
        self.join_params(f);
        self.place_returned(f);
        // The frame and stack pointers are in their own registers throughout.
        for &i in &self.pointers {
            let r = f.inst_results(i)[0];
            match f.inst(i) {
                InstData::GetFramePointer if self.no_rbp => {}
                InstData::GetFramePointer => self.reg[r.index()] = RBP.0,
                _ => self.reg[r.index()] = RSP.0,
            }
        }
        // Values by where their intervals start: the few that start before
        // they are first met, sorted, merged into the rest.
        let order = if self.early.is_empty() {
            std::mem::take(&mut self.order)
        } else {
            let span = &self.span;
            self.early.sort_unstable_by_key(|&v| span[v as usize].lo);
            let mut sorted = std::mem::take(&mut self.sorted);
            sorted.clear();
            let mut e = self.early.iter().peekable();
            for &v in &self.order {
                let start = span[v as usize].lo;
                while let Some(&&w) = e.peek()
                    && span[w as usize].lo <= start
                {
                    sorted.push(w);
                    e.next();
                }
                if start == span[v as usize].first {
                    sorted.push(v);
                }
            }
            sorted.extend(e);
            sorted
        };
        // Registers for values, and what holds each: (interval's end, value).
        // The callee-saved ones are `REGS[2..7]`; `REGS[7..11]` are argument
        // registers, for values that no call or atomic meets (`clobbers`);
        // `REGS[11]` is `rdx`, also excluded across `rdx_clobbers`.
        const REGS: [Gpr; 12] = [R10, R11, RBX, R12, R13, R14, R15, RSI, RDI, R8, R9, RDX];
        const CALLEE_SAVED_BITS: u16 = 0x7c;
        // A register's place in `REGS`, by its number.
        const REG_NUMBER: [usize; 16] = [0, 0, 11, 2, 0, 0, 7, 8, 9, 10, 0, 1, 3, 4, 5, 6];
        // What each register holds: the end of its interval and its value.
        // `free` has a bit for each register that holds nothing and is not
        // kept for a variable; `held` for each that holds a value.
        let mut end = [0u32; 12];
        let mut owner = [Value::new(0); 12];
        let mut free: u16 = 0xfff & !u16::from(self.var_mask);
        let mut held: u16 = 0;
        // The end of the interval in `held` that ends first: none ends before.
        let mut soonest = u32::MAX;
        let mut used = 0u16;
        // Every entry's parameters, which arrive in the argument registers.
        let entry_param =
            |v: Value| matches!(f.value_def(v), ValueDef::Param(b, _) if f.is_entry(b));
        // The pinned parameters have `rbx` (`REGS[2]`) and `r15` (`REGS[6]`) to
        // themselves.
        self.pinned_kept = f.signature.call_conv == CallConv::Pinned;
        self.pinned = f.pinned_values().map(|p| {
            p.filter(|&p| {
                f.value_type(p).is_int() && (self.pinned_kept || self.span[p.index()].uses > 0)
            })
        });
        for (k, p) in self.pinned.into_iter().enumerate() {
            let bit = 1 << [2, 6][k];
            if let Some(p) = p {
                self.reg[p.index()] = PINS[k].0;
                used |= bit;
            }
            if p.is_some() || self.sets_pins {
                free &= !bit;
            }
        }
        if self.visited.len() < f.num_blocks() {
            self.visited.resize(f.num_blocks(), 0);
        }
        // The first call after the current value's start, as values come in
        // the order of their starts.
        let mut next_call = 0;
        // Likewise the first of `try_calls` and `clobbers` after it, and the
        // first of `rdx_clobbers` at it or after.
        let (mut next_try, mut next_clobber, mut next_rdx) = (0, 0, 0);
        let mut unplaced = std::mem::take(&mut self.unplaced);
        unplaced.clear();
        self.evicted.clear();
        // Doubles live in `xmm8` up to the first `xmm` variables keep, when no
        // call comes inside their interval: a call clobbers every `xmm`. The
        // others, `xmm0` to `xmm7`, carry arguments and are scratch.
        let xmms = 8 - usize::from(self.var_xmms);
        let mut x_end = [0u32; 8];
        let mut x_owner = [Value::new(0); 8];
        let mut x_free: u8 = ((1u16 << xmms) - 1) as u8;
        let mut x_held: u8 = 0;
        // Where each register's value took it over from an operand (`dying`),
        // which is read there: it cannot be taken from it at that position.
        let mut taken = [UNSEEN; 12];
        let mut x_taken = [UNSEEN; 8];
        for &v in &order {
            let v = Value::new(v as usize);
            // It goes where its parameter is, which comes before it: if that
            // is a register. (A value in a slot would be read back from it.)
            if !self.joined.is_empty()
                && let join = self.span[v.index()].join
                && join != 0
            {
                let p = self.joined[join as usize - 1].1;
                if self.reg[p.index()] != NO_REG || self.xreg[p.index()] != NO_REG {
                    continue;
                }
                self.span[v.index()].join = 0;
            }
            // Never used, a constant, or already in a register: the pinned
            // parameter, the frame and stack pointers, and what
            // `alias_variables` placed.
            if self.span[v.index()].uses == 0
                || self.konst[v.index()].is_some()
                || self.reg[v.index()] != NO_REG
                || self.xreg[v.index()] != NO_REG
            {
                continue;
            }
            let Span { lo, hi, .. } = self.span[v.index()];
            if soonest < lo {
                soonest = u32::MAX;
                let mut h = held;
                while h != 0 {
                    let r = h.trailing_zeros() as usize;
                    h &= h - 1;
                    if end[r] < lo {
                        held &= !(1 << r);
                        free |= 1 << r;
                    } else {
                        soonest = soonest.min(end[r]);
                    }
                }
            }
            while self.calls.get(next_call).is_some_and(|&c| c <= lo) {
                next_call += 1;
            }
            while self.try_calls.get(next_try).is_some_and(|&c| c <= lo) {
                next_try += 1;
            }
            while self.clobbers.get(next_clobber).is_some_and(|&c| c <= lo) {
                next_clobber += 1;
            }
            while self.rdx_clobbers.get(next_rdx).is_some_and(|&c| c < lo) {
                next_rdx += 1;
            }
            let mut crosses = self.calls.get(next_call).is_some_and(|&c| c < hi);
            let mut crosses_try = self.try_calls.get(next_try).is_some_and(|&c| c < hi);
            let clobber = self.clobbers.get(next_clobber).copied().unwrap_or(UNSEEN);
            let rdx_clobbered = self.rdx_clobbers.get(next_rdx).is_some_and(|&c| c <= hi);
            // The interval may hold calls on ways where the value is not
            // needed any more. (Not a `try_call`: it is not in `calls`.)
            if crosses
                && !self.span[v.index()].slot_only
                && !self.live_across_calls(f, v, next_call, (lo, hi))
            {
                crosses = false;
                crosses_try = crosses_try && self.holds_try_call(lo, hi);
            }
            if self.span[v.index()].slot_only
                || crosses_try
                || f.value_type(v) == Type::F64 && crosses
            {
                unplaced.push(v.index() as u32);
                continue;
            }
            if f.value_type(v) == Type::F64 {
                // As for integers below, over the `xmm` registers.
                let mut h = x_held;
                while h != 0 {
                    let k = h.trailing_zeros() as usize;
                    h &= h - 1;
                    if x_end[k] < lo {
                        x_held &= !(1 << k);
                        x_free |= 1 << k;
                    }
                }
                let k = if let Some(k) = self.dying(f, v, |x| {
                    let k = usize::from(self.xreg[x.index()].wrapping_sub(8));
                    (k < 8 && x_held & (1 << k) != 0 && x_owner[k] == x && x_end[k] == lo)
                        .then_some(k)
                }) {
                    x_taken[k] = lo;
                    k
                } else if x_free != 0 {
                    let k = x_free.trailing_zeros() as usize;
                    x_free &= !(1 << k);
                    k
                } else {
                    let mut h = x_held;
                    let v_w = self.spill_weight(v);
                    let (mut k, mut best_w, mut last) = (0, u32::MAX, 0);
                    while h != 0 {
                        let j = h.trailing_zeros() as usize;
                        h &= h - 1;
                        if x_taken[j] == lo {
                            continue;
                        }
                        let w = self.spill_weight(x_owner[j]);
                        if w < best_w || (w == best_w && x_end[j] >= last) {
                            (k, best_w, last) = (j, w, x_end[j]);
                        }
                    }
                    if best_w > v_w || (best_w == v_w && last <= hi) {
                        unplaced.push(v.index() as u32);
                        continue;
                    }
                    let other = x_owner[k];
                    self.xreg[other.index()] = NO_REG;
                    self.evicted.push(other.index() as u32);
                    k
                };
                x_held |= 1 << k;
                x_end[k] = hi;
                x_owner[k] = v;
                self.xreg[v.index()] = 8 + k as u8;
                continue;
            }
            let mut arrives = NO_REG;
            // Callee-saved registers only (`REGS[2..7]`) across a call; the
            // argument registers where nothing writes them over the whole
            // interval, its end included (a call's arguments), and not for
            // the parameters, which arrive in them, but their own. `rdx` is
            // also kept out where `rdx_clobbers` meets the interval.
            let allowed: u16 = if crosses {
                CALLEE_SAVED_BITS
            } else if clobber <= hi || entry_param(v) {
                // (An entry's parameter, if nothing writes argument registers
                // before its end: `arrives` checks, this is quicker.)
                if clobber >= hi {
                    arrives = self.arrives(f, v, clobber, rdx_clobbered);
                }
                0x7f | 1u16.checked_shl(u32::from(arrives)).unwrap_or(0)
            } else if rdx_clobbered {
                0x7ff
            } else {
                0xfff
            };
            // Ones the prologue need not save first.
            let cheap = free & allowed & !CALLEE_SAVED_BITS;
            let dying = if soonest == lo {
                self.dying(f, v, |x| {
                    // Any register outside `REGS` (or `NO_REG`) maps to a slot
                    // in `REG_NUMBER` whose `owner` cannot be `x`.
                    let r = REG_NUMBER[usize::from(self.reg[x.index()] & 15)];
                    (owner[r] == x && end[r] == lo && allowed & held & (1 << r) != 0).then_some(r)
                })
            } else {
                None
            };
            let (hint_r, hint_ord) = self.span[v.index()].arg_hint;
            let call_arg_reg = if hint_r != NO_REG
                && hint_ord == hi
                && !crosses
                && clobber >= hi
                && (hint_r != 11 || !rdx_clobbered)
                && !entry_param(v)
                && free & (1 << hint_r) != 0
            {
                Some(usize::from(hint_r))
            } else {
                None
            };
            let r = if let Some(r) = dying {
                taken[r] = lo;
                r
            } else if arrives != NO_REG && free & (1 << arrives) != 0 {
                let r = usize::from(arrives);
                free &= !(1 << r);
                r
            } else if let Some(r) = call_arg_reg {
                free &= !(1 << r);
                r
            } else if cheap != 0 {
                let r = cheap.trailing_zeros() as usize;
                free &= !(1 << r);
                r
            } else if free & allowed != 0 {
                let r = (free & allowed).trailing_zeros() as usize;
                free &= !(1 << r);
                r
            } else {
                // Evict the lowest-weight held value (breaking ties by furthest
                // end), if it is colder than `v` or equal-weight and ends later.
                let mut h = held & allowed;
                if h == 0 {
                    unplaced.push(v.index() as u32);
                    continue;
                }
                let v_w = self.spill_weight(v);
                let mut r = 0;
                let mut best_w = u32::MAX;
                let mut last = 0;
                while h != 0 {
                    let k = h.trailing_zeros() as usize;
                    h &= h - 1;
                    if taken[k] == lo {
                        continue;
                    }
                    let w = self.spill_weight(owner[k]);
                    if w < best_w || (w == best_w && end[k] >= last) {
                        (r, best_w, last) = (k, w, end[k]);
                    }
                }
                if best_w > v_w || (best_w == v_w && last <= hi) {
                    unplaced.push(v.index() as u32);
                    continue;
                }
                let other = owner[r];
                self.reg[other.index()] = NO_REG;
                self.evicted.push(other.index() as u32);
                r
            };
            used |= 1 << r;
            held |= 1 << r;
            end[r] = hi;
            owner[r] = v;
            soonest = soonest.min(hi);
            self.reg[v.index()] = REGS[r].0;
        }
        // Slots, for the rest: the evicted values merged in by start.
        if !self.evicted.is_empty() {
            let span = &self.span;
            self.evicted.sort_unstable_by_key(|&v| span[v as usize].lo);
            let mut merged = std::mem::take(&mut self.merged);
            merged.clear();
            let mut e = self.evicted.iter().peekable();
            for &v in &unplaced {
                while let Some(&&w) = e.peek()
                    && span[w as usize].lo <= span[v as usize].lo
                {
                    merged.push(w);
                    e.next();
                }
                merged.push(v);
            }
            merged.extend(e);
            self.merged = std::mem::replace(&mut unplaced, merged);
        }
        let mut ends = std::mem::take(&mut self.ends);
        ends.clear();
        let mut free = std::mem::take(&mut self.free);
        free.clear();
        // (The frame slot comes first; `layout_frame` checked it fits in `i32`.)
        let mut slots = (f.frame_slot_size() / 8) as i32;
        for &v in &unplaced {
            let v = v as usize;
            let Span { lo, hi, .. } = self.span[v];
            while let Some(&std::cmp::Reverse((end, k))) = ends.peek()
                && end < lo
            {
                ends.pop();
                free.push(k);
            }
            let k = free.pop().unwrap_or_else(|| {
                slots += 1;
                slots
            });
            ends.push(std::cmp::Reverse((hi, k)));
            self.disp[v] = (-8i32).wrapping_mul(k);
        }
        self.ends = ends;
        self.free = free;
        self.unplaced = unplaced;
        // The parameter may have lost its register since.
        for &(v, p) in &self.joined {
            if self.span[v.index()].join != 0 {
                self.reg[v.index()] = self.reg[p.index()];
                self.xreg[v.index()] = self.xreg[p.index()];
                self.disp[v.index()] = self.disp[p.index()];
            }
        }
        for n in 0..self.returned_from.len() {
            let (x, user) = self.returned_from[n];
            if self.rax_is_free(f, x, user) {
                self.reg[x.index()] = RAX.0;
            }
        }
        if self.early.is_empty() {
            self.order = order;
        } else {
            self.sorted = order;
        }
        let used = used | u16::from(self.var_mask);
        self.saved.clear();
        self.saved
            .extend((2..7).filter(|r| used & (1 << r) != 0).map(|r| REGS[r]));
        8 * i64::from(slots)
    }

    /// Whether `v` is actually live strictly after any call in `self.calls[first_call..]`
    /// with ordinal `< hi`. Avoids spilling values across calls in disjoint cold exits,
    /// with a fixed budget so large functions stay linear-time.
    fn live_across_calls(
        &mut self,
        f: &Function,
        v: Value,
        first_call: usize,
        (lo, hi): (u32, u32),
    ) -> bool {
        // Met in one block only: its last use comes after the call.
        let s = &self.span[v.index()];
        if s.home < SHARED && (s.first, s.last) == (lo, hi) {
            return true;
        }
        // Instructions to look at.
        let mut budget = 128;
        let mut idx = first_call;
        while let Some(&c) = self.calls.get(idx)
            && c < hi
        {
            if self.live_after_call(f, v, self.call_sites[idx], (lo, hi), &mut budget) {
                return true;
            }
            idx += 1;
        }
        false
    }

    /// Whether a `try_call` is inside `lo..hi`: one of `try_calls` that is not
    /// in `calls`, where those with the internal convention are too.
    fn holds_try_call(&self, lo: u32, hi: u32) -> bool {
        let k = self.try_calls.partition_point(|&c| c <= lo);
        self.try_calls[k..]
            .iter()
            .take_while(|&&c| c < hi)
            .any(|c| self.calls.binary_search(c).is_err())
    }

    /// Whether `v`, whose interval is `lo..hi`, is read on a way on from a
    /// call, or may be, where finding out takes more than the `budget`.
    ///
    /// Goes through the blocks reached from there until it comes to the last
    /// use of `v`: mostly, one is soon reached. Only if none is, it looks for
    /// another use at all the instructions it went past.
    fn live_after_call(
        &mut self,
        f: &Function,
        v: Value,
        (call_block, call_pos): (Block, u32),
        (lo, hi): (u32, u32),
        budget: &mut usize,
    ) -> bool {
        if self.visit_gen == u32::MAX {
            self.visited.fill(0);
            self.visit_gen = 0;
        }
        self.visit_gen += 1;
        let stamp = self.visit_gen;
        let Span { first, last, .. } = self.span[v.index()];
        let def = f.value_def(v);
        let mut blocks = std::mem::take(&mut self.worklist);
        blocks.clear();
        // Those gone past are `blocks[..n]`; `blocks[k..]` are still to go to.
        let (mut n, mut k) = (0, 0);
        // The instructions to go past next, and the position before them.
        let tail = &f.block_insts(call_block)[call_pos as usize + 1..];
        let mut insts = tail;
        let mut before = self.block_start[call_block.index()] + call_pos + 1;
        let live = 'live: loop {
            let at = last.wrapping_sub(before + 1) as usize;
            if insts.len() > *budget || insts.get(at).is_some_and(|&i| self.reads(f, i, v)) {
                break true;
            }
            *budget -= insts.len();
            if let Some(&inst) = insts.last() {
                for_each_target(f, inst, |c| {
                    let seen = &mut self.visited[c.block.index()];
                    if *seen != stamp {
                        *seen = stamp;
                        blocks.push(c.block);
                    }
                });
            }
            loop {
                let Some(&b) = blocks.get(k) else {
                    break 'live false;
                };
                k += 1;
                insts = f.block_insts(b);
                before = self.block_start[b.index()];
                // Not live past the end of its interval, nor before its start,
                // nor into the block that defines it. (If dominators come
                // first, it is first met there. Only a use in code that never
                // runs can come before: then this may look further than it has
                // to, or give a wrong answer for a call that never runs.)
                let end = before + insts.len() as u32;
                let defined = match def {
                    ValueDef::Param(at, _) => at == b,
                    ValueDef::Result(..) if self.dom_order => before < first && first <= end,
                    ValueDef::Result(i, _) => insts.contains(&i),
                };
                if before <= hi && end >= lo && !defined {
                    blocks[n] = b;
                    n += 1;
                    break;
                }
            }
        };
        let live = live
            || tail.iter().any(|&i| self.reads(f, i, v))
            || (blocks[..n].iter()).any(|&b| f.block_insts(b).iter().any(|&i| self.reads(f, i, v)));
        self.worklist = blocks;
        live
    }

    /// Whether `inst` reads `v`, as an operand, through a folded address
    /// (`fold_addrs`), through a folded bit test (`fold_bit_tests`), or in
    /// place of memory (`fwd_load`).
    #[inline(never)]
    fn reads(&self, f: &Function, inst: Inst, v: Value) -> bool {
        let mut reads = self.forwarded(inst) == Some(v);
        match f.inst(inst) {
            InstData::Load { .. }
            | InstData::Store { .. }
            | InstData::Binary {
                op: BinaryOp::Band, ..
            } => {
                for_each_operand(f, inst, |x| {
                    self.each_read(f, x, 2, &mut |y| reads |= y == v);
                });
            }
            _ => for_each_operand(f, inst, |x| reads |= x == v),
        }
        reads
    }

    /// Spill priority weight for eviction when no register is free: higher
    /// means more valuable to keep in a register.
    fn spill_weight(&self, v: Value) -> u32 {
        let uses = self.span[v.index()].uses.min(64);
        if self.loops.is_empty() {
            return uses;
        }
        let s = self.span[v.index()];
        let j = self.loops.partition_point(|&(_, le)| le < s.lo);
        if self.loops.get(j).is_some_and(|&(ls, _)| ls <= s.hi) {
            uses * 8
        } else {
            uses
        }
    }

    fn reg_of(&self, v: Value) -> Option<Gpr> {
        let g = self.reg[v.index()];
        (g != NO_REG).then_some(Gpr(g))
    }

    /// The `xmm` register double `v` lives in, if it has one.
    fn xreg_of(&self, v: Value) -> Option<Xmm> {
        let x = self.xreg[v.index()];
        (x != NO_REG).then_some(Xmm(x))
    }

    /// `x` = double `v`.
    fn fload(&mut self, x: Xmm, v: Value) {
        match self.xreg_of(v) {
            Some(r) if r != x => self.asm.movaps(x, r),
            Some(_) => {}
            // In `rax` first: a value the next instruction takes from there
            // is not written to its slot (`unread`).
            None if self.avail == Some(v) => self.asm.movq_to_xmm(x, RAX),
            None => self.asm.movsd_load(x, slot!(self, v)),
        }
    }

    /// Double `v` as the source operand of an SSE instruction.
    fn fsrc(&self, v: Value) -> Rm {
        match self.xreg_of(v) {
            Some(r) => r.into(),
            None => slot!(self, v).into(),
        }
    }

    /// Sets double `v` to `x`: its register or its slot.
    fn fdef(&mut self, v: Value, x: Xmm) {
        match self.xreg_of(v) {
            Some(r) if r != x => self.asm.movaps(r, x),
            Some(_) => {}
            None if self.span[v.index()].uses == 0 => {}
            None => self.asm.movsd_store(slot!(self, v), x),
        }
    }

    /// Sets `v`, an integer just computed in `src`: its register or its slot.
    fn def(&mut self, v: Value, src: Gpr) {
        match self.reg_of(v) {
            Some(g) if g == src => {}
            Some(g) => self.asm.mov_load(Size::S64, g, src),
            None => match self.xreg_of(v) {
                Some(x) => self.asm.movq_to_xmm(x, src),
                None if self.span[v.index()].uses == 0 => {}
                None => self.asm.store64(slot!(self, v), src),
            },
        }
    }

    /// Where `v`, an integer that is not a constant, is: its register or its
    /// slot.
    fn place(&self, v: Value) -> Rm {
        match self.reg_of(v) {
            Some(g) => g.into(),
            None => slot!(self, v).into(),
        }
    }

    /// Has each load in `taken` take the value known to be in its place
    /// (`fwd_load`), if that is so now that all branches have been seen.
    fn take_known(&mut self, f: &Function) {
        let private = |me: &Self, slot: u32| me.slot_uses[slot as usize] != u32::MAX;
        for k in 0..self.taken.len() {
            let Taken { load, ord, held: t } = self.taken[k];
            let mut slots = t.slots;
            let mut holds = !t.place.is_slot() || private(self, t.place.index());
            while slots != 0 {
                holds &= private(self, slots.trailing_zeros());
                slots &= slots - 1;
            }
            // No other way into the blocks between, or back into them.
            let mut at = f
                .layout()
                .partition_point(|b| self.block_start[b.index()] <= ord)
                - 1;
            let here = f.layout()[at];
            while holds && self.block_start[f.layout()[at].index()] > t.from {
                holds = self.entered[f.layout()[at].index()].count == 1;
                at -= 1;
            }
            if !holds {
                continue;
            }
            self.fwd_load.resize(f.num_insts(), UNSEEN);
            self.fwd_load[load.index()] = t.value.index() as u32;
            let s = &mut self.span[t.value.index()];
            s.uses += 1;
            s.reach(ord);
            if s.home != here.index() as u32 {
                s.home = SHARED;
            }
            // It does not read its address. (`fold_addrs` counts on those that
            // are sums.)
            if let InstData::Load { addr, .. } = *f.inst(load)
                && !is_iadd(f, addr)
            {
                self.span[addr.index()].uses -= 1;
            }
        }
    }

    /// The value a load takes instead of reading memory (`fwd_load`).
    fn forwarded(&self, inst: Inst) -> Option<Value> {
        let &v = self.fwd_load.get(inst.index())?;
        (v != UNSEEN).then(|| Value::new(v as usize))
    }

    /// Makes `r`, the result of a load, a copy of `v` (`forwarded`).
    fn take(&mut self, f: &Function, r: Value, v: Value) {
        if f.value_type(r) == Type::F64 {
            let x = self.xreg_of(r).unwrap_or(XMM0);
            self.fload(x, v);
            self.fdef(r, x);
            self.rax = self.avail;
        } else {
            let (d, unread) = self.target(f, r);
            self.ld(d, v);
            self.done(r, d, unread);
        }
    }

    /// Takes `r`, just computed in `rax`, as what `rax` holds; stores it to its
    /// place unless nothing will read that (`unread`).
    fn put(&mut self, f: &Function, r: Value) {
        if self.xreg_of(r).is_some() || !self.unread(f, r, false) {
            self.def(r, RAX);
        } else {
            self.only_rax = Some(r);
        }
        self.rax = Some(r);
    }

    /// The value the function returns right after the code of the block of
    /// `insts`: by the `return` that ends the block, or, where it ends in a jump,
    /// by one that is all the code of the block it goes to, if that is the
    /// `next` in the code. A value defined in the first block has no other way
    /// to the second, as a definition dominates its uses.
    fn returned(&self, f: &Function, insts: &[Inst], next: Option<Block>) -> Option<Value> {
        let mut last = *insts.last()?;
        if let InstData::Jump { dest } = f.inst(last)
            && dest.args.is_empty()
            && Some(self.goto[dest.block.index()]) == next
        {
            last = *(f.block_insts(next?).iter()).find(|i| !self.no_code[i.index()])?;
        }
        match f.inst(last) {
            InstData::Return { args } => f.list(*args).first().copied(),
            _ => None,
        }
    }

    /// The position of the instruction that makes code right before the one in
    /// `block` that makes `returned`: before it, `to_return` is false.
    fn return_from(&self, f: &Function, block: Block) -> u32 {
        let Some(ValueDef::Result(def, _)) = self.returned.map(|r| f.value_def(r)) else {
            return u32::MAX;
        };
        let insts = f.block_insts(block);
        let Some(k) = insts.iter().rposition(|&i| i == def) else {
            return u32::MAX;
        };
        let before = insts[..k].iter().rposition(|i| !self.no_code[i.index()]);
        self.block_start[block.index()] + 1 + before.unwrap_or(k) as u32
    }

    /// Whether `r`, a result of the instruction being emitted, is best computed
    /// in `rax`, though it has a register: the function returns it next, or
    /// returns next what the next instruction makes of it, read from `rax`.
    fn to_return(&self, f: &Function, r: Value) -> bool {
        if self.span[r.index()].uses != 1
            || self
                .returned
                .is_some_and(|ret| self.reg[ret.index()] == RAX.0)
        {
            return false;
        }
        let Some((next, _)) = self.next_code(f) else {
            return false;
        };
        if self.returned == Some(r) {
            return matches!(
                f.inst(next),
                InstData::Return { .. } | InstData::Jump { .. }
            );
        }
        f.inst_results(next).first().copied() == self.returned && self.unread(f, r, false)
    }

    /// Where to compute `r`, a result of the instruction being emitted: in its
    /// register if it has one, else in `rax`; and whether the next instruction
    /// takes it from there (`unread`), so that it needs no slot written. A
    /// result's register is never an operand's that is read after the result
    /// is written (`dying`).
    fn target(&self, f: &Function, r: Value) -> (Gpr, bool) {
        match self.reg_of(r) {
            Some(g) => {
                if self.ord >= self.return_from && self.to_return(f, r) {
                    (RAX, true)
                } else {
                    (g, false)
                }
            }
            None => (RAX, self.xreg_of(r).is_none() && self.unread(f, r, false)),
        }
    }

    /// After computing `r` in `d` (`target`): from `rax`, to its place unless
    /// unread; in its register, `rax` still holds what it did, which this
    /// instruction must not have written.
    fn done(&mut self, r: Value, d: Gpr, unread: bool) {
        if d == RAX {
            if !unread {
                self.def(r, RAX);
            } else if self.reg_of(r).is_some() {
                self.only_rax = Some(r);
            }
            self.rax = Some(r);
        } else {
            self.rax = self.avail;
        }
    }

    /// A register holding `v`: its own, `rax` if it is there, or `scratch`
    /// loaded with it.
    fn reg_for(&mut self, v: Value, scratch: Gpr) -> Gpr {
        if self.konst[v.index()].is_none() {
            if self.avail == Some(v) {
                return RAX;
            }
            if let Some(g) = self.reg_of(v) {
                return g;
            }
        }
        self.ld(scratch, v);
        scratch
    }

    /// Whether `r`, a result of the instruction being emitted, can go without
    /// its slot written: it is used nowhere, or only by the next instruction,
    /// once, which reads it from `rax` before writing `rax` (`in_flags`: from
    /// the flags, which this instruction leaves set for it).
    fn unread(&self, f: &Function, r: Value, in_flags: bool) -> bool {
        let Span { last, home, .. } = self.span[r.index()];
        if home >= SHARED || last == self.ord {
            // Used in other blocks, or not at all (then dead, if of this block).
            return home < SHARED;
        }
        let Some((next, k)) = self.next_code(f) else {
            return false;
        };
        if last != self.ord + (k - self.pos) as u32 {
            return false;
        }
        let int = f.value_type(r) != Type::F64;
        let zero = |y: Value| self.konst[y.index()] == Some(0);
        // Which instructions can take `r` from `rax` (or the flags) first, as
        // that is cheaper to tell; then that they read it once.
        let takes = match *f.inst(next) {
            // Taken from the flags, or loaded first (`ld` into `rdx` keeps `rax`).
            InstData::Brif { cond, .. } => cond == r,
            InstData::Select { cond, args: [x, _] } => cond == r || (x == r && !in_flags),
            InstData::Icmp {
                cc: IntCC::Eq | IntCC::Ne,
                args: [x, y],
            } if in_flags => x == r && zero(y),
            _ if in_flags => false,
            InstData::Icmp { args: [x, _], .. } | InstData::Overflow { args: [x, _], .. } => x == r,
            InstData::Binary { op, args: [x, y] } => {
                (x == r || (y == r && commutes(op))) && !op.is_float()
            }
            InstData::Unary { op, .. } => matches!(op, UnaryOp::Ineg | UnaryOp::Bnot),
            InstData::Convert { op, .. } => op != ConvertOp::FcvtToSint,
            // The address goes to `rcx` first, the value to `rax` after.
            InstData::Load { .. } | InstData::Store { .. } | InstData::StackStore { .. } => true,
            InstData::Return { .. } => int,
            // Integer arguments go to their registers before `rax` is written.
            InstData::Call { args, .. } | InstData::TryCall { args, .. } => {
                int && f.list(args).contains(&r)
            }
            InstData::CallIndirect { callee, args, .. }
            | InstData::TryCallIndirect { callee, args, .. } => {
                int && (callee == r || f.list(args).contains(&r))
            }
            _ => false,
        };
        if !takes {
            return false;
        }
        let mut uses = 0;
        for_each_operand(f, next, |v| uses += (v == r) as u32);
        uses == 1
    }

    /// Keeps what the flags say after a branch, for the block that follows if
    /// this is the only way to it (`falls_into`), where it is of a value used
    /// in other blocks.
    #[inline(always)]
    fn keep_flags(&mut self, flags: Option<(Value, Cond)>, zero_flags: Option<(Value, bool)>) {
        let elsewhere = |v: Value| self.span[v.index()].home == SHARED;
        self.flags = flags.filter(|&(v, _)| elsewhere(v));
        self.zero_flags = zero_flags.filter(|&(v, _)| elsewhere(v));
    }

    /// Whether the only way into `block` is from `before`, laid out right before
    /// it, by an edge without arguments: the registers are as that left them.
    /// (Also where the code of `before` goes a second time (`small_head`): what
    /// is known after a loop's head is all from its own code.)
    #[inline(never)]
    fn falls_into(&self, f: &Function, before: Option<Block>, block: Block) -> bool {
        let Some(&last) = before.and_then(|b| f.block_insts(b).last()) else {
            return false;
        };
        if f.is_entry(block) || self.entered[block.index()].count != 1 {
            return false;
        }
        match *f.inst(last) {
            InstData::Jump { dest } => {
                // Past blocks that only jump on (`thread_jumps`).
                let mut dest = dest;
                while dest.args.is_empty() && dest.block != block {
                    let to = dest.block;
                    if self.goto[to.index()] == to || self.entered[to.index()].count != 1 {
                        return false;
                    }
                    match f.block_insts(to).last().map(|&i| *f.inst(i)) {
                        Some(InstData::Jump { dest: on }) => dest = on,
                        _ => return false,
                    }
                }
                dest.args.is_empty()
            }
            InstData::Brif {
                then_dest,
                else_dest,
                ..
            } => {
                (then_dest.block == block || else_dest.block == block)
                    && then_dest.args.is_empty()
                    && else_dest.args.is_empty()
            }
            _ => false,
        }
    }

    /// Updates `slot_xmms` for what `inst`, just emitted, wrote: its results'
    /// registers; every one if it is a call. (A
    /// `stack_load`'s may be the one it just took note of.)
    #[inline(never)]
    fn forget_written(&mut self, f: &Function, inst: Inst) {
        match f.inst(inst) {
            InstData::StackLoad { slot, .. } => {
                if let Some(x) = self.xreg_of(f.inst_results(inst)[0])
                    && self.xmm_slot[usize::from(x.0 - 8)] != slot.index() as u32
                {
                    self.forget_xmm(x);
                }
            }
            InstData::Call { .. }
            | InstData::CallIndirect { .. }
            | InstData::TryCall { .. }
            | InstData::TryCallIndirect { .. } => self.slot_xmms = 0,
            _ => {
                for &r in f.inst_results(inst) {
                    if let Some(x) = self.xreg_of(r) {
                        self.forget_xmm(x);
                    }
                }
            }
        }
    }

    fn forget_xmm(&mut self, x: Xmm) {
        self.slot_xmms &= !(1 << (x.0 - 8));
    }

    /// A register that holds what private slot `ss` does, if one is known.
    #[inline(never)]
    fn xmm_of_slot(&self, ss: StackSlot) -> Option<Xmm> {
        let mut m = self.slot_xmms;
        while m != 0 {
            let k = m.trailing_zeros() as usize;
            if self.xmm_slot[k] == ss.index() as u32 {
                return Some(Xmm(8 + k as u8));
            }
            m &= m - 1;
        }
        None
    }

    /// Takes note that `x` holds what private slot `ss` does.
    fn note_slot(&mut self, ss: StackSlot, x: Xmm) {
        self.xmm_slot[usize::from(x.0 - 8)] = ss.index() as u32;
        self.slot_xmms |= 1 << (x.0 - 8);
    }

    /// Slot `ss` is written: no register is known to hold the same any more.
    fn forget_slot(&mut self, ss: StackSlot) {
        while let Some(x) = self.xmm_of_slot(ss) {
            self.forget_xmm(x);
        }
    }

    /// Whether the bool `r` of the comparison being emitted is read only by
    /// the branch that starts the `next` block, which the jump after the
    /// comparison falls through to: that jump. No other edge may reach the
    /// branch with different flags.
    #[inline(always)]
    fn branch_past_jump(&self, f: &Function, r: Value, next: Option<Block>) -> Option<Inst> {
        if self.span[r.index()].home != SHARED || self.span[r.index()].uses != 1 {
            return None;
        }
        self.jump_to_branch(f, r, next)
    }

    /// `branch_past_jump`, for a bool used once, in another block.
    #[inline(never)]
    fn jump_to_branch(&self, f: &Function, r: Value, next: Option<Block>) -> Option<Inst> {
        if let Some((jump, _)) = self.next_code(f)
            && let InstData::Jump { dest } = f.inst(jump)
            && dest.args.is_empty()
            && Some(dest.block) == next
            && self.entered[dest.block.index()].count == 1
            && let Some(&first) = f.block_insts(dest.block).first()
            && matches!(f.inst(first), InstData::Brif { cond, .. } if *cond == r)
        {
            return Some(jump);
        }
        None
    }

    /// Whether `r`, of the instruction being emitted, is read only where the
    /// `next` block starts, which tests it for 0 with the flags this
    /// instruction leaves (`falls_into`).
    fn tested_next(&self, f: &Function, r: Value, next: Option<Block>) -> bool {
        let Span { home, uses, .. } = self.span[r.index()];
        if home != SHARED || uses != 1 {
            return false;
        }
        let (Some(to), Some((jump, _))) = (next, self.next_code(f)) else {
            return false;
        };
        let first = (f.block_insts(to).iter()).find(|i| !self.no_code[i.index()]);
        let tests = first.is_some_and(|&i| match *f.inst(i) {
            InstData::Brif { cond, .. } => cond == r,
            InstData::Icmp {
                cc: IntCC::Eq | IntCC::Ne,
                args: [x, y],
            } => x == r && self.konst[y.index()] == Some(0),
            _ => false,
        });
        tests && matches!(f.inst(jump), InstData::Jump { .. }) && self.falls_into(f, self.block, to)
    }

    /// After the flags for the compare `inst`, true if `test` holds: if it is
    /// the first of the block's `split`, the jump it decides; if the second, its
    /// flags are left to the `brif`. Gives whether it was one of them.
    #[inline(never)]
    fn split_compare(&mut self, f: &Function, inst: Inst, test: Test) -> bool {
        let s = self.splits[self.split].1;
        if inst == s.first {
            let test = if s.when { test } else { test.invert() };
            self.jump_if(test, self.labels[s.to.index()]);
        } else if inst == s.second {
            let cond = f.inst_results(s.join)[0];
            match test {
                Test::One(c) => self.flags = Some((cond, c)),
                Test::Unequal(ne) => self.unequal = Some((cond, ne)),
            }
            self.skip = Some(s.join);
        } else {
            return false;
        }
        self.avail = None;
        true
    }

    /// Jumps to `l` if `test` holds.
    fn jump_if(&mut self, test: Test, l: Label) {
        match test {
            Test::One(c) => self.asm.jcc(c, l),
            Test::Unequal(true) => {
                self.asm.jcc(Cond::NE, l);
                self.asm.jcc(Cond::P, l);
            }
            Test::Unequal(false) => {
                let unordered = self.asm.new_label();
                self.asm.jcc(Cond::P, unordered);
                self.asm.jcc(Cond::E, l);
                self.asm.bind(unordered);
            }
        }
    }

    /// Gives `rax` to what each `return` gives, and to what that is computed
    /// from, step by step: where the one use of a value is the next instruction
    /// that makes code, and no other way leads there. Nothing in between writes
    /// `rax`, then.
    fn place_returned(&mut self, f: &Function) {
        self.returned_from.clear();
        for &b in f.layout() {
            let Some(&last) = f.block_insts(b).last() else {
                continue;
            };
            let InstData::Return { args } = f.inst(last) else {
                continue;
            };
            let (mut value, mut user) = (f.list(*args).first().copied(), last);
            while let Some(v) = value
                && let ValueDef::Result(def, 0) = f.value_def(v)
                && f.value_type(v) == Type::I64
                && self.span[v.index()].uses == 1
                && self.konst[v.index()].is_none()
                && !self.no_code[def.index()]
                && self.reg[v.index()] == NO_REG
                && self.leads_to(f, def, self.span[v.index()].first, user)
            {
                let operand = match *f.inst(def) {
                    InstData::Load { .. } => None,
                    InstData::Binary { op, args: [x, y] } => match op {
                        BinaryOp::Iadd
                        | BinaryOp::Isub
                        | BinaryOp::Band
                        | BinaryOp::Bor
                        | BinaryOp::Bxor => Some(x),
                        BinaryOp::Ishl | BinaryOp::Sshr | BinaryOp::Ushr
                            if self.konst[y.index()].is_some() =>
                        {
                            Some(x)
                        }
                        _ => break,
                    },
                    InstData::Overflow {
                        op: OverflowOp::Sadd | OverflowOp::Ssub,
                        args: [x, _],
                    } => Some(x),
                    _ => break,
                };
                self.reg[v.index()] = RAX.0;
                (value, user) = (operand, def);
            }
            if user != last
                && let Some(x) = value
                && let ValueDef::Result(def, _) = f.value_def(x)
                && matches!(f.inst(def), InstData::Load { .. })
                && self.span[x.index()].uses > 1
            {
                self.returned_from.push((x, user));
            }
        }
    }

    /// Whether nothing writes `rax` from the load of `x` until `user`, the last
    /// of its uses, which computes in `rax` from it; now that the other values
    /// have their places. Knows the few instructions of a check.
    fn rax_is_free(&self, f: &Function, x: Value, user: Inst) -> bool {
        let gpr = |v: Value| {
            let r = self.reg[v.index()];
            r != NO_REG && r != RAX.0
        };
        let read = |v: Value| gpr(v) || self.konst[v.index()].is_some();
        let uses = |inst: Inst| {
            let mut n = 0;
            for_each_operand(f, inst, |v| n += u32::from(v == x));
            n
        };
        let ValueDef::Result(def, _) = f.value_def(x) else {
            return false;
        };
        let at = self.span[x.index()].first;
        let k = f
            .layout()
            .partition_point(|b| self.block_start[b.index()] < at)
            - 1;
        let b = f.layout()[k];
        let mut insts = f.block_insts(b);
        let Some(k) = insts.iter().position(|&i| i == def) else {
            return false;
        };
        insts = &insts[k + 1..];
        let mut base_ord = self.block_start[b.index()] + 1 + (k + 1) as u32;
        let mut seen = 0;
        // The mask or the bool that the next instruction reads from the flags.
        let mut in_flags: Option<Value> = None;
        for _ in 0..24 {
            let mut code = insts.iter().enumerate();
            let Some((k, &next)) = code.find(|(_, i)| !self.no_code[i.index()]) else {
                return false;
            };
            let next_ord = base_ord + k as u32;
            insts = &insts[k + 1..];
            base_ord = next_ord + 1;
            seen += uses(next);
            // (Read by any other than the next, it would have been in `rax`.)
            let flags = in_flags.take();
            if flags.is_some_and(|t| {
                if self.span[t.index()].last != next_ord {
                    return true;
                }
                let mut read = false;
                for_each_operand(f, next, |v| read |= v == t);
                !read
            }) {
                return false;
            }
            if next == user {
                return flags.is_none()
                    && match *f.inst(user) {
                        InstData::Binary { args: [a, b], .. }
                        | InstData::Overflow { args: [a, b], .. } => {
                            a == x && b != x && read(b) && seen == self.span[x.index()].uses
                        }
                        _ => false,
                    };
            }
            let to = match *f.inst(next) {
                InstData::Load { ty, addr, .. } => {
                    let r = f.inst_results(next)[0];
                    if ty != Type::I64
                        || !gpr(r)
                        || !gpr(addr)
                        || self.span[r.index()].uses < 2
                        || self.forwarded(next).is_some()
                    {
                        return false;
                    }
                    continue;
                }
                InstData::Binary {
                    op: op @ (BinaryOp::Band | BinaryOp::Bor),
                    args: [a, b],
                } => {
                    let r = f.inst_results(next)[0];
                    if f.value_type(a) != Type::I64 || !read(a) && a != x || !read(b) && b != x {
                        return false;
                    }
                    // (It may have a register, not written if it is in the flags.)
                    let (u, v) = self.mask_last(f, a, b);
                    let will_test = op == BinaryOp::Band
                        && a != b
                        && self.span[r.index()].uses == 1
                        && self.span[r.index()].home < SHARED
                        && self.konst[u.index()].is_none()
                        && self.span[u.index()].uses > 0
                        && (self.konst[v.index()].is_some()
                            || self.span[v.index()].uses > 0
                            || high_bit(f, v).is_some());
                    in_flags = will_test.then_some(r);
                    if in_flags.is_none() && !gpr(r) {
                        return false;
                    }
                    continue;
                }
                InstData::Icmp {
                    cc: IntCC::Eq | IntCC::Ne,
                    args: [t, zero],
                } if flags == Some(t) && self.konst[zero.index()] == Some(0) => {
                    let r = f.inst_results(next)[0];
                    if self.span[r.index()].uses != 1 {
                        return false;
                    }
                    in_flags = Some(r);
                    continue;
                }
                InstData::Brif {
                    cond,
                    then_dest,
                    else_dest,
                } if flags == Some(cond)
                    && then_dest.args.is_empty()
                    && else_dest.args.is_empty()
                    && f.is_cold(then_dest.block) != f.is_cold(else_dest.block) =>
                {
                    match f.is_cold(then_dest.block) {
                        true => else_dest.block,
                        false => then_dest.block,
                    }
                }
                InstData::Jump { dest } if dest.args.is_empty() => dest.block,
                _ => return false,
            };
            if f.is_entry(to) || self.entered[to.index()].count != 1 {
                return false;
            }
            insts = f.block_insts(to);
            base_ord = self.block_start[to.index()] + 1;
        }
        false
    }

    /// Whether `user` is the next instruction that makes code after `def`, at
    /// position `at`, in its block or in one entered from there alone; but for a
    /// branch on the overflow flag that `def` leaves.
    fn leads_to(&self, f: &Function, def: Inst, at: u32, user: Inst) -> bool {
        let k = f
            .layout()
            .partition_point(|b| self.block_start[b.index()] < at)
            - 1;
        let mut insts = f.block_insts(f.layout()[k]);
        let Some(k) = insts.iter().position(|&i| i == def) else {
            return false;
        };
        insts = &insts[k + 1..];
        // (A jump is met here even from a block that `thread_jumps` leaves out.)
        for _ in 0..16 {
            let mut code = insts.iter().filter(|i| !self.no_code[i.index()]);
            let Some(&next) = code.next() else {
                return false;
            };
            if next == user {
                return true;
            }
            let to = match *f.inst(next) {
                InstData::Jump { dest } if dest.args.is_empty() => dest.block,
                InstData::Icmp {
                    cc: IntCC::Eq | IntCC::Ne,
                    args: [x, y],
                } if matches!(f.inst(def), InstData::Overflow { .. })
                    && x == f.inst_results(def)[1]
                    && self.span[x.index()].uses == 1
                    && self.konst[y.index()] == Some(0) =>
                {
                    let Some(&brif) = code.next() else {
                        return false;
                    };
                    let InstData::Brif {
                        cond,
                        then_dest,
                        else_dest,
                    } = *f.inst(brif)
                    else {
                        return false;
                    };
                    let cold = |d: BlockCall| f.is_cold(d.block);
                    if cond != f.inst_results(next)[0]
                        || self.span[cond.index()].uses != 1
                        || !then_dest.args.is_empty()
                        || !else_dest.args.is_empty()
                        || cold(then_dest) == cold(else_dest)
                    {
                        return false;
                    }
                    match cold(then_dest) {
                        true => else_dest.block,
                        false => then_dest.block,
                    }
                }
                _ => return false,
            };
            if f.is_entry(to) || self.entered[to.index()].count != 1 {
                return false;
            }
            insts = f.block_insts(to);
        }
        false
    }

    /// The next instruction in the block that makes code, and its place.
    fn next_code(&self, f: &Function) -> Option<(Inst, usize)> {
        let insts = f.block_insts(self.block.expect("in a block"));
        let mut k = self.pos + 1;
        while let Some(&i) = insts.get(k)
            && self.no_code[i.index()]
        {
            k += 1;
        }
        insts.get(k).map(|&i| (i, k))
    }

    /// `reg` = all 64 bits of `v` (as its slot holds them).
    fn ld(&mut self, reg: Gpr, v: Value) {
        debug_assert!(
            self.span[v.index()].uses > 0,
            "{v:?} was dropped, but is read"
        );
        match self.konst[v.index()] {
            Some(c) => self.asm.mov_imm32(true, reg, c),
            None if self.avail == Some(v) => {
                let there = self.reg_of(v) == Some(reg) && self.only_rax != Some(v);
                if reg != RAX && !there {
                    self.asm.mov_load(Size::S64, reg, RAX);
                }
            }
            None if self.xreg[v.index()] != NO_REG => {
                self.asm.movq_from_xmm(reg, Xmm(self.xreg[v.index()]));
            }
            None => {
                let at = self.place(v);
                if at != Rm::from(reg) {
                    self.asm.mov_load(Size::S64, reg, at);
                }
            }
        }
        if reg == RAX {
            self.avail = None;
        }
    }

    /// `reg` = the low `size` bits of `v`, zero- or sign-extended to 64.
    fn ld_ext(&mut self, size: Size, signed: bool, reg: Gpr, v: Value) {
        let src: Rm = if self.avail == Some(v) {
            RAX.into()
        } else {
            self.place(v)
        };
        match self.konst[v.index()] {
            Some(c) => self.imm64(reg, extend(c as i64, size, signed)),
            None if signed => self.asm.movsx(size, reg, src),
            None => self.asm.movzx(size, reg, src),
        }
        if reg == RAX {
            self.avail = None;
        }
    }

    fn imm64(&mut self, reg: Gpr, imm: i64) {
        match i32::try_from(imm) {
            Ok(c) => self.asm.mov_imm32(true, reg, c),
            Err(_) => self.asm.movabs(reg, imm as u64),
        }
    }

    /// Where `v`, an integer that is not a constant, can be read now: `rax` if it
    /// is there (perhaps only there, `unread`), else its place.
    fn held(&self, v: Value) -> Rm {
        if self.avail == Some(v) {
            RAX.into()
        } else {
            self.place(v)
        }
    }

    /// `dst op= v`, with `v` as an immediate if it is a constant.
    fn alu_v(&mut self, w: bool, op: Alu, dst: Gpr, v: Value) {
        match self.konst[v.index()] {
            Some(c) => self.asm.alu_imm(w, op, dst, c),
            None => self.asm.alu(w, op, dst, self.held(v)),
        }
    }

    /// `dst *= v`.
    fn imul_v(&mut self, w: bool, dst: Gpr, v: Value) {
        match self.konst[v.index()] {
            Some(c) => self.asm.imul_imm(w, dst, dst, c),
            None => self.asm.imul(w, dst, self.held(v)),
        }
    }

    /// `v` as an r/m operand: its slot, or `scratch` loaded with the constant.
    fn rm(&mut self, v: Value, scratch: Gpr) -> Rm {
        match self.konst[v.index()] {
            Some(c) => {
                self.asm.mov_imm32(true, scratch, c);
                scratch.into()
            }
            None if self.xreg_of(v).is_some() => {
                self.ld(scratch, v);
                scratch.into()
            }
            None => self.place(v),
        }
    }

    /// Gives up to three of the most used variables (zeroed slots read and
    /// written only whole, at one integer type) callee-saved registers for
    /// the whole function: `r15`, `r14`, `r13`, kept from values.
    /// Whether stack slot `ss` is used only whole and never read
    /// (`slot_reads`): its stores make no code.
    fn write_only(&self, ss: StackSlot) -> bool {
        self.slot_reads[ss.index()] == 0 && self.slot_uses[ss.index()] != u32::MAX
    }

    fn choose_var_regs(&mut self, f: &Function) {
        refill(&mut self.var_reg, f.num_stack_slots(), NO_REG);
        refill(&mut self.var_xreg, f.num_stack_slots(), NO_REG);
        refill(&mut self.var_bit, f.num_stack_slots(), u8::MAX);
        self.var_mask = 0;
        self.var_xmms = 0;
        // The three integer variables and the three doubles with the most uses.
        let mut best: [(u32, usize); 3] = [(0, 0); 3];
        let mut best_f: [(u32, usize); 3] = [(0, 0); 3];
        for &ss in f.zeroed_stack_slots() {
            let k = ss.index();
            let u = self.slot_uses[k];
            if u == u32::MAX || u < 4 || f.stack_slot_size(ss) != 8 || self.slot_reads[k] == 0 {
                continue;
            }
            let b = match self.slot_ty[k] == Some(Type::F64) {
                true => &mut best_f,
                false => &mut best,
            };
            // Keep the three with the most uses, most first.
            if u > b[2].0 {
                b[2] = (u, k);
                b.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
            }
        }
        // `place_values`' registers 6, 5, 4; or 5, 4, 3 where `r15` is a pinned
        // parameter's.
        let pins = self.sets_pins || f.pinned_params().len() == 2;
        for (n, &(u, k)) in best.iter().enumerate() {
            if u > 0 {
                let at = n + usize::from(pins);
                self.var_reg[k] = [R15, R14, R13, R12][at].0;
                self.var_mask |= 1 << (6 - at);
                self.var_bit[k] = n as u8;
                self.var_slot_of[n] = k as u32;
            }
        }
        // `xmm15`, `xmm14`, `xmm13`, which values then leave alone.
        for (n, &(u, k)) in best_f.iter().enumerate() {
            if u > 0 {
                self.var_xreg[k] = 15 - n as u8;
                self.var_xmms += 1;
                self.var_bit[k] = 3 + n as u8;
                self.var_slot_of[3 + n] = k as u32;
            }
        }
    }

    /// The variables a call with `conv` must store before it and load after
    /// it: those live after it whose registers it clobbers (every `xmm`;
    /// with the internal convention, every register).
    fn call_live(&self, inst: Inst, conv: CallConv) -> u8 {
        let live = self.live_after.get(inst.index()).copied().unwrap_or(0);
        if conv.is_internal() {
            live
        } else {
            live & XMM_VARS
        }
    }

    /// Which pinned parameters the internal call being compiled loses
    /// (`Function::pins_lost`) and this function reads after it, or its own
    /// caller, where the convention keeps them. The arguments of a `try_call`'s
    /// normal edge are read after the call, though at the call's position.
    fn pins_after(&self, lost: [bool; 2], is_try: bool) -> [bool; 2] {
        let from = self.ord + u32::from(!is_try);
        [0, 1].map(|k| {
            let read = |p: Value| self.pinned_kept || from <= self.span[p.index()].hi;
            lost[k] && self.pinned[k].is_some_and(read)
        })
    }

    /// Stores the pinned parameters in their slots.
    fn save_pins(&mut self) {
        for (k, r) in PINS.into_iter().enumerate() {
            if self.pinned[k].is_some() {
                self.asm.store64(frame_at!(self, self.pinned_disp[k]), r);
            }
        }
    }

    /// Reads back those of the pinned parameters in `which`.
    fn load_pins(&mut self, which: [bool; 2]) {
        for (k, r) in PINS.into_iter().enumerate() {
            if which[k] && self.pinned[k].is_some() {
                self.load_pin(r, k);
            }
        }
    }

    /// Reads pinned parameter `k` from its slot into `r`.
    fn load_pin(&mut self, r: Gpr, k: usize) {
        self.asm.load64(r, frame_at!(self, self.pinned_disp[k]));
    }

    /// Puts pinned parameter `k` in `rax`, though `pass_pins` has been.
    fn pin_in_rax(&mut self, k: usize) {
        let (lost, step) = self.lost;
        if lost[k] {
            self.load_pin(RAX, k);
        } else {
            self.asm.lea(true, RAX, mem(PINS[k], -[0, step][k]));
        }
    }

    /// Puts the first two of `args` in `PINS`, for a call of a function with
    /// `CallConv::Pinned`: nothing to do for this function's own, and an
    /// addition for a constant more than its second.
    fn pass_pins(&mut self, f: &Function, args: ValueList) {
        for (k, r) in PINS.into_iter().enumerate() {
            let v = f.list(args)[k];
            match self.pinned.iter().position(|&p| p == Some(v)) {
                Some(j) if j == k => {}
                // The second one's register is still its own; the first one's
                // may have been set just now.
                Some(0) if self.lost.0[0] => self.load_pin(r, 0),
                Some(j) => self.asm.mov_load(Size::S64, r, PINS[j]),
                None if k == 1 && f.pinned_step(args).is_some() => {
                    self.asm.alu_imm(true, Alu::Add, r, self.lost.1);
                }
                None => self.ld(r, v),
            }
        }
    }

    /// After a call: `rbp`, if the function keeps one, the pinned parameter, if
    /// the call clobbers it, and the variables `live` it clobbers come back.
    /// `rbp` is made from `rsp`, which is where it was before the call.
    fn after_call(&mut self, conv: CallConv, live: u8, is_try: bool) {
        if conv.is_internal() {
            if !self.no_rbp {
                self.asm.lea(true, RBP, mem(RSP, self.frame));
            }
            let (lost, step) = self.lost;
            if step != 0 {
                self.asm.alu_imm(true, Alu::Sub, R15, step);
            }
            self.load_pins(self.pins_after(lost, is_try));
            self.sync_vars(false, live);
        } else {
            self.sync_vars(false, live & XMM_VARS);
        }
    }

    /// The variables a `try_call` must store before it: those live into its
    /// landing pad, where no register is left, and those live into its
    /// normal successor whose registers it clobbers.
    fn try_keep(&self, f: &Function, dests: TryDests, conv: CallConv) -> u8 {
        if self.var_mask == 0 && self.var_xmms == 0 {
            return 0;
        }
        let TryDestsData { normal, pad } = f.try_dests(dests);
        let normal = self.var_live_in[normal.block.index()];
        let normal = if conv.is_internal() {
            normal
        } else {
            normal & XMM_VARS
        };
        self.var_live_in[pad.block.index()] | normal
    }

    /// The variables in registers of `mask` (bits of `var_bit`) to their
    /// slots (`store`), before a call that clobbers their registers, or
    /// back, after it.
    fn sync_vars(&mut self, store: bool, mask: u8) {
        if self.var_mask == 0 && self.var_xmms == 0 {
            return;
        }
        let mut m = mask;
        while m != 0 {
            let bit = m.trailing_zeros() as usize;
            m &= m - 1;
            let k = self.var_slot_of[bit] as usize;
            let at = frame_at!(self, self.slot_disp[k]);
            match (bit < 3, store) {
                (true, true) => self.asm.store64(at, Gpr(self.var_reg[k])),
                (true, false) => self.asm.load64(Gpr(self.var_reg[k]), at),
                (false, true) => self.asm.movsd_store(at, Xmm(self.var_xreg[k])),
                (false, false) => self.asm.movsd_load(Xmm(self.var_xreg[k]), at),
            }
        }
    }

    /// Whether a loop with no other loop in it starts at `block`, by the
    /// layout: one a later block, or itself, jumps back to.
    fn heads_innermost_loop(&self, block: Block) -> bool {
        let edges = &self.entered[block.index()];
        if !edges.back_jump && !edges.back_branch {
            return false;
        }
        let start = self.block_start[block.index()];
        // Sorted, so the last one from `start` is the longest, and the next
        // starts first of those after it.
        let after = self.back_edges.partition_point(|e| e.0 <= start);
        let longest = after.checked_sub(1).map(|k| self.back_edges[k]);
        longest.is_some_and(|(s, end)| {
            // (The end of a loop that a `try_call` closes is right after it,
            // where the next block starts.)
            let is_after = |next: u32| {
                next > end || next == end && self.try_calls.binary_search(&(end - 1)).is_ok()
            };
            s == start && (self.back_edges.get(after)).is_none_or(|next| is_after(next.0))
        })
    }

    /// Which variables are live, as bits of `var_bit`: into each block
    /// (`var_live_in`) and after each call (`live_after`). Reads are the
    /// loads of a variable and the last uses of loads aliased to its
    /// register (`alias_reads`); writes are stores.
    fn var_liveness(&mut self, f: &Function) {
        if self.var_mask == 0 && self.var_xmms == 0 {
            return;
        }
        refill(&mut self.var_live_in, f.num_blocks(), 0);
        refill(&mut self.live_after, f.num_insts(), 0);
        refill(&mut self.var_block, f.num_blocks(), (0, 0));
        let bit = |slot: u32| -> u8 {
            match self.var_bit[slot as usize] {
                u8::MAX => 0,
                b => 1 << b,
            }
        };
        let layout = f.layout();
        // Each block's events are those from its start to the next block's,
        // in order of position; at one position a read comes before a
        // write. The block takes `live` to `gen | (live & !kill)`.
        let (mut li, mut ai, mut si) = (0, 0, 0);
        for (n, &b) in layout.iter().enumerate() {
            let end = layout
                .get(n + 1)
                .map_or(u32::MAX, |&nb| self.block_start[nb.index()]);
            let (mut gen_, mut kill) = (0u8, 0u8);
            loop {
                let lo = self.slot_loads.get(li).map_or(u32::MAX, |l| l.3);
                let ao = self.alias_reads.get(ai).map_or(u32::MAX, |a| a.0);
                let so = self.slot_stores.get(si).map_or(u32::MAX, |s| s.0);
                if lo.min(ao).min(so) >= end {
                    break;
                }
                if lo <= so && lo <= ao {
                    gen_ |= bit(self.slot_loads[li].2) & !kill;
                    li += 1;
                } else if ao <= so {
                    gen_ |= (1 << self.alias_reads[ai].1) & !kill;
                    ai += 1;
                } else {
                    kill |= bit(self.slot_stores[si].1);
                    si += 1;
                }
            }
            self.var_block[b.index()] = (gen_, kill);
        }
        loop {
            let mut changed = false;
            for &b in layout.iter().rev() {
                let mut live = 0u8;
                if let Some(&last) = f.block_insts(b).last() {
                    for_each_target(f, last, |t| live |= self.var_live_in[t.block.index()]);
                }
                let (gen_, kill) = self.var_block[b.index()];
                let live = gen_ | (live & !kill);
                if live != self.var_live_in[b.index()] {
                    self.var_live_in[b.index()] = live;
                    // The blocks before it are still to come, so only a branch
                    // back to it needs another round.
                    let edges = &self.entered[b.index()];
                    changed |= edges.back_jump || edges.back_branch;
                }
            }
            if !changed {
                break;
            }
        }
        // After each call: backward over the events of the blocks with
        // calls. At one position a call comes after a read (its arguments).
        let (mut li, mut ai, mut si, mut ci) = (0, 0, 0, 0);
        for (n, &b) in layout.iter().enumerate() {
            let end = layout
                .get(n + 1)
                .map_or(u32::MAX, |&nb| self.block_start[nb.index()]);
            let (l0, a0, s0, c0) = (li, ai, si, ci);
            while self.slot_loads.get(li).is_some_and(|l| l.3 < end) {
                li += 1;
            }
            while self.alias_reads.get(ai).is_some_and(|a| a.0 < end) {
                ai += 1;
            }
            while self.slot_stores.get(si).is_some_and(|s| s.0 < end) {
                si += 1;
            }
            while self.call_insts.get(ci).is_some_and(|c| c.0 < end) {
                ci += 1;
            }
            if ci == c0 {
                continue;
            }
            let mut live = 0u8;
            if let Some(&last) = f.block_insts(b).last() {
                for_each_target(f, last, |t| live |= self.var_live_in[t.block.index()]);
            }
            let (mut l, mut a, mut s, mut c) = (li, ai, si, ci);
            while c > c0 {
                let lo = if l > l0 { self.slot_loads[l - 1].3 } else { 0 };
                let ao = if a > a0 { self.alias_reads[a - 1].0 } else { 0 };
                let so = if s > s0 { self.slot_stores[s - 1].0 } else { 0 };
                let (co, inst) = self.call_insts[c - 1];
                if co >= lo && co >= ao && co >= so {
                    self.live_after[inst.index()] = live;
                    c -= 1;
                } else if so >= lo && so >= ao {
                    live &= !bit(self.slot_stores[s - 1].1);
                    s -= 1;
                } else if lo >= ao {
                    live |= bit(self.slot_loads[l - 1].2);
                    l -= 1;
                } else {
                    live |= 1 << self.alias_reads[a - 1].1;
                    a -= 1;
                }
            }
        }
    }

    /// Places the stack slots and the scratch area after the value slots.
    fn layout_frame(&mut self, func: &Function) -> Result<(), Error> {
        let max_frame = i64::from(i32::MAX) - 16;
        let check = |size: i64| -> Result<(), Error> {
            if size > max_frame {
                Err(Error::Unsupported(format!(
                    "%{}: stack frame is too large",
                    func.name
                )))
            } else {
                Ok(())
            }
        };
        check(func.frame_slot_size())?;
        self.choose_var_regs(func);
        let mut size = self.place_values(func);
        check(size)?;
        self.slot_disp.clear();
        for n in 0..func.num_stack_slots() {
            let slot = StackSlot::new(n);
            if func.frame_slot == Some(slot) {
                self.slot_disp.push(-(func.frame_slot_size() as i32));
                continue;
            }
            // One whose stores are all dropped is never touched.
            let bytes = match self.unread[n] {
                1 => 0,
                _ => (i64::from(func.stack_slot_size(slot)) + 7) & !7,
            };
            size += bytes;
            check(size)?;
            self.slot_disp.push(-size as i32);
        }
        let most_params = func
            .layout()
            .iter()
            .map(|&b| func.block_params(b).len())
            .max()
            .unwrap_or(0);
        // Fewer are moved without it (`moves`).
        if most_params > MOST_MOVES {
            size += 8 * most_params as i64;
            check(size)?;
            self.scratch_disp = -size as i32;
        }
        let has_pads = func.layout().iter().any(|&b| {
            func.block_insts(b).last().is_some_and(|&i| {
                matches!(
                    func.inst(i),
                    InstData::TryCall { .. } | InstData::TryCallIndirect { .. }
                )
            })
        });
        // What a `try_call` gives, while its other registers are read back.
        if has_pads {
            size += 8;
            check(size)?;
            self.ret_disp = -size as i32;
        }
        // The pinned parameters' slots, read back at landing pads and after
        // internal calls that lose them.
        let pinned = self.pinned.iter().any(Option::is_some);
        self.pinned_saved = pinned && (has_pads || !self.pin_calls.is_empty());
        let hot = &func.code_order()[..func.hot_blocks()];
        self.pinned_late = self.pinned_saved
            && !has_pads
            && hot.len() < func.layout().len()
            && !self.pin_calls.iter().any(|b| hot.contains(b));
        if self.pinned_saved {
            for k in 0..PINS.len() {
                if self.pinned[k].is_some() {
                    size += 8;
                    check(size)?;
                    self.pinned_disp[k] = -size as i32;
                }
            }
        }
        // The internal conventions save no callee-saved registers. A `SystemV`
        // function with a landing pad or an internal call must save all five,
        // since either can clobber every register before returning to its caller.
        if func.signature.call_conv.is_internal() {
            self.saved.clear();
        } else if has_pads || self.internal_calls {
            self.saved.clear();
            self.saved.extend_from_slice(&CALLEE_SAVED);
        }
        self.saved_disp = if !self.saved.is_empty() {
            size += 8 * self.saved.len() as i64;
            check(size)?;
            Some(-size as i32)
        } else {
            None
        };
        // At the frame's low end.
        size += self.outgoing;
        check(size)?;
        // `rsp` is a multiple of 16 at the calls made from here: under the
        // return address and `rbp`, or the return address alone.
        self.frame = match self.no_rbp {
            true => ((size + 7) & !15) as i32 + 8,
            false => ((size + 15) & !15) as i32,
        };
        self.late = self.no_rbp && !has_pads && self.frame_late(func);
        Ok(())
    }

    /// Whether `b` makes a call.
    fn calls_in(&self, b: Block) -> bool {
        self.call_sites.iter().any(|c| c.0 == b)
    }

    /// Whether only the blocks that call need make the frame, each at its start:
    /// they are cold, and the function ends in each. What the others keep is
    /// under the stack pointer, in the 128 bytes that System V leaves alone
    /// there (Windows does not). A value read from the stack pointer would not
    /// hold in all blocks.
    fn frame_late(&self, func: &Function) -> bool {
        const RED_ZONE: i32 = 128;
        const MOST_CALLS: usize = 8;
        let ends = |b: Block| {
            func.is_cold(b)
                && (func.block_insts(b).last()).is_some_and(|&i| {
                    matches!(func.inst(i), InstData::Return { .. } | InstData::Trap)
                })
        };
        cfg!(not(windows))
            && self.frame <= RED_ZONE
            && !self.pinned_saved
            && !self.reads_sp
            && self.call_sites.len() <= MOST_CALLS
            && self.call_sites.iter().all(|c| ends(c.0))
    }

    fn inst(
        &mut self,
        f: &Function,
        inst: Inst,
        next: Option<Block>,
        out: &mut CompiledFunction,
    ) -> Result<(), Error> {
        // `rax` stays as the last instruction left it until something writes it.
        self.avail = self.rax.take();
        // Flags from a comparison before, if nothing has changed them since.
        // Moves leave them alone.
        let flags = self.flags.take();
        let zero_flags = self.zero_flags.take();
        let a = &mut self.asm;
        let results = f.inst_results(inst);
        let result = || results[0];
        match *f.inst(inst) {
            InstData::Iconst { ty, imm } => {
                (self.flags, self.zero_flags) = (flags, zero_flags);
                let (d, unread) = self.target(f, result());
                let c = stored_const(ty, imm);
                match u32::try_from(c) {
                    Ok(c) => self.asm.mov_imm32(false, d, c as i32),
                    Err(_) => self.asm.movabs(d, c as u64),
                }
                self.done(result(), d, unread);
            }
            InstData::F64const { bits } => {
                if bits == 0
                    && let Some(x) = self.xreg_of(result())
                {
                    self.asm.xorps(x, x);
                    self.rax = self.avail;
                    return Ok(());
                }
                self.asm.movabs(RAX, bits);
                self.put(f, result());
            }
            InstData::Unary { op, arg } => {
                let w = f.value_type(arg) == Type::I64;
                if matches!(op, UnaryOp::Ineg | UnaryOp::Bnot) {
                    let (d, unread) = self.target(f, result());
                    self.ld(d, arg);
                    match op {
                        UnaryOp::Ineg => self.asm.neg(w, d),
                        _ => self.asm.not(w, d),
                    }
                    self.done(result(), d, unread);
                    return Ok(());
                }
                if matches!(op, UnaryOp::Fneg | UnaryOp::Fabs) {
                    if self.xreg_of(result()).is_some() || self.xreg_of(arg).is_some() {
                        let fd = self.xreg_of(result()).unwrap_or(XMM0);
                        self.fload(fd, arg);
                        self.asm.pcmpeqd(XMM1, XMM1);
                        if op == UnaryOp::Fneg {
                            self.asm.pshiftq_imm(true, XMM1, 63);
                            self.asm.xorps(fd, XMM1);
                        } else {
                            self.asm.pshiftq_imm(false, XMM1, 1);
                            self.asm.andps(fd, XMM1);
                        }
                        self.fdef(result(), fd);
                        self.rax = self.avail;
                        return Ok(());
                    }
                    self.ld(RAX, arg);
                    self.asm.bit_clear_or_flip(op == UnaryOp::Fneg, RAX, 63);
                    self.put(f, result());
                    return Ok(());
                }
                let src = self.fsrc(arg);
                let fd = self.xreg_of(result()).unwrap_or(XMM0);
                match op {
                    UnaryOp::Sqrt => {
                        self.asm.sse(0x51, fd, src);
                        self.fdef(result(), fd);
                        self.rax = self.avail;
                    }
                    UnaryOp::Trunc | UnaryOp::Nearest | UnaryOp::Floor | UnaryOp::Ceil => {
                        if !self.sse41 {
                            return Err(Error::Unsupported(format!(
                                "%{}: rounding a float ({op:?}) needs SSE4.1, which this \
                                 processor does not have; rounding without it is not \
                                 supported yet",
                                f.name
                            )));
                        }
                        // `roundsd`'s rounding mode; bit 3 keeps it from
                        // signalling an inexact result.
                        let mode = match op {
                            UnaryOp::Nearest => 0,
                            UnaryOp::Floor => 1,
                            UnaryOp::Ceil => 2,
                            _ => 3,
                        };
                        self.asm.roundsd(fd, src, 8 | mode);
                        self.fdef(result(), fd);
                        self.rax = self.avail;
                    }
                    UnaryOp::Ineg | UnaryOp::Bnot | UnaryOp::Fneg | UnaryOp::Fabs => {
                        unreachable!("handled above")
                    }
                }
            }
            InstData::Binary { op, args: [x, y] } => self.binary(f, op, x, y, result(), next),
            InstData::Overflow { op, args: [x, y] } => {
                let w = f.value_type(x) == Type::I64;
                let rs = f.inst_results(inst);
                let (d, unread) = self.target(f, rs[0]);
                let (x, y) = match op {
                    OverflowOp::Ssub => (x, y),
                    _ => self.ordered(d, x, y),
                };
                self.ld(d, x);
                match op {
                    OverflowOp::Sadd => self.alu_v(w, Alu::Add, d, y),
                    OverflowOp::Ssub => self.alu_v(w, Alu::Sub, d, y),
                    OverflowOp::Smul => self.imul_v(w, d, y),
                }
                if !self.unread(f, rs[1], true) {
                    self.asm.setcc(Cond::O, RCX);
                    self.def(rs[1], RCX);
                }
                // `setcc` and `mov` leave the flags alone.
                self.flags = Some((rs[1], Cond::O));
                self.done(rs[0], d, unread);
            }
            InstData::Convert { op, ty, arg } => {
                let from = f.value_type(arg);
                match op {
                    ConvertOp::Uextend | ConvertOp::Sextend => {
                        let (d, unread) = self.target(f, result());
                        self.ld_ext(size_of(from), op == ConvertOp::Sextend, d, arg);
                        self.done(result(), d, unread);
                    }
                    ConvertOp::Ireduce | ConvertOp::Bitcast => {
                        let (d, unread) = self.target(f, result());
                        if let Some(x) = self.xreg_of(result())
                            && self.avail != Some(arg)
                            && let Some(g) = self.reg_of(arg)
                        {
                            self.asm.movq_to_xmm(x, g);
                            self.rax = self.avail;
                            return Ok(());
                        }
                        self.ld(d, arg);
                        self.done(result(), d, unread);
                    }
                    ConvertOp::FcvtFromSint => {
                        let src = match from {
                            Type::I64 => self.reg_for(arg, RAX),
                            _ => {
                                self.ld_ext(size_of(from), true, RAX, arg);
                                RAX
                            }
                        };
                        let x = self.xreg_of(result()).unwrap_or(XMM0);
                        // The conversion leaves the register's other half, and
                        // so waits for whoever wrote it last.
                        self.asm.xorps(x, x);
                        self.asm.cvtsi2sd(x, src);
                        self.fdef(result(), x);
                    }
                    ConvertOp::FcvtToSint => {
                        let src = self.fsrc(arg);
                        let (d, unread) = self.target(f, result());
                        self.asm.cvttsd2si(ty == Type::I64, d, src);
                        self.done(result(), d, unread);
                    }
                }
            }
            InstData::Icmp { cc, args: [x, y] } => {
                // A bool just made from the flags, compared with 0: the flags
                // say it already. Likewise an integer ALU result whose flags
                // are still live, compared with 0.
                let c = match flags {
                    _ if self.compared.take() == Some(x) => Some(int_cond(cc)),
                    Some((v, c)) if v == x && self.konst[y.index()] == Some(0) => match cc {
                        IntCC::Eq => Some(c.invert()),
                        IntCC::Ne => Some(c),
                        _ => None,
                    },
                    _ => match zero_flags {
                        Some((v, full))
                            if v == x
                                && self.konst[y.index()] == Some(0)
                                && (full || matches!(cc, IntCC::Eq | IntCC::Ne)) =>
                        {
                            Some(int_cond(cc))
                        }
                        _ => None,
                    },
                };
                let c = c.unwrap_or_else(|| {
                    self.int_compare(f, cc, x, y);
                    int_cond(cc)
                });
                let r = result();
                if self.split != NO_SPLIT && self.split_compare(f, inst, Test::One(c)) {
                    return Ok(());
                }
                self.flags = Some((r, c));
                if let Some(jump) = self.branch_past_jump(f, r, next) {
                    self.skip = Some(jump);
                    return Ok(());
                }
                if self.unread(f, r, true) {
                    self.avail = None;
                    return Ok(());
                }
                let (d, unread) = self.target(f, r);
                self.asm.setcc(c, d);
                self.done(r, d, unread);
            }
            InstData::Fcmp { cc, args: [x, y] } => {
                let r = result();
                self.float_flags(cc, x, y);
                if self.split != NO_SPLIT {
                    let test = match float_cond(cc) {
                        Some(c) => Test::One(c),
                        None => Test::Unequal(cc == FloatCC::Ne),
                    };
                    if self.split_compare(f, inst, test) {
                        return Ok(());
                    }
                }
                let jump = self.branch_past_jump(f, r, next);
                if jump.is_some() || self.unread(f, r, true) {
                    let branch = jump.is_some()
                        || self.next_code(f).is_some_and(
                            |(i, _)| matches!(*f.inst(i), InstData::Brif { cond, .. } if cond == r),
                        );
                    if let Some(c) = float_cond(cc) {
                        self.flags = Some((r, c));
                        (self.skip, self.avail) = (jump, None);
                        return Ok(());
                    } else if branch {
                        self.unequal = Some((r, cc == FloatCC::Ne));
                        (self.skip, self.avail) = (jump, None);
                        return Ok(());
                    }
                }
                let (d, unread) = self.target(f, r);
                self.float_bool(cc, d);
                // `eq` and `ne` combine two flags into the bool, then the flags
                // are those of the combining `and` or `or`.
                self.flags = float_cond(cc).map(|c| (r, c));
                self.done(r, d, unread);
            }
            InstData::Select { cond, args: [x, y] } => {
                let (d, unread) = self.target(f, result());
                let on_flags = flags.is_some_and(|(v, _)| v == cond);
                // Whether the bool is in its place, not only in the flags.
                let Span { home, last, .. } = self.span[cond.index()];
                let placed = !on_flags || home >= SHARED || last > self.ord;
                if placed
                    && let (Some(kx), Some(ky)) = (self.konst[x.index()], self.konst[y.index()])
                    && let Some(scale) = [1, 2, 4, 8]
                        .iter()
                        .position(|&by| kx.checked_sub(ky) == Some(by))
                    && let ValueDef::Result(by, 0) = f.value_def(cond)
                    && matches!(f.inst(by), InstData::Icmp { .. } | InstData::Fcmp { .. })
                    && self.konst[cond.index()].is_none()
                {
                    // One of two constants, by a bool: `c * scale + y`. Only
                    // the bool's low byte may be set (`low_byte_only`).
                    let at = self.held(cond);
                    self.asm.movzx(Size::S8, d, at);
                    self.asm.lea_scaled(d, d, scale as u8, ky);
                    if d == RAX {
                        self.avail = None;
                    }
                    self.flags = flags;
                } else if let Some((v, c)) = flags
                    && v == cond
                {
                    // (`mov`s leave the flags alone.)
                    self.ld(d, x);
                    let y = self.rm(y, RCX);
                    self.asm.cmov(c.invert(), d, y);
                    self.flags = flags;
                } else {
                    let size = size_of(f.value_type(cond));
                    // Not `rax` for the condition if the result goes there.
                    let c = if d == RAX {
                        self.ld(RDX, cond);
                        RDX
                    } else {
                        self.reg_for(cond, RDX)
                    };
                    self.ld(d, x);
                    let y = self.rm(y, RCX);
                    let a = &mut self.asm;
                    a.test(size, c, c);
                    a.cmov(Cond::E, d, y);
                }
                self.done(result(), d, unread);
            }
            InstData::Load {
                ty,
                access,
                signed,
                addr,
                offset,
                ..
            } => {
                // Ordinary loads preserve flags. A byte used only as the
                // next branch condition can set them directly at the load.
                self.flags = flags;
                self.zero_flags = zero_flags;
                if let Some(v) = self.forwarded(inst) {
                    self.take(f, result(), v);
                    return Ok(());
                }
                let m = if let Some((slot, off)) = stack_addr_fold(f, addr, offset) {
                    self.slot_mem(slot, off)
                } else {
                    match self.folded_addr(f, addr, offset) {
                        FoldedAddr::Base(base, disp) => mem(self.reg_for(base, RCX), disp),
                        FoldedAddr::Sib(base, idx, scale, disp) => {
                            let b = self.reg_for(base, RCX);
                            let i = self.reg_for(idx, RDX);
                            let (b, i) = self.sib_regs(b, i, scale);
                            if let Some(x) = self.xreg_of(result()) {
                                self.asm.movsd_load_sib(x, b, i, scale, disp);
                                self.rax = self.avail;
                                return Ok(());
                            }
                            let (d, unread) = self.target(f, result());
                            if access == ty || !signed {
                                self.asm.movzx_sib(size_of(access), d, b, i, scale, disp);
                            } else {
                                self.asm.movsx_sib(size_of(access), d, b, i, scale, disp);
                            }
                            self.done(result(), d, unread);
                            return Ok(());
                        }
                    }
                };
                let r = result();
                if access == Type::I8
                    && !signed
                    && self.span[r.index()].uses == 1
                    && let Some((next, _)) = self.next_code(f)
                    && matches!(f.inst(next), InstData::Brif { cond, .. } if *cond == r)
                {
                    self.asm.alu_imm_sized(Size::S8, Alu::Cmp, m, 0);
                    self.flags = Some((r, Cond::NE));
                    self.zero_flags = None;
                    self.rax = self.avail;
                    return Ok(());
                }
                if access == ty && self.span[r.index()].uses == 1 && self.fold_load(f, ty, r, m) {
                    return Ok(());
                }
                if let Some(x) = self.xreg_of(r) {
                    self.asm.movsd_load(x, m);
                    self.rax = self.avail;
                    return Ok(());
                }
                let (d, unread) = self.target(f, r);
                if access == ty || !signed {
                    self.asm.movzx(size_of(access), d, m);
                } else {
                    self.asm.movsx(size_of(access), d, m);
                }
                self.done(r, d, unread);
            }
            InstData::Store {
                access,
                value,
                addr,
                offset,
            } => {
                (self.flags, self.zero_flags) = (flags, zero_flags);
                if let Some((slot, off)) = stack_addr_fold(f, addr, offset) {
                    let m = self.slot_mem(slot, off);
                    if let Some(x) = self.xreg_of(value) {
                        self.asm.movsd_store(m, x);
                        self.rax = self.avail;
                    } else if let Some(c) = self.konst[value.index()] {
                        self.asm.mov_imm_sized(size_of(access), m, c);
                        self.rax = self.avail;
                    } else {
                        let src = self.reg_for(value, RAX);
                        self.asm.mov_store(size_of(access), m, src);
                        self.rax = if src == RAX { Some(value) } else { self.avail };
                    }
                    return Ok(());
                }
                match self.folded_addr(f, addr, offset) {
                    FoldedAddr::Base(base, disp) => {
                        if let Some(x) = self.xreg_of(value) {
                            let b = self.reg_for(base, RCX);
                            self.asm.movsd_store(mem(b, disp), x);
                            self.rax = self.avail;
                            return Ok(());
                        }
                        let k = self.konst[value.index()];
                        // Not `rax` for the address if the value goes there.
                        let value_in_rax = k.is_none()
                            && self.reg_of(value).is_none()
                            && self.avail != Some(value);
                        let b = if self.avail == Some(base) && value_in_rax {
                            self.ld(RCX, base);
                            RCX
                        } else {
                            self.reg_for(base, RCX)
                        };
                        if let Some(c) = k {
                            self.asm.mov_imm_sized(size_of(access), mem(b, disp), c);
                            self.rax = self.avail;
                        } else {
                            let src = self.reg_for(value, RAX);
                            self.asm.mov_store(size_of(access), mem(b, disp), src);
                            self.rax = if src == RAX { Some(value) } else { self.avail };
                        }
                    }
                    FoldedAddr::Sib(base, idx, scale, disp) => {
                        if let Some(x) = self.xreg_of(value) {
                            let b = self.reg_for(base, RCX);
                            let i = self.reg_for(idx, RDX);
                            let (b, i) = self.sib_regs(b, i, scale);
                            self.asm.movsd_store_sib(b, i, scale, disp, x);
                            self.rax = self.avail;
                            return Ok(());
                        }
                        let k = self.konst[value.index()];
                        let value_in_rax = k.is_none()
                            && self.reg_of(value).is_none()
                            && self.avail != Some(value);
                        let b = if self.avail == Some(base) && value_in_rax {
                            self.ld(RCX, base);
                            RCX
                        } else {
                            self.reg_for(base, RCX)
                        };
                        let i = if self.avail == Some(idx) && value_in_rax {
                            self.ld(RDX, idx);
                            RDX
                        } else {
                            self.reg_for(idx, RDX)
                        };
                        let (b, i) = self.sib_regs(b, i, scale);
                        if let Some(c) = k {
                            self.asm
                                .mov_imm_sized_sib(size_of(access), b, i, scale, disp, c);
                            self.rax = self.avail;
                        } else {
                            let src = self.reg_for(value, RAX);
                            self.asm
                                .mov_store_sib(size_of(access), b, i, scale, disp, src);
                            self.rax = if src == RAX { Some(value) } else { self.avail };
                        }
                    }
                }
            }
            InstData::StackAddr { slot: ss, offset } => {
                let (d, unread) = self.target(f, result());
                self.asm.lea(
                    true,
                    d,
                    frame_at!(self, self.slot_disp[ss.index()] + offset),
                );
                self.done(result(), d, unread);
            }
            InstData::StackLoad {
                ty,
                slot: ss,
                offset,
            } => {
                (self.flags, self.zero_flags) = (flags, zero_flags);
                if let Some(v) = self.forwarded(inst) {
                    self.take(f, result(), v);
                    return Ok(());
                }
                if self.var_xreg[ss.index()] != NO_REG {
                    self.fdef(result(), Xmm(self.var_xreg[ss.index()]));
                    self.rax = self.avail;
                    return Ok(());
                }
                let at = frame_at!(self, self.slot_disp[ss.index()] + offset);
                if let Some(x) = self.xreg_of(result()) {
                    let held = self.xmm_of_slot(ss);
                    match held {
                        Some(h) if h == x => {}
                        Some(h) => self.asm.movaps(x, h),
                        None => self.asm.movsd_load(x, at),
                    }
                    if self.slot_uses[ss.index()] != u32::MAX {
                        self.note_slot(ss, x);
                    }
                    self.rax = self.avail;
                    return Ok(());
                }
                let (d, unread) = self.target(f, result());
                match self.var_reg[ss.index()] {
                    NO_REG => self.asm.movzx(size_of(ty), d, at),
                    g => self.asm.mov_load(Size::S64, d, Gpr(g)),
                }
                self.done(result(), d, unread);
            }
            InstData::StackStore {
                value,
                slot: ss,
                offset,
            } => {
                (self.flags, self.zero_flags) = (flags, zero_flags);
                if self.write_only(ss) {
                    self.rax = self.avail;
                    return Ok(());
                }
                if self.var_reg[ss.index()] != NO_REG {
                    let g = Gpr(self.var_reg[ss.index()]);
                    self.ld(g, value);
                    self.rax = self.avail;
                    return Ok(());
                }
                if self.var_xreg[ss.index()] != NO_REG {
                    let x = Xmm(self.var_xreg[ss.index()]);
                    self.fload(x, value);
                    self.forget_xmm(x);
                    self.rax = self.avail;
                    return Ok(());
                }
                let private = self.slot_uses[ss.index()] != u32::MAX;
                if private
                    && let Some((i, _)) = self.next_code(f)
                    && matches!(*f.inst(i), InstData::StackStore { slot, .. } if slot == ss)
                {
                    // Written again right away.
                    self.rax = self.avail;
                    return Ok(());
                }
                let at = frame_at!(self, self.slot_disp[ss.index()] + offset);
                if let Some(x) = self.xreg_of(value) {
                    let held = self.slot_xmms & (1 << (x.0 - 8)) != 0
                        && self.xmm_slot[usize::from(x.0 - 8)] == ss.index() as u32;
                    if !held {
                        self.asm.movsd_store(at, x);
                        self.forget_slot(ss);
                        if private {
                            self.note_slot(ss, x);
                        }
                    }
                    self.rax = self.avail;
                    return Ok(());
                }
                self.forget_slot(ss);
                let size = size_of(f.value_type(value));
                if let Some(c) = self.konst[value.index()] {
                    self.asm.mov_imm_sized(size, at, c);
                    self.rax = self.avail;
                } else {
                    let src = self.reg_for(value, RAX);
                    self.asm.mov_store(size, at, src);
                    self.rax = if src == RAX { Some(value) } else { self.avail };
                }
            }
            InstData::Call { func, args } => {
                let ext = f.func_ref(func);
                let live = self.call_live(inst, ext.sig.call_conv);
                self.sync_vars(true, live);
                self.call(f, Target::Func(ext.id), &ext.sig, args, out)?;
                self.after_call(ext.sig.call_conv, live, false);
                self.call_result(f, inst);
            }
            InstData::CallIndirect {
                sig,
                callee: target,
                args,
            } => {
                let s = f.sig_ref(sig);
                let live = self.call_live(inst, s.call_conv);
                self.sync_vars(true, live);
                self.call(f, Target::Value(target), s, args, out)?;
                self.after_call(s.call_conv, live, false);
                self.call_result(f, inst);
            }
            InstData::TryCall { func, args, dests } => {
                let ext = f.func_ref(func);
                let keep = self.try_keep(f, dests, ext.sig.call_conv);
                self.sync_vars(true, keep);
                self.call(f, Target::Func(ext.id), &ext.sig, args, out)?;
                let normal = f.try_dests(dests).normal;
                self.after_try_call(f, inst, &ext.sig, normal, next);
            }
            InstData::TryCallIndirect {
                sig,
                callee: target,
                args,
                dests,
            } => {
                let s = f.sig_ref(sig);
                let keep = self.try_keep(f, dests, s.call_conv);
                self.sync_vars(true, keep);
                self.call(f, Target::Value(target), s, args, out)?;
                let normal = f.try_dests(dests).normal;
                self.after_try_call(f, inst, s, normal, next);
            }
            InstData::BrTable { index, table } => self.br_table(f, (index, table), next, out)?,
            InstData::IsLinked { func } => {
                let r = result();
                let id = f.func_ref(func).id;
                let near = self.near.get(id.index()).copied().unwrap_or(false);
                if near
                    && self.span[r.index()].uses == 1
                    && let Some((brif, _)) = self.next_code(f)
                    && let InstData::Brif {
                        cond,
                        then_dest,
                        else_dest,
                    } = *f.inst(brif)
                    && cond == r
                    && then_dest.args.is_empty()
                    && else_dest.args.is_empty()
                {
                    out.link_tests.push((self.asm.pos() as u32, id));
                    self.asm.jmp_near(self.labels[else_dest.block.index()]);
                    if Some(self.goto[then_dest.block.index()]) != next {
                        self.asm.jmp(self.labels[then_dest.block.index()]);
                    }
                    self.skip = Some(brif);
                    return Ok(());
                }
                // What its cell holds.
                out.links_read.push(id);
                let a = &mut self.asm;
                a.movabs(RAX, 0);
                out.relocs.push(Reloc {
                    offset: a.pos() as u32 - 8,
                    func: id,
                    near: false,
                });
                a.load64(RAX, mem(RAX, 0));
                self.put(f, r);
            }
            InstData::GetFramePointer if self.no_rbp => {
                let (d, unread) = self.target(f, result());
                self.asm.lea(true, d, mem(RSP, self.made));
                self.done(result(), d, unread);
            }
            InstData::GetFramePointer => self.def(result(), RBP),
            InstData::GetStackPointer => self.def(result(), RSP),
            InstData::AtomicLoad { ty, addr } => {
                self.ld(RCX, addr);
                let a = &mut self.asm;
                a.movzx(size_of(ty), RAX, mem(RCX, 0));
                self.put(f, result());
            }
            InstData::AtomicStore { value, addr } => {
                self.ld(RCX, addr);
                self.ld(RAX, value);
                let a = &mut self.asm;
                a.xchg(size_of(f.value_type(value)), mem(RCX, 0), RAX);
            }
            InstData::AtomicRmw { op, addr, value } => {
                let size = size_of(f.value_type(value));
                let m = mem(RCX, 0);
                self.ld(RCX, addr);
                self.ld(RDX, value);
                let a = &mut self.asm;
                let alu = match op {
                    AtomicRmwOp::Add | AtomicRmwOp::Sub | AtomicRmwOp::Xchg => {
                        match op {
                            AtomicRmwOp::Xchg => a.xchg(size, m, RDX),
                            AtomicRmwOp::Sub => {
                                a.neg(true, RDX);
                                a.lock_xadd(size, m, RDX);
                            }
                            _ => a.lock_xadd(size, m, RDX),
                        }
                        self.def(result(), RDX);
                        return Ok(());
                    }
                    AtomicRmwOp::And => Alu::And,
                    AtomicRmwOp::Or => Alu::Or,
                    AtomicRmwOp::Xor => Alu::Xor,
                };
                // A compare-and-swap loop: `rax` holds what was last seen.
                a.movzx(size, RAX, m);
                let again = a.new_label();
                a.bind(again);
                a.mov_load(Size::S64, RSI, RAX);
                a.alu(true, alu, RSI, RDX);
                a.lock_cmpxchg(size, m, RSI);
                a.jcc(Cond::NE, again);
                self.put(f, result());
            }
            InstData::AtomicCas {
                addr,
                expected,
                replacement,
            } => {
                self.ld(RCX, addr);
                self.ld(RAX, expected);
                self.ld(RDX, replacement);
                let a = &mut self.asm;
                a.lock_cmpxchg(size_of(f.value_type(expected)), mem(RCX, 0), RDX);
                self.put(f, result());
            }
            InstData::Fence => a.mfence(),
            InstData::CompilerFence => {
                (self.flags, self.zero_flags) = (flags, zero_flags);
                self.rax = self.avail;
            }
            InstData::Jump { dest } => {
                self.block_args(f, dest);
                if let Some(head) = self.small_head(f, dest.block) {
                    self.rax = None;
                    self.slot_xmms = 0;
                    return self.block_code(f, head, next, out);
                }
                if Some(self.goto[dest.block.index()]) != next {
                    self.asm.jmp(self.labels[dest.block.index()]);
                } else if dest.args.is_empty() {
                    self.keep_flags(flags, zero_flags);
                }
            }
            InstData::Brif {
                cond,
                mut then_dest,
                mut else_dest,
            } => {
                if self.split != NO_SPLIT {
                    let s = self.splits[self.split].1;
                    (then_dest.block, else_dest.block) = (s.then_to, s.else_to);
                }
                let to = self.goto[then_dest.block.index()];
                if to == self.goto[else_dest.block.index()]
                    && then_dest.args.is_empty()
                    && else_dest.args.is_empty()
                {
                    // To one place, as blocks that only jump on make no code.
                    self.unequal = None;
                    if Some(to) != next {
                        self.asm.jmp(self.labels[to.index()]);
                    }
                    return Ok(());
                }
                // (No edge to a block that keeps them has arguments, so no move
                // comes after.)
                self.keep_flags(flags, zero_flags);
                // The condition under which `cond` is true, in the flags.
                let test = match (flags, self.unequal.take()) {
                    (Some((v, c)), _) if v == cond => Test::One(c),
                    (_, Some((v, ne))) => {
                        debug_assert_eq!(v, cond);
                        Test::Unequal(ne)
                    }
                    _ if zero_flags.is_some_and(|(v, _)| v == cond) => Test::One(Cond::NE),
                    _ => {
                        let size = size_of(f.value_type(cond));
                        let c = self.reg_for(cond, RAX);
                        self.asm.test(size, c, c);
                        (self.flags, self.zero_flags) = (None, None);
                        Test::One(Cond::NE)
                    }
                };
                let to_then = Some(self.goto[then_dest.block.index()]) == next;
                let to_next = Some(self.goto[else_dest.block.index()]) == next;
                let then_stays = self.no_moves(f, then_dest);
                let else_stays = self.no_moves(f, else_dest);
                // Branch directly to a then block needing no moves. Otherwise
                // an else edge with arguments would force a jump to a jump.
                // Where neither comes next, the one mostly taken gets the jump
                // that is alone on its way: back in a loop, not to cold code.
                let mostly = |b: Block| (self.asm.is_bound(self.labels[b.index()]), !f.is_cold(b));
                let (then_to, else_to) = (then_dest.block, else_dest.block);
                if then_stays
                    && (to_next || !else_stays || !to_then && mostly(then_to) > mostly(else_to))
                {
                    self.jump_if(test, self.labels[then_dest.block.index()]);
                    self.block_args(f, else_dest);
                    if !to_next {
                        self.asm.jmp(self.labels[else_dest.block.index()]);
                    }
                    return Ok(());
                }
                let to_else = if else_stays {
                    self.labels[else_dest.block.index()]
                } else {
                    self.asm.new_label()
                };
                self.jump_if(test.invert(), to_else);
                self.block_args(f, then_dest);
                if !to_then || !else_stays {
                    self.asm.jmp(self.labels[then_dest.block.index()]);
                }
                if !else_stays {
                    self.avail = None;
                    self.asm.bind(to_else);
                    self.block_args(f, else_dest);
                    if !to_next {
                        self.asm.jmp(self.labels[else_dest.block.index()]);
                    }
                }
            }
            InstData::Return { args } => {
                if let Some(&v) = f.list(args).first() {
                    if f.value_type(v) == Type::F64 {
                        self.fload(XMM0, v);
                    } else {
                        self.ld(RAX, v);
                    }
                }
                if let Some(disp) = self.saved_disp {
                    for (k, &r) in self.saved.iter().enumerate() {
                        self.asm.load64(r, frame_at!(self, disp + 8 * k as i32));
                    }
                }
                if f.signature.call_conv.is_internal() {
                    if self.made > 0 {
                        self.asm.alu_imm(true, Alu::Add, RSP, self.made);
                    }
                    self.asm.ret();
                } else {
                    self.asm.leave_ret();
                }
            }
            InstData::Trap => a.ud2(),
        }
        Ok(())
    }

    fn binary(
        &mut self,
        f: &Function,
        op: BinaryOp,
        x: Value,
        y: Value,
        r: Value,
        next: Option<Block>,
    ) {
        let opcode = match op {
            BinaryOp::Fadd => Some(0x58),
            BinaryOp::Fmul => Some(0x59),
            BinaryOp::Fsub => Some(0x5c),
            BinaryOp::Fdiv => Some(0x5e),
            _ => None,
        };
        if let Some(opcode) = opcode {
            // In the result's own register, which is neither operand's (their
            // intervals meet here), else in `xmm0`.
            let d = self.xreg_of(r).unwrap_or(XMM0);
            self.fload(d, x);
            let src = self.fsrc(y);
            self.asm.sse(opcode, d, src);
            self.fdef(r, d);
            return;
        }
        let ty = f.value_type(x);
        let w = ty == Type::I64;
        let narrow = ty.bits() < 32;
        match op {
            BinaryOp::Fadd | BinaryOp::Fmul | BinaryOp::Fsub | BinaryOp::Fdiv => {
                unreachable!("done above")
            }
            BinaryOp::Iadd | BinaryOp::Isub | BinaryOp::Band | BinaryOp::Bor | BinaryOp::Bxor => {
                let alu = match op {
                    BinaryOp::Iadd => Alu::Add,
                    BinaryOp::Isub => Alu::Sub,
                    BinaryOp::Band => Alu::And,
                    BinaryOp::Bor => Alu::Or,
                    _ => Alu::Xor,
                };
                if op == BinaryOp::Band
                    && let Some((shift, a, n)) = shifted_bit(f, x)
                    && self.no_code[shift.index()]
                    && self.konst[x.index()].is_none()
                {
                    self.test_bit_at(w, a, n, r);
                    return;
                }
                if op == BinaryOp::Band && !narrow && self.masked_equal(f, x, y, r) {
                    return;
                }
                // `x & y` that only the next instruction reads, from the flags.
                if op == BinaryOp::Band
                    && !narrow
                    && x != y
                    && let (x, y) = self.mask_last(f, x, y)
                    // (A constant from a block laid out later is not folded.)
                    && self.konst[x.index()].is_none()
                    // (`fold_bit_tests` drops the constant of a cleared bit,
                    // either operand, where it does not see that the test
                    // comes next.)
                    && self.span[x.index()].uses > 0
                    && (self.konst[y.index()].is_some()
                        || self.span[y.index()].uses > 0
                        || high_bit(f, y).is_some())
                    && (self.unread(f, r, true)
                        || self.konst[y.index()].is_some() && self.tested_next(f, r, next))
                {
                    self.test_bits(f, w, x, y, r);
                    return;
                }
                if let Some((x, _, op, bit)) = self.changed_bit(f, op, x, y) {
                    let (d, unread) = self.target(f, r);
                    self.ld(d, x);
                    self.asm.bit_op(op, d, bit);
                    self.done(r, d, unread);
                    return;
                }
                debug_assert!(
                    [x, y].iter().all(|v| self.span[v.index()].uses > 0),
                    "{r:?} reads a constant dropped by `fold_bit_tests`"
                );
                let (d, unread) = self.target(f, r);
                let (x, y) = if commutes(op) {
                    let (x, y) = self.ordered(d, x, y);
                    if (d == RAX && self.avail == Some(y) && self.avail != Some(x))
                        || (self.konst[x.index()].is_some() && self.konst[y.index()].is_none())
                    {
                        (y, x)
                    } else {
                        (x, y)
                    }
                } else {
                    (x, y)
                };
                match (op, self.konst[y.index()], self.reg_of(x), self.reg_of(y)) {
                    (BinaryOp::Band, Some(0), _, _) => {
                        self.asm.alu(false, Alu::Xor, d, d);
                    }
                    (
                        BinaryOp::Iadd | BinaryOp::Isub | BinaryOp::Bor | BinaryOp::Bxor,
                        Some(0),
                        _,
                        _,
                    )
                    | (BinaryOp::Band, Some(-1), _, _) => {
                        self.ld(d, x);
                    }
                    // `movzx d, x` for the low 8 or 16 bits: no move first.
                    (BinaryOp::Band, Some(c @ (0xff | 0xffff)), Some(xr), _)
                        if !narrow && d != xr && self.avail != Some(x) =>
                    {
                        let size = if c == 0xff { Size::S8 } else { Size::S16 };
                        self.asm.movzx(size, d, xr);
                    }
                    // `lea d, [x + c]`: no move first.
                    (BinaryOp::Iadd, Some(c), Some(xr), _)
                        if d != RAX && d != xr && self.avail != Some(x) =>
                    {
                        self.asm.lea(w, d, mem(xr, c));
                    }
                    // `lea d, [x + y]`: 3-operand add of two registers without a move.
                    // (`RSP` cannot be a SIB index: put it in `base`, or fall back if both are `RSP`.)
                    (BinaryOp::Iadd, None, Some(xr), Some(yr))
                        if d != RAX
                            && d != xr
                            && d != yr
                            && !(xr == RSP && yr == RSP)
                            && self.konst[x.index()].is_none()
                            && self.avail != Some(x)
                            && self.avail != Some(y) =>
                    {
                        let (b, i) = if yr == RSP { (yr, xr) } else { (xr, yr) };
                        self.asm.lea_sib(w, d, b, i, 0, 0);
                    }
                    _ => {
                        self.ld(d, x);
                        let full = matches!(op, BinaryOp::Band | BinaryOp::Bor | BinaryOp::Bxor);
                        if ty == Type::I8 && full {
                            // In the low byte only, for the flags.
                            match self.konst[y.index()] {
                                Some(c) => self.asm.alu_imm_sized(Size::S8, alu, d, c),
                                None => self.asm.alu_sized(Size::S8, alu, d, self.held(y)),
                            }
                        } else {
                            self.alu_v(w, alu, d, y);
                        }
                        if !narrow || ty == Type::I8 && full {
                            self.zero_flags = Some((r, full));
                        }
                    }
                }
                self.done(r, d, unread);
            }
            BinaryOp::Imul => {
                let (d, unread) = self.target(f, r);
                let (x, y) = self.ordered(d, x, y);
                // Put any constant in `y` so the immediate fast paths below see it.
                let (x, y) = if (d == RAX && self.avail == Some(y) && self.avail != Some(x))
                    || (self.konst[x.index()].is_some() && self.konst[y.index()].is_none())
                {
                    (y, x)
                } else {
                    (x, y)
                };
                if let Some(c) = self.konst[y.index()]
                    && self.konst[x.index()].is_none()
                {
                    let xr = self
                        .reg_of(x)
                        .filter(|&g| g != RSP && self.avail != Some(x));
                    match c {
                        0 => self.asm.alu(false, Alu::Xor, d, d),
                        1 => self.ld(d, x),
                        2 if xr.is_some() => {
                            let xr = xr.unwrap();
                            self.asm.lea_sib(w, d, xr, xr, 0, 0);
                        }
                        3 | 5 | 9 if xr.is_some() => {
                            let xr = xr.unwrap();
                            let scale = match c {
                                3 => 1,
                                5 => 2,
                                _ => 3,
                            };
                            self.asm.lea_sib(w, d, xr, xr, scale, 0);
                        }
                        c if c > 0 && (c as u32).is_power_of_two() => {
                            self.ld(d, x);
                            self.asm
                                .shift_imm(w, Shift::Shl, d, c.trailing_zeros() as u8);
                        }
                        _ => {
                            let src = self.held(x);
                            self.asm.imul_imm(w, d, src, c);
                        }
                    }
                } else {
                    self.ld(d, x);
                    self.imul_v(w, d, y);
                }
                self.done(r, d, unread);
            }
            BinaryOp::Umulhi => {
                // `rdx:rax = rax * m`: the one that is in `rax` stays there. A
                // constant, second, is made there (`fold_bit_tests`).
                let wide = wide_const(f, y);
                let (x, y) = if self.avail == Some(y) || wide.is_some() {
                    (y, x)
                } else {
                    (x, y)
                };
                let m = match self.reg_of(y) {
                    Some(g) if self.konst[y.index()].is_none() && self.only_rax != Some(y) => g,
                    _ => {
                        self.ld(RCX, y);
                        RCX
                    }
                };
                match wide {
                    Some(c) => self.imm64(RAX, c),
                    None => self.ld(RAX, x),
                }
                self.asm.mul_wide(true, false, m);
                self.avail = None;
                self.def(r, RDX);
                self.rax = None;
            }
            BinaryOp::Sdiv | BinaryOp::Srem | BinaryOp::Udiv | BinaryOp::Urem => {
                let signed = matches!(op, BinaryOp::Sdiv | BinaryOp::Srem);
                let is_div = matches!(op, BinaryOp::Sdiv | BinaryOp::Udiv);
                // The quotient and the remainder of the same operands, one
                // after the other, come from one division.
                let mut other = None;
                if let Some((next, _)) = self.next_code(f)
                    && let InstData::Binary {
                        op: op2,
                        args: [x2, y2],
                    } = *f.inst(next)
                    && (x2, y2) == (x, y)
                    && op2 == pair_of(op)
                {
                    self.skip = Some(next);
                    other = Some(f.inst_results(next)[0]);
                }
                let (q, rem) = if is_div {
                    (Some(r), other)
                } else {
                    (other, Some(r))
                };
                self.q_first = is_div;
                self.divide(f, signed, x, y, q, rem);
            }
            BinaryOp::Ishl | BinaryOp::Sshr | BinaryOp::Ushr | BinaryOp::Rotr => {
                let size = size_of(ty);
                let (d, unread) = self.target(f, r);
                match op {
                    BinaryOp::Sshr if narrow => self.ld_ext(size, true, d, x),
                    BinaryOp::Ushr if narrow => self.ld_ext(size, false, d, x),
                    _ => self.ld(d, x),
                }
                let shift = match op {
                    BinaryOp::Ishl => Shift::Shl,
                    BinaryOp::Sshr => Shift::Sar,
                    BinaryOp::Rotr => Shift::Ror,
                    _ => Shift::Shr,
                };
                // The amount is taken modulo the width, as `shl` does for 32
                // and 64 bits and the mask below does for narrower ones.
                if let Some(c) = self.konst[y.index()] {
                    let amount = c as u32 & (ty.bits() - 1);
                    if amount != 0 {
                        self.asm.shift_imm(w, shift, d, amount as u8);
                    }
                } else {
                    self.ld(RCX, y);
                    let a = &mut self.asm;
                    if narrow {
                        a.alu_imm(false, Alu::And, RCX, ty.bits() as i32 - 1);
                    }
                    a.shift_cl(w, shift, d);
                }
                self.done(r, d, unread);
            }
        }
    }

    /// `x op y` as a change of one bit of the first value given, if that is
    /// what the second, a constant, makes of it.
    fn changed_bit(
        &self,
        f: &Function,
        op: BinaryOp,
        x: Value,
        y: Value,
    ) -> Option<(Value, Value, BitOp, u8)> {
        if !self.bit_consts {
            return None;
        }
        let bit = |y: Value| match op {
            BinaryOp::Band => clear_bit(f, y).map(|b| (BitOp::Clear, b)),
            BinaryOp::Bor => high_bit(f, y).map(|b| (BitOp::Set, b)),
            BinaryOp::Bxor => high_bit(f, y).map(|b| (BitOp::Flip, b)),
            _ => None,
        };
        let (x, y, (op, bit)) = match bit(y) {
            Some(b) => (x, y, b),
            None => (y, x, bit(x)?),
        };
        (x != y && self.konst[x.index()].is_none()).then_some((x, y, op, bit))
    }

    /// `(x & m) == c`, or `!=`, where `m` has all the bits of `c` and `r` is
    /// the `x & m`, used only by the comparison, which comes next. The same
    /// `x` have `(x - c) & m == 0`: if `x` has the bits of `c`, the subtraction
    /// just clears them; and adding `c` to a word with no bit of `m` just sets
    /// them. That is a `lea` and a `test`, where `x` is still needed and would
    /// be copied first. Gives whether it was done.
    fn masked_equal(&mut self, f: &Function, x: Value, y: Value, r: Value) -> bool {
        let (Some(m), None) = (self.konst[y.index()], self.konst[x.index()]) else {
            return false;
        };
        if self.span[r.index()].uses != 1 {
            return false;
        }
        let Some((next, _)) = self.next_code(f) else {
            return false;
        };
        let InstData::Icmp {
            cc: IntCC::Eq | IntCC::Ne,
            args: [t, c],
        } = *f.inst(next)
        else {
            return false;
        };
        let Some(c) = self.konst[c.index()].filter(|&c| c != 0 && c != i32::MIN && c & !m == 0)
        else {
            return false;
        };
        let at = match self.reg_of(x) {
            _ if self.avail == Some(x) => RAX,
            Some(g) if self.only_rax != Some(x) && self.reg_of(r) != Some(g) => g,
            _ => return false,
        };
        if t != r {
            return false;
        }
        // A mask below 0 has all the upper bits.
        let w = m < 0 && f.value_type(x) == Type::I64;
        self.asm.lea(w, RCX, mem(at, -c));
        self.asm.test_imm(w, RCX.into(), m);
        self.rax = self.avail;
        self.compared = Some(r);
        true
    }

    /// The operands of `x & y`, one that is an immediate or a `high_bit` last.
    fn mask_last(&self, f: &Function, x: Value, y: Value) -> (Value, Value) {
        let mask = |v: Value| self.konst[v.index()].is_some() || high_bit(f, v).is_some();
        if mask(x) && !mask(y) { (y, x) } else { (x, y) }
    }

    /// Sets the flags for `x & y`, the bool `r`. (`fold_bit_tests` counts on
    /// a `high_bit` not being read here.)
    fn test_bits(&mut self, f: &Function, w: bool, x: Value, y: Value, r: Value) {
        let at = |me: &Self, x: Value| -> Rm {
            if me.avail == Some(x) {
                RAX.into()
            } else {
                me.place(x)
            }
        };
        let mut set = Cond::NE;
        self.rax = self.avail;
        if let Some(c) = self.konst[y.index()] {
            self.asm.test_imm(w, at(self, x), c);
        } else if let Some(bit) = high_bit(f, y) {
            self.asm.bt_imm(at(self, x), bit);
            set = Cond::B;
        } else {
            let (x, y) = if self.avail == Some(y) {
                (y, x)
            } else {
                (x, y)
            };
            let size = if w { Size::S64 } else { Size::S32 };
            let y = self.reg_for(y, RCX);
            let x = self.reg_for(x, RAX);
            self.asm.test(size, x, y);
            if x == RAX {
                self.rax = None;
            }
        }
        self.flags = Some((r, set));
    }

    /// Sets the flags for bit `n`, modulo the width, of `x`: the bool `r`.
    fn test_bit_at(&mut self, w: bool, x: Value, n: Value, r: Value) {
        self.rax = self.avail;
        // (In registers both: with one in memory, `bt` counts on from there.)
        let spare = if self.avail == Some(n) { RCX } else { RAX };
        let n = self.reg_for(n, RCX);
        let x = self.reg_for(x, spare);
        self.asm.bt(w, x, n);
        if x == RAX {
            self.rax = None;
        }
        self.flags = Some((r, Cond::B));
    }

    /// Computes `x / y` into `q` and `x % y` into `rem`, those wanted.
    fn divide(
        &mut self,
        f: &Function,
        signed: bool,
        x: Value,
        y: Value,
        q: Option<Value>,
        rem: Option<Value>,
    ) {
        let ty = f.value_type(x);
        let w = ty == Type::I64;
        let bits = ty.bits();
        let by = self.konst[y.index()].filter(|_| matches!(ty, Type::I32 | Type::I64));
        if let Some(c) = by
            && self.divide_by_const(f, ty, signed, w, bits, x, c, q, rem)
        {
            return;
        }
        let size = size_of(ty);
        let divisor: Rm = if ty.bits() >= 32
            && self.konst[y.index()].is_none()
            && self.only_rax != Some(y)
            && self.xreg_of(y).is_none()
            && match self.reg_of(y) {
                Some(g) => g != RAX && g != RDX,
                None => true,
            } {
            self.place(y)
        } else {
            self.ld_ext(size, signed, RCX, y);
            RCX.into()
        };
        self.ld_ext(size, signed, RAX, x);
        let a = &mut self.asm;
        if signed && q.is_none() && ty.bits() >= 32 {
            // `srem(INT_MIN, -1)` is 0 and must not trap with `#DE`.
            let do_div = a.new_label();
            let done = a.new_label();
            a.alu_imm(w, Alu::Cmp, divisor, -1);
            a.jcc(Cond::NE, do_div);
            a.alu(false, Alu::Xor, RDX, RDX);
            a.jmp(done);
            a.bind(do_div);
            a.sign_extend_rax(w);
            a.div(w, true, divisor);
            a.bind(done);
        } else {
            if signed {
                a.sign_extend_rax(w);
            } else {
                a.alu(false, Alu::Xor, RDX, RDX);
            }
            a.div(w, signed, divisor);
        }
        self.def_quotient_remainder(f, ty, q, rem, self.q_first);
    }

    /// After a division: `q` from `rax`, `rem` from `rdx`, in the order of
    /// their instructions. The second may take the first's register if the
    /// first is never read, so it is written last.
    fn def_quotient_remainder(
        &mut self,
        f: &Function,
        ty: Type,
        q: Option<Value>,
        rem: Option<Value>,
        q_first: bool,
    ) {
        self.avail = None;
        if q.is_none()
            && let Some(rem) = rem
            && self.only_tested(f, rem)
        {
            let size = if ty == Type::I64 {
                Size::S64
            } else {
                Size::S32
            };
            self.asm.test(size, RDX, RDX);
            self.flags = Some((rem, Cond::NE));
            self.rax = None;
            return;
        }
        let q_first = q_first && q.is_some();
        if q_first {
            self.def(q.expect("q"), RAX);
        }
        if let Some(rem) = rem {
            self.def(rem, RDX);
        }
        if let Some(q) = q
            && !q_first
        {
            self.def(q, RAX);
        }
        self.rax = q;
    }

    /// Whether all that is read of `r`, a result of the instruction being
    /// emitted, is whether it is 0, by the next instruction.
    fn only_tested(&self, f: &Function, r: Value) -> bool {
        let Some((next, _)) = self.next_code(f) else {
            return false;
        };
        let tests = match *f.inst(next) {
            InstData::Icmp {
                cc: IntCC::Eq | IntCC::Ne,
                args: [x, y],
            } => x == r && self.konst[y.index()] == Some(0),
            InstData::Brif { cond, .. } => cond == r,
            _ => false,
        };
        tests && self.unread(f, r, false)
    }

    /// Division by the constant `c` without `div`, if `c` is not one it must
    /// trap on (0, or -1 for a signed quotient, which overflows on the
    /// minimum). Where only the quotient or only the remainder is asked for,
    /// it is computed in its own register.
    #[allow(clippy::too_many_arguments)]
    fn divide_by_const(
        &mut self,
        f: &Function,
        ty: Type,
        signed: bool,
        w: bool,
        bits: u32,
        x: Value,
        c: i32,
        q: Option<Value>,
        rem: Option<Value>,
    ) -> bool {
        let d = c as i64;
        let unit = if signed {
            d == 1 || (d == -1 && q.is_none())
        } else {
            (if w { d as u64 } else { d as u32 as u64 }) == 1
        };
        if unit {
            // By 1 (or -1, the remainder only): the quotient is `x`, the
            // remainder 0.
            if let Some(q) = q {
                self.ld(RAX, x);
                self.def(q, RAX);
            }
            if let Some(rem) = rem {
                self.asm.alu(false, Alu::Xor, RDX, RDX);
                self.def(rem, RDX);
            }
            self.rax = q;
            return true;
        }
        use divide::{Signed, Unsigned};
        let sign = bits as u8 - 1;
        let mask = |k: u32| ((1u64 << k) - 1) as i32;
        let how = if signed {
            divide::signed(d, bits).map(Ok)
        } else {
            divide::unsigned(if w { d as u64 } else { d as u32 as u64 }, bits).map(Err)
        };
        let Some(how) = how else {
            return false;
        };
        // `x`: in its own register, if the division does not write that.
        let n = match self.reg_of(x) {
            Some(g) if g != RAX && g != RDX && self.only_rax != Some(x) => g,
            _ => {
                self.ld(RCX, x);
                RCX
            }
        };
        self.avail = None;
        let tested = q.is_none() && rem.is_some_and(|rem| self.only_tested(f, rem));
        if tested
            && let Ok(Signed::Pow2 { k, .. }) | Err(Unsigned::Pow2 { k }) = how
            && k <= 31
        {
            self.asm.test_imm(w, n.into(), mask(k));
            self.flags = rem.map(|rem| (rem, Cond::NE));
            return true;
        }
        // Where the one result goes; of two, the quotient is made in `rax` and
        // the remainder in `rdx`.
        let one = q.xor(rem);
        let (d, unread) = match one.map(|r| self.target(f, r)) {
            Some((d, unread)) if d != RDX => (d, unread),
            _ => (RAX, false),
        };
        let by_mask = matches!(how, Err(Unsigned::Pow2 { .. }));
        // The quotient's register; and, if there is a remainder, that of the
        // multiple of `c` to take from `x`.
        let (qd, m) = match q {
            Some(_) => (d, RDX),
            None => (RAX, RAX),
        };
        match how {
            Ok(Signed::Pow2 { k, neg }) => {
                // n + (n < 0 ? 2^k - 1 : 0), rounding towards zero.
                let qd = if qd == n { RAX } else { qd };
                let a = &mut self.asm;
                a.mov_load(Size::S64, qd, n);
                if k > 1 {
                    a.shift_imm(w, Shift::Sar, qd, sign);
                }
                a.shift_imm(w, Shift::Shr, qd, sign + 1 - k as u8);
                a.alu(w, Alu::Add, qd, n);
                if rem.is_some() {
                    if m != qd {
                        a.mov_load(Size::S64, m, qd);
                    }
                    if k <= 31 {
                        a.alu_imm(w, Alu::And, m, (-(1i64 << k)) as i32);
                    } else {
                        a.shift_imm(w, Shift::Sar, m, k as u8);
                        a.shift_imm(w, Shift::Shl, m, k as u8);
                    }
                }
                if q.is_some() {
                    a.shift_imm(w, Shift::Sar, qd, k as u8);
                    if neg {
                        a.neg(w, qd);
                    }
                }
                if qd != d
                    && let Some(q) = one.filter(|_| rem.is_none())
                {
                    self.done(q, qd, false);
                    return true;
                }
            }
            Ok(Signed::Magic {
                magic,
                shift,
                add,
                neg,
            }) => {
                if w {
                    self.imm64(RAX, magic);
                } else {
                    self.asm.mov_imm32(false, RAX, magic as i32);
                }
                let a = &mut self.asm;
                a.mul_wide(w, true, n);
                if add {
                    a.alu(w, if neg { Alu::Sub } else { Alu::Add }, RDX, n);
                }
                if shift > 0 {
                    a.shift_imm(w, Shift::Sar, RDX, shift as u8);
                }
                // Plus one if the quotient is negative. For a divisor above
                // 0 that is when `x` is, which is known before the product.
                let src = if neg { RDX } else { n };
                if qd != src {
                    a.mov_load(Size::S64, qd, src);
                }
                a.shift_imm(w, Shift::Shr, qd, sign);
                a.alu(w, Alu::Add, qd, RDX);
                if rem.is_some() {
                    a.imul_imm(w, m, qd, c);
                }
            }
            Err(Unsigned::Pow2 { k }) => {
                let a = &mut self.asm;
                if q.is_some() {
                    if qd != n {
                        a.mov_load(Size::S64, qd, n);
                    }
                    a.shift_imm(w, Shift::Shr, qd, k as u8);
                }
                if rem.is_some() {
                    let rd = if q.is_some() { RDX } else { d };
                    if rd != n {
                        a.mov_load(Size::S64, rd, n);
                    }
                    if k <= 31 {
                        a.alu_imm(w, Alu::And, rd, mask(k));
                    } else {
                        a.shift_imm(w, Shift::Shl, rd, 64 - k as u8);
                        a.shift_imm(w, Shift::Shr, rd, 64 - k as u8);
                    }
                }
            }
            Err(Unsigned::Magic { magic, shift, add }) => {
                if w {
                    self.imm64(RAX, magic as i64);
                } else {
                    self.asm.mov_imm32(false, RAX, magic as u32 as i32);
                }
                let a = &mut self.asm;
                a.mul_wide(w, false, n);
                if add {
                    if qd != n {
                        a.mov_load(Size::S64, qd, n);
                    }
                    a.alu(w, Alu::Sub, qd, RDX);
                    a.shift_imm(w, Shift::Shr, qd, 1);
                    a.alu(w, Alu::Add, qd, RDX);
                } else {
                    a.mov_load(Size::S64, qd, RDX);
                }
                if shift > 0 {
                    a.shift_imm(w, Shift::Shr, qd, shift as u8);
                }
                if rem.is_some() {
                    a.imul_imm(w, m, qd, c);
                }
            }
        }
        let a = &mut self.asm;
        match (one, rem) {
            (Some(q), None) => self.done(q, d, unread),
            (Some(rem), _) => {
                if tested {
                    a.alu(w, Alu::Cmp, n, RAX);
                    self.flags = Some((rem, Cond::NE));
                    return true;
                }
                if by_mask {
                } else if d == RAX {
                    a.neg(w, RAX);
                    a.alu(w, Alu::Add, RAX, n);
                } else {
                    if d != n {
                        a.mov_load(Size::S64, d, n);
                    }
                    a.alu(w, Alu::Sub, d, RAX);
                }
                self.done(rem, d, unread);
            }
            (None, _) => {
                if !by_mask {
                    a.neg(w, RDX);
                    a.alu(w, Alu::Add, RDX, n);
                }
                self.def_quotient_remainder(f, ty, q, rem, self.q_first);
            }
        }
        true
    }

    /// Folds a single-use, exact-width load `r` from `m` directly into the
    /// immediately following instruction's memory operand when legal.
    fn fold_load(&mut self, f: &Function, ty: Type, r: Value, m: Mem) -> bool {
        if ty.bits() < 32 {
            return false;
        }
        let Some((next_inst, k_next)) = self.next_code(f) else {
            return false;
        };
        let w = ty == Type::I64;
        match *f.inst(next_inst) {
            InstData::Icmp { cc, args: [x, y] } if x != y && (x == r || y == r) => {
                let nr = f.inst_results(next_inst)[0];
                if y == r && self.konst[x.index()].is_none() {
                    let m = if m.base == RAX {
                        self.asm.mov_load(Size::S64, RCX, RAX);
                        mem(RCX, m.disp)
                    } else {
                        m
                    };
                    let xr = self.reg_for(x, RAX);
                    self.asm.alu(w, Alu::Cmp, xr, m);
                    self.finish_folded_icmp(f, next_inst, k_next, nr, int_cond(cc));
                    return true;
                }
                if x == r && self.konst[y.index()].is_none() {
                    let m = if m.base == RAX {
                        self.asm.mov_load(Size::S64, RCX, RAX);
                        mem(RCX, m.disp)
                    } else {
                        m
                    };
                    let yr = self.reg_for(y, RAX);
                    self.asm.alu(w, Alu::Cmp, yr, m);
                    self.finish_folded_icmp(f, next_inst, k_next, nr, int_cond(swap_cc(cc)));
                    return true;
                }
                false
            }
            InstData::Binary { op, args: [x, y] } if x != y => {
                let nr = f.inst_results(next_inst)[0];
                if op.is_float() {
                    if y != r {
                        return false;
                    }
                    let opcode = match op {
                        BinaryOp::Fadd => 0x58,
                        BinaryOp::Fmul => 0x59,
                        BinaryOp::Fsub => 0x5c,
                        BinaryOp::Fdiv => 0x5e,
                        _ => return false,
                    };
                    let d = self.xreg_of(nr).unwrap_or(XMM0);
                    self.fload(d, x);
                    self.asm.sse(opcode, d, m);
                    self.fdef(nr, d);
                    self.flags = None;
                    self.zero_flags = None;
                    self.rax = self.avail;
                    self.skip = Some(next_inst);
                    return true;
                }
                let alu = match op {
                    BinaryOp::Iadd => Some(Alu::Add),
                    BinaryOp::Isub => Some(Alu::Sub),
                    BinaryOp::Band => Some(Alu::And),
                    BinaryOp::Bor => Some(Alu::Or),
                    BinaryOp::Bxor => Some(Alu::Xor),
                    BinaryOp::Imul => None,
                    _ => return false,
                };
                let other = if y == r {
                    x
                } else if x == r && commutes(op) {
                    y
                } else {
                    return false;
                };
                // (With no use left, it is a bit that `test_bits` tests.)
                if self.konst[other.index()].is_some() || self.span[other.index()].uses == 0 {
                    return false;
                }
                let (saved_pos, saved_ord) = (self.pos, self.ord);
                self.pos = k_next;
                self.ord += (k_next - saved_pos) as u32;
                let (d, unread) = self.target(f, nr);
                let other_in_d = (d == RAX && self.avail == Some(other))
                    || (d != RAX && self.reg_of(other) == Some(d) && self.only_rax != Some(other));
                if d == m.base && !other_in_d {
                    self.pos = saved_pos;
                    self.ord = saved_ord;
                    return false;
                }
                self.ld(d, other);
                self.flags = None;
                if let Some(alu) = alu {
                    self.asm.alu(w, alu, d, m);
                    let full = matches!(op, BinaryOp::Band | BinaryOp::Bor | BinaryOp::Bxor);
                    self.zero_flags = Some((nr, full));
                } else {
                    self.asm.imul(w, d, m);
                    self.zero_flags = None;
                }
                self.done(nr, d, unread);
                self.pos = saved_pos;
                self.ord = saved_ord;
                self.skip = Some(next_inst);
                true
            }
            _ => false,
        }
    }

    fn finish_folded_icmp(
        &mut self,
        f: &Function,
        next_inst: Inst,
        k_next: usize,
        nr: Value,
        c: Cond,
    ) {
        let (saved_pos, saved_ord) = (self.pos, self.ord);
        self.pos = k_next;
        self.ord += (k_next - saved_pos) as u32;
        self.flags = Some((nr, c));
        self.zero_flags = None;
        if self.split != NO_SPLIT && self.split_compare(f, next_inst, Test::One(c)) {
            // (Only the first of the two can follow what is folded into it.)
            self.flags = None;
            self.rax = None;
        } else if self.unread(f, nr, true) {
            self.avail = None;
            self.rax = None;
        } else {
            let (d, unread) = self.target(f, nr);
            self.asm.setcc(c, d);
            self.done(nr, d, unread);
        }
        self.pos = saved_pos;
        self.ord = saved_ord;
        self.skip = Some(next_inst);
    }

    /// Sets the flags for `x cc y`.
    fn int_compare(&mut self, f: &Function, _cc: IntCC, x: Value, y: Value) {
        let ty = f.value_type(x);
        if ty.bits() < 32 {
            let size = size_of(ty);
            let xr = self.reg_for(x, RAX);
            match self.konst[y.index()] {
                Some(c) => self.asm.alu_imm_sized(size, Alu::Cmp, xr, c),
                None => self.asm.alu_sized(size, Alu::Cmp, xr, self.held(y)),
            }
            return;
        }
        let w = ty == Type::I64;
        if self.konst[y.index()] == Some(0) && self.konst[x.index()].is_none() {
            if let Some(xr) = self.reg_of(x).filter(|_| self.only_rax != Some(x)) {
                self.asm.test(size_of(ty), xr, xr);
                return;
            }
            if self.avail == Some(x) {
                self.asm.test(size_of(ty), RAX, RAX);
                return;
            }
        }
        let xr = self.reg_for(x, RAX);
        self.alu_v(w, Alu::Cmp, xr, y);
    }

    /// Sets the flags for `x cc y`, with the operands swapped for less-than:
    /// `ucomisd` sets ZF, PF and CF all for unordered operands, and `a` and
    /// `ae` are false then.
    fn float_flags(&mut self, cc: FloatCC, x: Value, y: Value) {
        let (first, second) = match cc {
            FloatCC::Lt | FloatCC::Le => (y, x),
            _ => (x, y),
        };
        let a = match self.xreg_of(first) {
            Some(r) => r,
            None => {
                self.fload(XMM0, first);
                XMM0
            }
        };
        let b = self.fsrc(second);
        self.asm.ucomisd(a, b);
    }

    /// After `float_flags`, leaves `x cc y` in `d`'s low byte (0 or 1, the
    /// rest unspecified).
    #[inline(never)]
    fn float_bool(&mut self, cc: FloatCC, d: Gpr) {
        let a = &mut self.asm;
        match cc {
            FloatCC::Eq => {
                a.setcc(Cond::E, d);
                a.setcc(Cond::NP, RCX);
                a.alu_sized(Size::S8, Alu::And, d, RCX);
            }
            FloatCC::Ne => {
                a.setcc(Cond::NE, d);
                a.setcc(Cond::P, RCX);
                a.alu_sized(Size::S8, Alu::Or, d, RCX);
            }
            FloatCC::Gt | FloatCC::Lt => a.setcc(Cond::A, d),
            FloatCC::Ge | FloatCC::Le => a.setcc(Cond::AE, d),
            FloatCC::Ordered => a.setcc(Cond::NP, d),
            FloatCC::Unordered => a.setcc(Cond::P, d),
        }
    }

    /// Whether parameter `p` has what is passed for it, `x`, where it is.
    fn same_place(&self, x: Value, p: Value) -> bool {
        let same = match self.reg_of(p) {
            Some(g) => self.reg_of(x) == Some(g),
            None => self.xreg_of(p).is_some() && self.xreg_of(p) == self.xreg_of(x),
        };
        same && self.only_rax != Some(x) && self.konst[x.index()].is_none()
    }

    /// Whether the edge `call` needs no move, as far as is cheap to tell.
    #[inline(always)]
    fn no_moves(&self, f: &Function, call: BlockCall) -> bool {
        call.args.is_empty() || self.all_in_place(f, call)
    }

    fn all_in_place(&self, f: &Function, call: BlockCall) -> bool {
        (f.list(call.args).iter().zip(f.block_params(call.block)))
            .all(|(&x, &p)| x == p || self.span[p.index()].uses == 0 || self.same_place(x, p))
    }

    /// Copies a branch's arguments to its destination's parameters, as a parallel
    /// move: through the scratch area when an argument is itself one of those
    /// parameters.
    fn block_args(&mut self, f: &Function, call: BlockCall) {
        self.moves(f.list(call.args), f.block_params(call.block));
    }

    /// Copies each of `args` to the parameter in the same place, all at once.
    fn moves(&mut self, args: &[Value], params: &[Value]) {
        let overlap = args
            .iter()
            .zip(params)
            .any(|(&x, &p)| x != p && params.contains(&x));
        if !overlap {
            for (&x, &p) in args.iter().zip(params) {
                if x != p && !self.same_place(x, p) {
                    match (self.reg_of(p), self.xreg_of(p)) {
                        (Some(g), _) => self.ld(g, x),
                        (_, Some(r)) => self.fload(r, x),
                        _ if self.span[p.index()].uses == 0 => {}
                        _ => self.move_to(slot!(self, p), x),
                    }
                }
            }
            return;
        }
        // Resolve parallel moves by physical location when they fit on the
        // stack, breaking cycles with `rcx` (GPR/slot) or `xmm0` (XMM).
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Loc {
            Gpr(Gpr),
            Xmm(Xmm),
            Slot(i32),
            Imm(i32),
        }
        if args.len() > MOST_MOVES {
            for (n, (&x, &p)) in args.iter().zip(params).enumerate() {
                if self.span[p.index()].uses != 0 {
                    self.move_to(frame_at!(self, self.scratch_disp + 8 * n as i32), x);
                }
            }
            for (n, &p) in params.iter().enumerate() {
                if self.span[p.index()].uses != 0 {
                    self.asm
                        .load64(RAX, frame_at!(self, self.scratch_disp + 8 * n as i32));
                    self.avail = None;
                    self.def(p, RAX);
                }
            }
            return;
        }
        let mut pending = [(Loc::Imm(0), Loc::Imm(0)); MOST_MOVES];
        let mut len = 0usize;
        for (&x, &p) in args.iter().zip(params) {
            if x == p || self.span[p.index()].uses == 0 {
                continue;
            }
            let dst = match (self.reg_of(p), self.xreg_of(p)) {
                (Some(g), _) => Loc::Gpr(g),
                (_, Some(r)) => Loc::Xmm(r),
                _ => Loc::Slot(self.disp[p.index()]),
            };
            let src = match self.konst[x.index()] {
                Some(c) => Loc::Imm(c),
                None if self.only_rax == Some(x) => Loc::Gpr(RAX),
                None => match (self.reg_of(x), self.xreg_of(x)) {
                    (Some(g), _) => Loc::Gpr(g),
                    (_, Some(r)) => Loc::Xmm(r),
                    _ if self.avail == Some(x) => Loc::Gpr(RAX),
                    _ => Loc::Slot(self.disp[x.index()]),
                },
            };
            if src != dst {
                pending[len] = (src, dst);
                len += 1;
            }
        }
        // `saved`: a cycle's value is in `xmm0`, which a move between slots must
        // then leave alone. When only cycles are left they share nothing, and
        // one is done before the next is broken: one value is saved at a time.
        let emit = |a: &mut Asm, src: Loc, dst: Loc, saved: bool| match (src, dst) {
            (Loc::Imm(c), Loc::Gpr(d)) => a.mov_imm32(true, d, c),
            (Loc::Imm(c), Loc::Slot(d)) => a.mov_imm32(true, frame_at!(self, d), c),
            (Loc::Imm(c), Loc::Xmm(d)) => {
                if c == 0 {
                    a.xorps(d, d);
                } else {
                    a.mov_imm32(true, RCX, c);
                    a.movq_to_xmm(d, RCX);
                }
            }
            (Loc::Gpr(s), Loc::Gpr(d)) => a.mov_load(Size::S64, d, s),
            (Loc::Gpr(s), Loc::Slot(d)) => a.store64(frame_at!(self, d), s),
            (Loc::Gpr(s), Loc::Xmm(d)) => a.movq_to_xmm(d, s),
            (Loc::Xmm(s), Loc::Xmm(d)) => a.movaps(d, s),
            (Loc::Xmm(s), Loc::Slot(d)) => a.movsd_store(frame_at!(self, d), s),
            (Loc::Xmm(s), Loc::Gpr(d)) => a.movq_from_xmm(d, s),
            (Loc::Slot(s), Loc::Gpr(d)) => a.load64(d, frame_at!(self, s)),
            (Loc::Slot(s), Loc::Xmm(d)) => a.movsd_load(d, frame_at!(self, s)),
            (Loc::Slot(s), Loc::Slot(d)) if saved => {
                a.load64(RCX, frame_at!(self, s));
                a.store64(frame_at!(self, d), RCX);
            }
            (Loc::Slot(s), Loc::Slot(d)) => {
                a.movsd_load(XMM0, frame_at!(self, s));
                a.movsd_store(frame_at!(self, d), XMM0);
            }
            (_, Loc::Imm(_)) => unreachable!("destination is never an immediate"),
        };
        let mut saved = false;
        while len > 0 {
            if let Some(i) = (0..len).find(|&i| {
                let dst = pending[i].1;
                (0..len).all(|j| j == i || pending[j].0 != dst)
            }) {
                let (src, dst) = pending[i];
                emit(&mut self.asm, src, dst, saved);
                len -= 1;
                pending[i] = pending[len];
            } else {
                // Every remaining destination is also a source: break a cycle.
                let (_, dst0) = pending[0];
                let scratch = if matches!(dst0, Loc::Xmm(_)) {
                    Loc::Xmm(XMM0)
                } else {
                    Loc::Gpr(RCX)
                };
                emit(&mut self.asm, dst0, scratch, false);
                saved = scratch == Loc::Xmm(XMM0);
                for m in &mut pending[..len] {
                    if m.0 == dst0 {
                        m.0 = scratch;
                    }
                }
            }
        }
        self.avail = None;
    }

    /// Copies all 64 bits of `v` to `m`.
    fn move_to(&mut self, m: Mem, v: Value) {
        match self.konst[v.index()] {
            Some(c) => self.asm.mov_imm32(true, m, c),
            None if self.xreg_of(v).is_some() => {
                let x = Xmm(self.xreg[v.index()]);
                self.asm.movsd_store(m, x);
            }
            None => match self.reg_of(v) {
                Some(g) if self.avail != Some(v) => self.asm.store64(m, g),
                _ => {
                    self.ld(RAX, v);
                    self.asm.store64(m, RAX);
                }
            },
        }
    }

    /// Passes the arguments and calls.
    fn call(
        &mut self,
        f: &Function,
        target: Target,
        sig: &Signature,
        args: ValueList,
        out: &mut CompiledFunction,
    ) -> Result<(), Error> {
        if sig.returns.len() > 1 {
            return Err(Error::Unsupported(format!(
                "%{}: a call with more than one return value is not supported yet",
                f.name
            )));
        }
        let conv = sig.call_conv;
        let step = match conv {
            CallConv::Pinned => f.pinned_step(args).unwrap_or(0),
            _ => 0,
        };
        self.lost = (f.pins_lost(conv, args), step);
        if self.pinned_late && self.lost.0.contains(&true) {
            self.save_pins();
        }
        self.call_args(f, args, conv)?;
        if conv == CallConv::Pinned {
            self.pass_pins(f, args);
        }
        // From here on `rax` holds the callee, then whatever the call left.
        let callee_in_rax = self.avail;
        self.avail = None;
        match target {
            Target::Value(v) => {
                self.avail = callee_in_rax;
                let pin = self.pinned.iter().position(|&p| p == Some(v));
                let pin = pin.filter(|_| conv == CallConv::Pinned);
                let g = match self.reg_of(v) {
                    _ if let Some(k) = pin => {
                        self.pin_in_rax(k);
                        RAX
                    }
                    // Not one an argument has taken: values live up to a call
                    // keep out of those (`clobbers`).
                    Some(g) if self.avail != Some(v) => {
                        debug_assert!(!INT_ARGS.contains(&g));
                        g
                    }
                    _ => {
                        self.ld(RAX, v);
                        RAX
                    }
                };
                self.avail = None;
                self.asm.call(g);
            }
            Target::Func(func) => {
                out.callees.add(func, sig, &mut self.seen_callees);
                let a = &mut self.asm;
                let near = self.near.get(func.index()).copied().unwrap_or(false);
                if near {
                    a.call_rel32();
                } else {
                    a.movabs(RAX, 0);
                    a.call_through_rax();
                }
                // The 4-byte displacement, or the 8-byte address before
                // `call [rax]`.
                let offset = a.pos() as u32 - if near { 4 } else { 10 };
                out.relocs.push(Reloc { offset, func, near });
            }
        }
        if conv.is_internal() {
            let &(_, loc) = self.starts.last().expect("the call's own");
            out.internal_calls.push((self.asm.pos() as u32, loc));
        }
        Ok(())
    }

    /// After a `try_call`'s `call`: records its landing pad, then passes the
    /// result and the arguments to the normal destination.
    fn after_try_call(
        &mut self,
        f: &Function,
        inst: Inst,
        sig: &Signature,
        normal: BlockCall,
        next: Option<Block>,
    ) {
        let stub = self.asm.new_label();
        self.pads.push((self.asm.pos() as u32, stub));
        self.pad_stubs.push((stub, inst));
        // (Registers come back after the return address, which the landing pad
        // is found by.)
        let live = self.var_live_in.get(normal.block.index()).copied();
        self.after_call(sig.call_conv, live.unwrap_or(0), true);
        let params = f.block_params(normal.block);
        let returns = sig.returns.len();
        let args = f.list(normal.args);
        if args.is_empty() {
            if returns == 1 {
                if sig.returns[0] == Type::F64 {
                    self.fdef(params[0], XMM0);
                } else {
                    self.def(params[0], RAX);
                }
            }
        } else {
            if returns == 1 {
                if sig.returns[0] == Type::F64 {
                    self.asm.movsd_store(frame_at!(self, self.ret_disp), XMM0);
                } else {
                    self.asm.store64(frame_at!(self, self.ret_disp), RAX);
                }
            }
            self.moves(args, &params[returns..]);
            if returns == 1 {
                self.asm.load64(RAX, frame_at!(self, self.ret_disp));
                self.avail = None;
                self.def(params[0], RAX);
            }
        }
        if Some(self.goto[normal.block.index()]) != next {
            self.asm.jmp(self.labels[normal.block.index()]);
        }
    }

    /// A bounds check, then a jump through a table of offsets in the code.
    fn br_table(
        &mut self,
        f: &Function,
        (index, table): (Value, JumpTable),
        next: Option<Block>,
        out: &mut CompiledFunction,
    ) -> Result<(), Error> {
        let jt = f.jump_table(table);
        let Ok(n) = i32::try_from(jt.targets.len()) else {
            return Err(Error::Unsupported(format!(
                "%{}: a jump table this large",
                f.name
            )));
        };
        // Where each edge enters: the block, or a stub that passes arguments.
        let edge = |me: &mut Self, c: BlockCall, stubs: &mut Vec<(Label, BlockCall)>| {
            if c.args.is_empty() {
                me.labels[c.block.index()]
            } else {
                let l = me.asm.new_label();
                stubs.push((l, c));
                l
            }
        };
        let mut stubs = std::mem::take(&mut self.jt_stubs);
        stubs.clear();
        let mut targets = std::mem::take(&mut self.jt_targets);
        targets.clear();
        let default = edge(self, jt.default, &mut stubs);
        for &c in &jt.targets {
            targets.push(edge(self, c, &mut stubs));
        }
        self.ld_ext(size_of(f.value_type(index)), false, RAX, index);
        if n <= 1 {
            // No table: the default, or a compare with 0.
            // The block laid out next is fallen through to.
            let falls = |c: BlockCall| stubs.is_empty() && Some(self.goto[c.block.index()]) == next;
            let to_default = falls(jt.default);
            let to_first = jt.targets.first().is_some_and(|&c| falls(c));
            let a = &mut self.asm;
            if n == 1 {
                a.test(Size::S64, RAX, RAX);
                if to_first {
                    a.jcc(Cond::NE, default);
                } else {
                    a.jcc(Cond::E, targets[0]);
                }
            }
            if !to_default && !to_first {
                a.jmp(default);
            }
            self.avail = None;
            for &(l, c) in &stubs {
                self.asm.bind(l);
                self.block_args(f, c);
                self.asm.jmp(self.labels[c.block.index()]);
            }
            self.jt_stubs = stubs;
            self.jt_targets = targets;
            return Ok(());
        }
        let a = &mut self.asm;
        let start = a.new_label();
        a.alu_imm(true, Alu::Cmp, RAX, n);
        a.jcc(Cond::AE, default);
        a.lea_label(RCX, start);
        a.movsxd_index4(RAX, RCX, RAX);
        a.alu(true, Alu::Add, RAX, RCX);
        a.jmp_reg(RAX);
        self.avail = None;
        for &(l, c) in &stubs {
            self.asm.bind(l);
            self.block_args(f, c);
            self.asm.jmp(self.labels[c.block.index()]);
        }
        let a = &mut self.asm;
        a.align(4);
        a.bind(start);
        let data_start = a.pos() as u32;
        for &t in &targets {
            a.table_entry(start, t);
        }
        if a.pos() as u32 > data_start {
            out.data.push((data_start, a.pos() as u32));
        }
        self.jt_stubs = stubs;
        self.jt_targets = targets;
        Ok(())
    }

    /// Puts the arguments in their registers, but for those `pass_pins` does.
    fn call_args(&mut self, f: &Function, args: ValueList, conv: CallConv) -> Result<(), Error> {
        if conv == CallConv::Win64 {
            self.win64_args(f, args);
            return Ok(());
        }
        let (mut ints, mut floats) = (0, 0);
        for &x in &f.list(args)[pins_of(conv)..] {
            if f.value_type(x) == Type::F64 {
                if floats == FLOAT_ARGS {
                    return Err(too_many_args(f, "arguments in a call"));
                }
                self.fload(Xmm(floats as u8), x);
                floats += 1;
            } else {
                let Some(&r) = INT_ARGS.get(ints) else {
                    return Err(too_many_args(f, "arguments in a call"));
                };
                self.ld(r, x);
                ints += 1;
            }
        }
        Ok(())
    }

    /// Puts the arguments of a `CallConv::Win64` call in their places: those on
    /// the stack first, through `rcx`, which is the first one's register.
    fn win64_args(&mut self, f: &Function, args: ValueList) {
        let args = f.list(args);
        for (n, &x) in args.iter().enumerate().skip(WIN64_ARGS.len()) {
            let at = mem(RSP, 8 * n as i32);
            if let Some(c) = self.konst[x.index()] {
                self.asm.mov_imm32(true, at, c);
            } else if self.avail == Some(x) {
                self.asm.store64(at, RAX);
            } else {
                self.ld(RCX, x);
                self.asm.store64(at, RCX);
            }
        }
        for (n, (&x, r)) in args.iter().zip(WIN64_ARGS).enumerate() {
            if f.value_type(x) == Type::F64 {
                self.fload(Xmm(n as u8), x);
            } else {
                self.ld(r, x);
            }
        }
    }

    fn call_result(&mut self, f: &Function, inst: Inst) {
        if let Some(&r) = f.inst_results(inst).first() {
            if f.value_type(r) == Type::F64 {
                self.fdef(r, XMM0);
            } else {
                self.put(f, r);
            }
        }
    }
    /// `[rbp/rsp + slot_disp + off]`, falling back to `lea rcx, [rsp + slot]`
    /// and `[rcx + off]` if `frame + slot_disp + off` overflows `i32`.
    fn slot_mem(&mut self, slot: StackSlot, off: i32) -> Mem {
        let base_disp = self.slot_disp[slot.index()];
        if let Some(disp) = base_disp.checked_add(off) {
            if !self.no_rbp {
                return mem(RBP, disp);
            }
            if let Some(sp_disp) = self.made.checked_add(disp) {
                return mem(RSP, sp_disp);
            }
        }
        self.asm.lea(true, RCX, frame_at!(self, base_disp));
        mem(RCX, off)
    }

    /// Ensures `index != RSP` for x86-64 SIB encoding (where `index == 4`
    /// means no index): swaps `(base, index)` for `scale == 0`, otherwise
    /// copies `RSP` into `RDX` (which `rdx_clobbers` keeps free here).
    fn sib_regs(&mut self, base: Gpr, index: Gpr, scale: u8) -> (Gpr, Gpr) {
        if index != RSP {
            return (base, index);
        }
        if scale == 0 && base != RSP {
            return (index, base);
        }
        self.asm.mov_load(Size::S64, RDX, RSP);
        (base, RDX)
    }

    /// How a `Load`/`Store` addresses memory, after `fold_addrs`.
    fn folded_addr(&self, f: &Function, addr: Value, offset: i32) -> FoldedAddr {
        if self.konst[addr.index()].is_some() {
            return FoldedAddr::Base(addr, offset);
        }
        let ValueDef::Result(ai, 0) = f.value_def(addr) else {
            return FoldedAddr::Base(addr, offset);
        };
        if !self.no_code[ai.index()] {
            return FoldedAddr::Base(addr, offset);
        }
        let InstData::Binary {
            op: BinaryOp::Iadd,
            args: [a, b],
        } = *f.inst(ai)
        else {
            return FoldedAddr::Base(addr, offset);
        };
        if let Some((base, c)) = match (self.konst[a.index()], self.konst[b.index()]) {
            (None, Some(c)) => Some((a, c)),
            (Some(c), None) => Some((b, c)),
            _ => None,
        } {
            return FoldedAddr::Base(base, offset + c);
        }
        let scaled = |v: Value| -> Option<(Value, u8)> {
            if self.konst[v.index()].is_some() {
                return None;
            }
            let ValueDef::Result(si, 0) = f.value_def(v) else {
                return None;
            };
            if !self.no_code[si.index()] {
                return None;
            }
            scale_of(f, &self.konst, si)
        };
        if let Some((idx, scale)) = scaled(b) {
            FoldedAddr::Sib(a, idx, scale, offset)
        } else if let Some((idx, scale)) = scaled(a) {
            FoldedAddr::Sib(b, idx, scale, offset)
        } else {
            FoldedAddr::Sib(a, b, 0, offset)
        }
    }
}

enum FoldedAddr {
    Base(Value, i32),
    Sib(Value, Value, u8, i32),
}

/// Which bit is set in `v`, a constant with only that one set, if it is not an
/// immediate (`konst`).
fn high_bit(f: &Function, v: Value) -> Option<u8> {
    let ValueDef::Result(inst, 0) = f.value_def(v) else {
        return None;
    };
    match *f.inst(inst) {
        InstData::Iconst { ty: Type::I64, imm } if imm.count_ones() == 1 => {
            Some(imm.trailing_zeros() as u8).filter(|&b| b >= 31)
        }
        _ => None,
    }
}

/// The value of `v`, a 64-bit constant that is no immediate.
fn wide_const(f: &Function, v: Value) -> Option<i64> {
    let ValueDef::Result(inst, 0) = f.value_def(v) else {
        return None;
    };
    match *f.inst(inst) {
        InstData::Iconst { ty: Type::I64, imm } if i32::try_from(imm).is_err() => Some(imm),
        _ => None,
    }
}

/// Which bit is clear in `v`, a constant with all others set, if it is not an
/// immediate.
fn clear_bit(f: &Function, v: Value) -> Option<u8> {
    let ValueDef::Result(inst, 0) = f.value_def(v) else {
        return None;
    };
    match *f.inst(inst) {
        InstData::Iconst { ty: Type::I64, imm } if imm.count_zeros() == 1 => {
            Some(imm.trailing_ones() as u8).filter(|&b| b >= 31)
        }
        _ => None,
    }
}

/// Where `v` is `a >> n`, logical, of 32 or 64 bits: the shift, `a` and `n`.
fn shifted_bit(f: &Function, v: Value) -> Option<(Inst, Value, Value)> {
    let ValueDef::Result(shift, 0) = f.value_def(v) else {
        return None;
    };
    match *f.inst(shift) {
        InstData::Binary {
            op: BinaryOp::Ushr,
            args: [a, n],
        } if matches!(f.value_type(v), Type::I32 | Type::I64) => Some((shift, a, n)),
        _ => None,
    }
}

/// Whether `v` is a constant of `high_bit` or `clear_bit`.
fn is_bit_const(f: &Function, v: Value) -> bool {
    high_bit(f, v).is_some() || clear_bit(f, v).is_some()
}

fn is_iadd(f: &Function, v: Value) -> bool {
    matches!(
        f.value_def(v),
        ValueDef::Result(i, 0) if matches!(f.inst(i), InstData::Binary { op: BinaryOp::Iadd, .. })
    )
}

/// If `inst` is `idx << 1|2|3` or `idx * 2|4|8` (with `idx` not a constant),
/// returns `(idx, scale)` where `scale` is 1, 2, or 3.
fn scale_of(f: &Function, konst: &[Option<i32>], inst: Inst) -> Option<(Value, u8)> {
    let InstData::Binary { op, args: [x, y] } = *f.inst(inst) else {
        return None;
    };
    match op {
        BinaryOp::Ishl => {
            if konst[x.index()].is_some() {
                return None;
            }
            let c = konst[y.index()]? as u32 & 63;
            matches!(c, 1..=3).then_some((x, c as u8))
        }
        BinaryOp::Imul => {
            let (idx, c) = match (konst[x.index()], konst[y.index()]) {
                (None, Some(c)) => (x, c),
                (Some(c), None) => (y, c),
                _ => return None,
            };
            match c {
                2 => Some((idx, 1)),
                4 => Some((idx, 2)),
                8 => Some((idx, 3)),
                _ => None,
            }
        }
        _ => None,
    }
}
#[derive(Clone, Copy, Default)]
struct Incoming {
    // Reached in layout order from before (1) or at or after the block (2).
    reach: u8,
    count: u8,
    /// Whether a `jump` from after it, or from itself, goes to it.
    back_jump: bool,
    /// Whether any other branch from after it, or from itself, does; or one to
    /// a block that only jumps there (`thread_jumps`).
    back_branch: bool,
    /// The block ends in a branch made as two jumps (`splits`).
    split: bool,
}

/// What an address is: a value; or, read from a stack slot, what the slot
/// holds, as a front end may read a variable again for each access.
#[derive(Clone, Copy, PartialEq, Default)]
struct Place(u32);

impl Place {
    const SLOT: u32 = 1 << 31;

    fn is_slot(self) -> bool {
        self.0 & Place::SLOT != 0
    }

    fn index(self) -> u32 {
        self.0 & !Place::SLOT
    }
}

/// A value known to be in 8 bytes of memory.
#[derive(Clone, Copy)]
struct Held {
    place: Place,
    offset: i32,
    value: Value,
    /// What it rests on happens from here on.
    from: u32,
    /// The slots written since (a bit each): they must be private, so that
    /// `place` is none of them.
    slots: u64,
}

/// A load that can take a value instead of reading memory.
#[derive(Clone, Copy)]
struct Taken {
    load: Inst,
    ord: u32,
    held: Held,
}

/// What the instructions just before have stored in memory, or loaded.
struct Known {
    places: [Held; 8],
    len: usize,
    /// The one to give up next when there is no more room.
    oldest: usize,
    /// Values read from slots that hold them still, with the ordinal of the
    /// `StackLoad` (independent of `span[v].first`, which may be earlier when
    /// `dom_order == false`).
    reads: [(Value, u32, u32); 4],
    num_reads: usize,
    next_read: usize,
}

impl Default for Known {
    fn default() -> Self {
        let none = Held {
            place: Place(0),
            offset: 0,
            value: Value::new(0),
            from: 0,
            slots: 0,
        };
        Known {
            places: [none; 8],
            len: 0,
            oldest: 0,
            reads: [(Value::new(0), 0, 0); 4],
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

    /// `v` is read from the whole of `slot` at `ord`.
    fn read(&mut self, slot: StackSlot, v: Value, ord: u32) {
        self.reads[self.next_read] = (v, slot.index() as u32, ord);
        self.next_read = (self.next_read + 1) % self.reads.len();
        self.num_reads = self.reads.len().min(self.num_reads + 1);
    }

    /// The place `addr` points to for the instruction at `ord`, and since when
    /// that is so.
    fn place(&self, addr: Value, ord: u32) -> (Place, u32) {
        if let Some(&(_, slot, read)) = self.reads[..self.num_reads].iter().find(|r| r.0 == addr) {
            return (Place(slot | Place::SLOT), read);
        }
        (Place(addr.index() as u32), ord)
    }

    fn find(&self, place: Place, offset: i32) -> Option<&Held> {
        let places = &self.places[..self.len];
        (places.iter()).find(|p| p.place == place && p.offset == offset)
    }

    fn note(&mut self, place: Place, offset: i32, value: Value, from: u32) {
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
            from,
            slots: 0,
        };
    }

    fn keep(&mut self, mut which: impl FnMut(&mut Held) -> bool) {
        let mut kept = 0;
        for k in 0..self.len {
            if which(&mut self.places[k]) {
                if kept != k {
                    self.places[kept] = self.places[k];
                }
                kept += 1;
            }
        }
        self.len = kept;
    }

    /// `bytes` bytes are written: only what is beside them, at the same
    /// address, is surely other memory. That it is the same address is so
    /// `since` some point, which what is kept then rests on too.
    fn written(&mut self, place: Place, offset: i32, bytes: u32, since: u32) {
        let (from, to) = (i64::from(offset), i64::from(offset) + i64::from(bytes));
        self.keep(|p| {
            let at = i64::from(p.offset);
            p.from = p.from.min(since);
            p.place == place && (at >= to || at + 8 <= from)
        });
    }

    fn slot_written(&mut self, slot: StackSlot) {
        let k = slot.index() as u32;
        let mut kept = 0;
        for i in 0..self.num_reads {
            if self.reads[i].1 != k {
                self.reads[kept] = self.reads[i];
                kept += 1;
            }
        }
        self.num_reads = kept;
        self.next_read = kept % self.reads.len();
        self.keep(|p| {
            p.slots |= 1u64.checked_shl(k).unwrap_or(0);
            k < 64 && p.place != Place(k | Place::SLOT)
        });
    }
}

/// How `analyze` meets a value.
#[derive(Clone, Copy, PartialEq)]
enum Met {
    /// At its definition, or the start of its block for a parameter.
    Made,
    Read,
    /// By a branch, which writes a parameter.
    Written,
}

/// What is known of each value: kept together, as it is used together.
#[derive(Clone, Copy, Default)]
struct Span {
    /// Where it is first met in layout order.
    first: u32,
    /// The instruction, numbered through the function, that last uses it.
    last: u32,
    /// Where it is defined or used: in one block (its number), or in several
    /// (`SHARED`). Values of one block only share slots with those of other
    /// blocks: they are never live at the same time.
    home: u32,
    /// The last branch that writes it, a block parameter, and the last use
    /// before that (`last_read`).
    wrote: u32,
    read: u32,
    /// Its interval (`place_values`): `first` and `last` widened over loops.
    lo: u32,
    hi: u32,
    /// How many operands it is, not counting those of instructions that make
    /// no code because nothing uses their result (`drop_unused`). A value with
    /// no uses has no place.
    uses: u32,
    /// For a block parameter, the argument a branch to its block passes (the
    /// first branch, in layout order), or `UNSEEN`.
    hint: u32,
    /// Its index in `joined` plus 1, or 0.
    join: u32,
    /// Where it is passed as integer argument 0, 1, 4, or 5 of a call: the
    /// index in `REGS` (`rdi`/`rsi`/`r8`/`r9`) and the call's position.
    arg_hint: (u8, u32),
    /// Whether its place must be a slot: an argument of a `try_call`'s edges.
    slot_only: bool,
}

impl Span {
    /// The last position that reads it, or its block's start, as opposed to a
    /// branch that writes it.
    fn last_read(&self) -> u32 {
        if self.last == self.wrote {
            self.read
        } else {
            self.last
        }
    }

    /// Notes a use at `ord`, not necessarily the last.
    fn reach(&mut self, ord: u32) {
        self.last = self.last.max(ord);
        self.read = self.read.max(ord);
    }
}

/// Makes `table` `n` times `x`. (Not inlined: there are many of these, and a
/// small function is compiled faster if it takes less code to do so.)
#[inline(never)]
fn refill<T: Copy>(table: &mut Vec<T>, n: usize, x: T) {
    table.clear();
    table.resize(n, x);
}

/// How many of the first arguments `conv` passes in `PINS`.
fn pins_of(conv: CallConv) -> usize {
    match conv {
        CallConv::Pinned => PINS.len(),
        _ => 0,
    }
}

impl Codegen {
    /// The argument register `v` may stay in, as its index in `place_values`'
    /// `REGS`, or `NO_REG`. An entry's parameter may stay in the one it
    /// arrives in, where nothing writes that over its interval, or only a call
    /// at its end that it is that argument of: the prologue moves the others
    /// out, in order, and no other is given one.
    #[inline(never)]
    fn arrives(&self, f: &Function, v: Value, clobber: u32, rdx_clobbered: bool) -> u8 {
        let (hint_r, hint_ord) = self.span[v.index()].arg_hint;
        let hi = self.span[v.index()].hi;
        if clobber < hi
            || clobber == hi && hint_ord != hi
            || !matches!(f.value_def(v), ValueDef::Param(b, _) if f.is_entry(b))
        {
            return NO_REG;
        }
        match arrives_in(f, v) {
            11 if rdx_clobbered => NO_REG,
            r if clobber > hi || hint_r == r => r,
            _ => NO_REG,
        }
    }
}

/// The argument register an entry's parameter `v` arrives in, as its index in
/// `place_values`' `REGS` (`rdi`, `rsi`, `rdx`, `r8` or `r9`), as the prologue
/// takes them; or `NO_REG`.
fn arrives_in(f: &Function, v: Value) -> u8 {
    let ValueDef::Param(b, k) = f.value_def(v) else {
        return NO_REG;
    };
    let first = f.layout()[0] == b;
    let sig = if first {
        &f.signature
    } else {
        match f.entries().iter().find(|e| e.0 == b) {
            Some((_, sig)) => sig,
            None => return NO_REG,
        }
    };
    let (mut param, mut ints) = (0, 0);
    for (n, &t) in sig.params.iter().enumerate() {
        let pin = f.pinned_params().contains(&n);
        // An entry besides the first has no parameter for the pinned one.
        if pin && !first {
            if sig.call_conv != CallConv::Pinned && t != Type::F64 {
                ints += 1;
            }
            continue;
        }
        if param == k {
            return match (t, ints, pin && sig.call_conv == CallConv::Pinned) {
                (Type::F64, ..) | (_, _, true) => NO_REG,
                // `REGS` indices: RDI=8, RSI=7, RDX=11, R8=9, R9=10.
                (_, 0, _) => 8,
                (_, 1, _) => 7,
                (_, 2, _) => 11,
                (_, 4, _) => 9,
                (_, 5, _) => 10,
                _ => NO_REG,
            };
        }
        param += 1;
        if t != Type::F64 && !(pin && sig.call_conv == CallConv::Pinned) {
            ints += 1;
        }
    }
    NO_REG
}

/// Records the ABI register (`REGS` index for `rdi`/`rsi`/`r8`/`r9`) for
/// integer arguments of a call, so `place_values` can compute them in place.
fn record_arg_hints(
    f: &Function,
    (args, conv): (ValueList, CallConv),
    callee: Option<Value>,
    ord: u32,
    span: &mut [Span],
) {
    let mut ints = 0usize;
    let args = f.list(args);
    for (n, &v) in (args.get(pins_of(conv)..).unwrap_or_default().iter()).enumerate() {
        if f.value_type(v) == Type::F64 {
            continue;
        }
        // `REGS` indices: RDI=8, RSI=7, RDX=11, R8=9, R9=10.
        let r = match ints {
            _ if conv == CallConv::Win64 => *[NO_REG, 11, 9, 10].get(n).unwrap_or(&NO_REG),
            0 => 8,
            1 => 7,
            2 => 11,
            4 => 9,
            5 => 10,
            _ => NO_REG,
        };
        let hint = &mut span[v.index()].arg_hint;
        if r != NO_REG && callee != Some(v) && hint.0 == NO_REG {
            *hint = (r, ord);
        }
        ints += 1;
    }
}

/// If `addr` is a `stack_addr` whose combined offset with `offset` is
/// non-negative and fits in `i32`, returns `(slot, combined_offset)` so a
/// load or store can address `[rbp + slot_disp + combined_offset]` directly.
fn stack_addr_fold(f: &Function, addr: Value, offset: i32) -> Option<(StackSlot, i32)> {
    let ValueDef::Result(inst, 0) = f.value_def(addr) else {
        return None;
    };
    let InstData::StackAddr { slot, offset: off1 } = *f.inst(inst) else {
        return None;
    };
    let off = off1.checked_add(offset)?;
    (off >= 0).then_some((slot, off))
}

/// Whether `x op y` is `y op x`, for an integer operation.
fn commutes(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Iadd
            | BinaryOp::Imul
            | BinaryOp::Umulhi
            | BinaryOp::Band
            | BinaryOp::Bor
            | BinaryOp::Bxor
    )
}

/// The division that pairs with `op`: the quotient's remainder, or back.
fn pair_of(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Sdiv => BinaryOp::Srem,
        BinaryOp::Srem => BinaryOp::Sdiv,
        BinaryOp::Udiv => BinaryOp::Urem,
        BinaryOp::Urem => BinaryOp::Udiv,
        _ => op,
    }
}

/// The low `size` bits of `v`, zero- or sign-extended.
fn extend(v: i64, size: Size, signed: bool) -> i64 {
    match (size, signed) {
        (Size::S8, false) => v as u8 as i64,
        (Size::S8, true) => v as i8 as i64,
        (Size::S16, false) => v as u16 as i64,
        (Size::S16, true) => v as i16 as i64,
        (Size::S32, false) => v as u32 as i64,
        (Size::S32, true) => v as i32 as i64,
        (Size::S64, _) => v,
    }
}

fn too_many_args(f: &Function, what: &str) -> Error {
    Error::Unsupported(format!(
        "%{}: more than 6 integer or 8 float {what} (passing on the stack) is not supported yet",
        f.name
    ))
}
