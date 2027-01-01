//! Every instruction that makes a value, followed by every one that reads it:
//! the code generator merges many such pairs, and random functions seldom have
//! a given one. Each pair is tried with the value as either operand and with
//! each way to end (`END`). The rest is random: types, constants, where
//! operands come from, whether a value is used again, and whether a block
//! starts between the two: reached by a jump, by a branch, or also from a
//! block that comes later. Each small function must compute what Cranelift's
//! does.
//!
//! `THINJIT_PAIR_ROUNDS` sets how often each is tried (default 20, or 2
//! with debug checks).

use thinjit::ir::{
    BinaryOp::{self, *},
    ConvertOp, OverflowOp, UnaryOp,
};
use thinjit::{
    Block, FloatCC, FuncId, Function, FunctionBuilder, IntCC, Module,
    Type::{self, *},
    Value,
};
use thinjit_ref::Reference;
use thinjit_ref::generate::{
    Rng, declare_helpers, declare_reference_helpers, helper_signature, reference_externs, signature,
};

type F = thinjit::system_v!(extern "C" fn(i64, i64) -> i64);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    /// Nothing: the operand itself, often a constant.
    Same,
    Bin(BinaryOp),
    Un(UnaryOp),
    Conv(ConvertOp),
    Icmp(IntCC),
    Fcmp(FloatCC),
    /// The result, or the flag.
    Over(OverflowOp, bool),
    /// Between the two operands, by a comparison of them; by the first.
    Select,
    SelectBy,
    /// A load of a part: its size, and whether the sign is extended.
    Load(Type, bool),
    Call,
}
use Op::*;

const OPS: &[Op] = &[
    Same,
    Bin(Iadd),
    Bin(Isub),
    Bin(Imul),
    Bin(Umulhi),
    Bin(Sdiv),
    Bin(Udiv),
    Bin(Srem),
    Bin(Urem),
    Bin(Band),
    Bin(Bor),
    Bin(Bxor),
    Bin(Ishl),
    Bin(Sshr),
    Bin(Ushr),
    Bin(Rotr),
    Bin(Fadd),
    Bin(Fsub),
    Bin(Fmul),
    Bin(Fdiv),
    Un(UnaryOp::Ineg),
    Un(UnaryOp::Bnot),
    Un(UnaryOp::Fneg),
    Un(UnaryOp::Fabs),
    Un(UnaryOp::Sqrt),
    Un(UnaryOp::Floor),
    Un(UnaryOp::Ceil),
    Un(UnaryOp::Trunc),
    Un(UnaryOp::Nearest),
    Conv(ConvertOp::Uextend),
    Conv(ConvertOp::Sextend),
    Conv(ConvertOp::Ireduce),
    Conv(ConvertOp::FcvtFromSint),
    Conv(ConvertOp::Bitcast),
    Icmp(IntCC::Eq),
    Icmp(IntCC::Ne),
    Icmp(IntCC::Slt),
    Icmp(IntCC::Sge),
    Icmp(IntCC::Ult),
    Icmp(IntCC::Ugt),
    Icmp(IntCC::Sgt),
    Icmp(IntCC::Sle),
    Icmp(IntCC::Uge),
    Icmp(IntCC::Ule),
    Fcmp(FloatCC::Eq),
    Fcmp(FloatCC::Ne),
    Fcmp(FloatCC::Lt),
    Fcmp(FloatCC::Ge),
    Fcmp(FloatCC::Le),
    Fcmp(FloatCC::Gt),
    Fcmp(FloatCC::Ordered),
    Fcmp(FloatCC::Unordered),
    Over(OverflowOp::Sadd, false),
    Over(OverflowOp::Sadd, true),
    Over(OverflowOp::Ssub, false),
    Over(OverflowOp::Ssub, true),
    Over(OverflowOp::Smul, false),
    Over(OverflowOp::Smul, true),
    Select,
    SelectBy,
    Load(I64, false),
    Load(I32, true),
    Load(I16, true),
    Load(I8, false),
    Call,
];

/// What becomes of the second one's result.
#[derive(Clone, Copy, PartialEq, Debug)]
enum End {
    Return,
    Branch,
    Select,
    /// Compared with 0 and branched on.
    Zero,
    /// Stored, and loaded again by the caller.
    Store,
}
const END: [End; 5] = [End::Return, End::Branch, End::Select, End::Zero, End::Store];

const INTS: [i64; 20] = [
    0,
    1,
    -1,
    2,
    3,
    5,
    7,
    8,
    -8,
    127,
    255,
    1000,
    1 << 31,
    0xffff_ffff,
    1 << 40,
    !(1 << 40),
    i64::MIN,
    i64::MAX,
    0x1234_5678_9abc,
    i32::MIN as i64,
];

struct Pair<'a, 'b> {
    b: &'a mut FunctionBuilder<'b>,
    rng: &'a mut Rng,
    /// The address of the caller's words, and its other argument.
    words: Value,
    x: Value,
    helper: FuncId,
    /// The integer constants made.
    constants: Vec<i64>,
    /// Values to use once more at the end.
    again: Vec<Value>,
    /// Blocks to put at the end: they change the flags and go to the other
    /// block, or return.
    far: Vec<(Block, Option<Block>)>,
}

impl Pair<'_, '_> {
    /// An operand: a constant, a word loaded or a part of one, or the argument.
    fn operand(&mut self, ty: Type) -> Value {
        let kind = self.rng.below(5);
        let off = 8 * self.rng.below(2) as i32;
        let v = match (kind, ty) {
            (0, _) => self.b.ins().load(ty, self.words, off),
            (1, F64) => self.b.ins().bitcast(F64, self.x),
            (1, I64) => self.x,
            (1, _) => self.b.ins().ireduce(ty, self.x),
            (_, F64) => {
                let c = self
                    .rng
                    .pick(&[0.0, -0.0, 1.0, 0.5, -3.0, 1e300, f64::INFINITY]);
                self.b.ins().f64const(c)
            }
            _ => {
                let cut = 64 - ty.bits();
                // At times one that has to do with the last, as a mask has
                // with the bits it is compared with.
                let last = self.constants.last().copied().unwrap_or(0);
                let any = self.rng.pick(&INTS);
                let c = match self.rng.below(10) {
                    0 => last,
                    1 | 5 => last & any,
                    2 => last.isolate_lowest_one(),
                    3 => !last,
                    4 => last.wrapping_add(1),
                    _ => any,
                };
                let c = c << cut >> cut;
                self.constants.push(c);
                self.b.ins().iconst(ty, c)
            }
        };
        // Often still needed afterwards, so that its register is.
        if self.rng.below(2) == 0 {
            self.again.push(v);
        }
        v
    }

    /// `op` with `v` as the first or the second operand; `None` if it has no
    /// such form.
    fn apply(&mut self, op: Op, v: Value, second: bool) -> Option<Value> {
        let ty = self.b.value_type(v);
        let float = ty == F64;
        let wants_float = match op {
            Bin(op) => op.is_float(),
            Un(op) => op.is_float(),
            Fcmp(_) => true,
            Conv(ConvertOp::Bitcast) | Select | Same => float,
            _ => false,
        };
        if float != wants_float && op != Conv(ConvertOp::Bitcast) {
            return None;
        }
        let two = matches!(
            op,
            Bin(_) | Icmp(_) | Fcmp(_) | Over(..) | Select | SelectBy | Call
        );
        if second && !two {
            return None;
        }
        if let Over(..) = op
            && ty.bits() < 32
        {
            return None;
        }
        if op == Bin(Umulhi) && ty != I64 || op == Bin(Rotr) && !matches!(ty, I32 | I64) {
            return None;
        }
        let (mut x, mut y) = (v, v);
        if two && op != SelectBy {
            let w = match self.rng.below(12) {
                0 => v,
                _ => self.operand(ty),
            };
            (x, y) = if second { (w, v) } else { (v, w) };
        }
        let r = match op {
            Same => v,
            Bin(op @ (Sdiv | Udiv | Srem | Urem)) => {
                // No trap: a divisor from 1 to 127, -3 or -8.
                let constant = !second && self.rng.below(2) == 0;
                y = if constant {
                    let c = self.rng.pick(&[1, 2, 3, 7, 8, 10, 100, -3, -8]);
                    self.b.ins().iconst(ty, c)
                } else {
                    let low = self.b.ins().band_imm(y, 126);
                    self.b.ins().bor_imm(low, 1)
                };
                let i = self.b.ins();
                match op {
                    Sdiv => i.sdiv(x, y),
                    Udiv => i.udiv(x, y),
                    Srem => i.srem(x, y),
                    _ => i.urem(x, y),
                }
            }
            Bin(op) => {
                let i = self.b.ins();
                match op {
                    Iadd => i.iadd(x, y),
                    Isub => i.isub(x, y),
                    Imul => i.imul(x, y),
                    Umulhi => i.umulhi(x, y),
                    Band => i.band(x, y),
                    Bor => i.bor(x, y),
                    Bxor => i.bxor(x, y),
                    Ishl => i.ishl(x, y),
                    Sshr => i.sshr(x, y),
                    Ushr => i.ushr(x, y),
                    Rotr => i.rotr(x, y),
                    Fadd => i.fadd(x, y),
                    Fsub => i.fsub(x, y),
                    Fmul => i.fmul(x, y),
                    _ => i.fdiv(x, y),
                }
            }
            Un(op) => {
                let i = self.b.ins();
                match op {
                    UnaryOp::Ineg => i.ineg(x),
                    UnaryOp::Bnot => i.bnot(x),
                    UnaryOp::Fneg => i.fneg(x),
                    UnaryOp::Fabs => i.fabs(x),
                    UnaryOp::Sqrt => i.sqrt(x),
                    UnaryOp::Floor => i.floor(x),
                    UnaryOp::Ceil => i.ceil(x),
                    UnaryOp::Trunc => i.trunc(x),
                    UnaryOp::Nearest => i.nearest(x),
                }
            }
            Conv(ConvertOp::Bitcast) => match ty {
                F64 => {
                    let x = self.plain(x);
                    self.b.ins().bitcast(I64, x)
                }
                I64 => self.b.ins().bitcast(F64, x),
                _ => return None,
            },
            Conv(ConvertOp::FcvtFromSint) if ty.bits() >= 32 => self.b.ins().fcvt_from_sint(F64, x),
            Conv(ConvertOp::FcvtFromSint) => return None,
            Conv(op) => {
                let wider = op != ConvertOp::Ireduce;
                let to: Vec<Type> = [I8, I16, I32, I64]
                    .into_iter()
                    .filter(|t| (t.bits() > ty.bits()) == wider && *t != ty)
                    .collect();
                if to.is_empty() {
                    return None;
                }
                let to = self.rng.pick(&to);
                let i = self.b.ins();
                match op {
                    ConvertOp::Uextend => i.uextend(to, x),
                    ConvertOp::Sextend => i.sextend(to, x),
                    _ => i.ireduce(to, x),
                }
            }
            Icmp(cc) => self.b.ins().icmp(cc, x, y),
            Fcmp(cc) => self.b.ins().fcmp(cc, x, y),
            Over(op, flag) => {
                let i = self.b.ins();
                let (r, o) = match op {
                    OverflowOp::Sadd => i.sadd_overflow(x, y),
                    OverflowOp::Ssub => i.ssub_overflow(x, y),
                    OverflowOp::Smul => i.smul_overflow(x, y),
                };
                if self.rng.below(3) == 0 {
                    self.again.push(if flag { r } else { o });
                }
                if flag { o } else { r }
            }
            Select => {
                let c = if float {
                    self.b.ins().fcmp(FloatCC::Lt, x, y)
                } else {
                    self.b.ins().icmp(IntCC::Slt, x, y)
                };
                self.b.ins().select(c, x, y)
            }
            SelectBy => {
                let t = self.rng.pick(&[I64, I32, F64]);
                let (p, q) = (self.operand(t), self.operand(t));
                if second {
                    // By a comparison with it.
                    let w = self.operand(ty);
                    let c = self.b.ins().icmp(IntCC::Ne, w, v);
                    self.b.ins().select(c, p, q)
                } else {
                    self.b.ins().select(v, p, q)
                }
            }
            Load(part, signed) => {
                // At an address made from the value: one of the first words.
                if ty != I64 {
                    return None;
                }
                let k = self.b.ins().band_imm(v, 1);
                let scale = self.rng.below(4) as i64;
                let k = self.b.ins().ishl_imm(k, scale);
                let at = self.b.ins().iadd(self.words, k);
                let off = self.rng.below(8) as i32;
                let i = self.b.ins();
                match (part, signed) {
                    (I64, _) => i.load(I64, at, off),
                    (I32, _) => i.sload32(I64, at, off),
                    (I16, _) => i.sload16(I64, at, off),
                    _ => i.uload8(I64, at, off),
                }
            }
            Call => {
                if ty != I64 {
                    return None;
                }
                let h = self.b.import_function(self.helper, helper_signature());
                let call = self.b.ins().call(h, &[x, y]);
                self.b.inst_results(call)[0]
            }
        };
        Some(r)
    }

    /// Goes on in a new block, at times.
    fn gap(&mut self) {
        if self.rng.below(4) == 0 {
            let next = self.b.create_block();
            // The rest is cold at times, and so laid out elsewhere.
            if self.rng.below(4) == 0 {
                self.b.set_cold_block(next);
            }
            self.b.ins().jump(next, &[]);
            self.b.switch_to_block(next);
        }
    }

    /// Goes on in a new block after a branch: on `v`, a comparison of it, or
    /// something else. The other way returns, or comes to the same block.
    fn branch(&mut self, v: Value) {
        let int = self.b.value_type(v) != F64;
        let c = match self.rng.below(4) {
            0 | 1 if int => v,
            2 if int => {
                let cc = self.rng.pick(&[IntCC::Eq, IntCC::Slt]);
                self.b.ins().icmp_imm(cc, v, 0)
            }
            3 => self.operand(I64),
            _ => {
                let w = self.operand(I64);
                self.b.ins().icmp(IntCC::Ult, w, self.x)
            }
        };
        let [next, far] = [(); 2].map(|()| self.b.create_block());
        match self.rng.below(2) {
            0 => self.b.ins().brif(c, next, &[], far, &[]),
            _ => self.b.ins().brif(c, far, &[], next, &[]),
        };
        let back = (self.rng.below(2) == 0).then_some(next);
        self.far.push((far, back));
        self.b.switch_to_block(next);
    }

    /// Fills the blocks of `branch` that come last.
    fn finish_far(&mut self) {
        for (far, back) in std::mem::take(&mut self.far) {
            self.b.switch_to_block(far);
            let w = self.b.ins().load(I64, self.words, 8);
            let c = self.b.ins().icmp(IntCC::Slt, w, self.x);
            self.b.ins().store(c, self.words, 16);
            match back {
                Some(next) => self.b.ins().jump(next, &[]),
                None => self.b.ins().return_(&[w]),
            };
        }
    }

    /// Double `v`, with one NaN for all: which one an operation gives is open.
    fn plain(&mut self, v: Value) -> Value {
        let nan = self.b.ins().fcmp(FloatCC::Unordered, v, v);
        let one = self.b.ins().f64const(1234.5);
        self.b.ins().select(nan, one, v)
    }

    /// All of `v` as a word.
    fn word(&mut self, v: Value) -> Value {
        match self.b.value_type(v) {
            I64 => v,
            F64 => {
                let v = self.plain(v);
                self.b.ins().bitcast(I64, v)
            }
            _ => self.b.ins().uextend(I64, v),
        }
    }

    fn finish(&mut self, v: Value, end: End) {
        let int = self.b.value_type(v) != F64;
        let r = match end {
            End::Branch | End::Zero if int => {
                let c = match end {
                    End::Zero => {
                        self.gap();
                        let cc = self.rng.pick(&[IntCC::Eq, IntCC::Ne, IntCC::Slt]);
                        self.b.ins().icmp_imm(cc, v, 0)
                    }
                    _ => v,
                };
                if self.rng.below(4) == 0 {
                    self.again.push(c);
                }
                self.gap();
                let [one, two, join] = [(); 3].map(|()| self.b.create_block());
                let r = self.b.append_block_param(join, I64);
                let (then, other) = match self.rng.below(2) {
                    0 => (one, two),
                    _ => (two, one),
                };
                self.b.ins().brif(c, then, &[], other, &[]);
                for (at, k) in [(one, 11), (two, 22)] {
                    self.b.switch_to_block(at);
                    let k = self.b.ins().iconst(I64, k);
                    self.b.ins().jump(join, &[k]);
                }
                self.b.switch_to_block(join);
                r
            }
            End::Select if int => {
                let (p, q) = (self.operand(I64), self.operand(I64));
                self.b.ins().select(v, p, q)
            }
            End::Store if int => {
                self.b.ins().store(v, self.words, 16);
                self.x
            }
            _ => self.word(v),
        };
        let mut r = r;
        for v in std::mem::take(&mut self.again) {
            let w = self.word(v);
            r = self.b.ins().imul_imm(r, 31);
            r = self.b.ins().bxor(r, w);
        }
        self.b.ins().return_(&[r]);
    }
}

/// `first` and then `second`; `None` if they do not fit together.
fn build(
    rng: &mut Rng,
    h: FuncId,
    name: &str,
    pair: (Op, Op),
    side: bool,
    end: End,
) -> Option<(Function, Vec<i64>)> {
    let mut f = Function::new(name, signature());
    let mut b = FunctionBuilder::new(&mut f);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let &[words, x] = b.block_params(entry) else {
        unreachable!()
    };
    let float = match pair.0 {
        Bin(op) => op.is_float(),
        Un(op) => op.is_float(),
        Fcmp(_) => true,
        _ => false,
    };
    let ty = match pair.0 {
        _ if float => F64,
        Load(..) | Call | Bin(Umulhi) => I64,
        Conv(ConvertOp::Bitcast) => rng.pick(&[I64, F64]),
        Bin(Rotr) | Over(..) | Conv(ConvertOp::FcvtFromSint) => rng.pick(&[I64, I32]),
        Conv(ConvertOp::Ireduce) => rng.pick(&[I64, I32, I16]),
        Conv(_) => rng.pick(&[I32, I16, I8]),
        Same | Select => rng.pick(&[I64, I64, I64, I32, I16, I8, F64]),
        _ => rng.pick(&[I64, I64, I64, I32, I16, I8]),
    };
    let mut p = Pair {
        b: &mut b,
        rng,
        words,
        x,
        helper: h,
        constants: Vec::new(),
        again: Vec::new(),
        far: Vec::new(),
    };
    let start = p.operand(ty);
    let first_side = p.rng.below(2) == 0;
    let mut v = match p.apply(pair.0, start, first_side) {
        Some(v) => v,
        None => p.apply(pair.0, start, false)?,
    };
    if p.rng.below(4) == 0 {
        p.again.push(v);
    }
    // Between the two: nothing, the start of a block, one that gets the value
    // as its parameter, or one after a branch.
    match p.rng.below(10) {
        0 => {
            if p.rng.below(3) == 0 {
                let w = p.operand(I64);
                let w = p.b.ins().iadd(w, p.x);
                p.again.push(w);
            }
            let next = p.b.create_block();
            p.b.ins().jump(next, &[]);
            p.b.switch_to_block(next);
        }
        1 => {
            let next = p.b.create_block();
            let param = p.b.append_block_param(next, p.b.value_type(v));
            p.b.ins().jump(next, &[v]);
            p.b.switch_to_block(next);
            v = param;
        }
        2 | 3 => p.branch(v),
        _ => {}
    }
    let r = p.apply(pair.1, v, side)?;
    p.finish(r, end);
    p.finish_far();
    let constants = p.constants;
    b.finalize();
    Some((f, constants))
}

/// Compiles and runs the pairs whose first instruction is one of `firsts`.
fn run(firsts: &[Op], round: u64) -> usize {
    let (mut ours, mut theirs) = (Module::new(), Reference::new("none", &reference_externs()));
    let h = declare_helpers(&mut ours);
    declare_reference_helpers(&mut theirs);
    let mut funcs = Vec::new();
    for &first in firsts {
        for &second in OPS {
            for side in [false, true] {
                for end in END {
                    let n = funcs.len();
                    let seed = OPS.iter().position(|o| *o == first).unwrap() * 100_000 + n;
                    let mut rng = Rng::new(seed as u64 ^ round << 32);
                    let name = format!("p{n}");
                    let Some((f, constants)) =
                        build(&mut rng, h, &name, (first, second), side, end)
                    else {
                        continue;
                    };
                    let id = ours.declare_function(&name, signature());
                    let other = theirs.declare_function(&name, &signature());
                    ours.define_function(id, &f)
                        .unwrap_or_else(|e| panic!("{e}\n{f}"));
                    theirs.define(other, &f);
                    funcs.push((id, other, f, constants, (first, second, side, end)));
                }
            }
        }
    }
    ours.finalize().unwrap();
    theirs.finalize();
    let mut rng = Rng::new(round);
    let mut xs = INTS.to_vec();
    xs.extend([1.5f64, -2.0, f64::NAN, 1e18].map(|x| x.to_bits() as i64));
    xs.extend((0..4).map(|_| rng.int()));
    let common = xs.len();
    for (id, other, f, constants, pair) in &funcs {
        // Also what is equal to a constant of the function, or nearly.
        xs.truncate(common);
        for &c in constants {
            xs.extend([c, c as u32 as i64, c ^ 1 << 40, c.wrapping_sub(1), !c]);
        }
        // SAFETY: both have the signature `F`, and read and write only the
        // words they get the address of.
        let (a, b): (F, F) = unsafe {
            (
                std::mem::transmute::<*const u8, F>(ours.get_function(*id).unwrap()),
                std::mem::transmute::<*const u8, F>(theirs.get(*other)),
            )
        };
        for (k, &x) in xs.iter().enumerate() {
            let words = [xs[(k * 7 + 3) % xs.len()], xs[(k * 5 + 1) % xs.len()], 99];
            let (mut got, mut want) = (words, words);
            let g = a(got.as_mut_ptr() as i64, x);
            let w = b(want.as_mut_ptr() as i64, x);
            assert_eq!(
                (g, got),
                (w, want),
                "{pair:?}, round {round}, x {x:#x}, words {words:x?}\n{f}"
            );
        }
    }
    funcs.len()
}

#[test]
fn pairs_compute_what_cranelift_does() {
    let rounds = std::env::var("THINJIT_PAIR_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(if cfg!(debug_assertions) { 2 } else { 20 });
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let tried: usize = std::thread::scope(|s| {
        let parts: Vec<_> = (0..threads)
            .map(|t| {
                s.spawn(move || {
                    let firsts: Vec<Op> = OPS.iter().copied().skip(t).step_by(threads).collect();
                    (0..rounds).map(|round| run(&firsts, round)).sum::<usize>()
                })
            })
            .collect();
        (parts.into_iter())
            .map(|p| p.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .sum()
    });
    println!("{tried} functions");
    assert!(tried > 5000 * rounds as usize, "only {tried} functions");
}
