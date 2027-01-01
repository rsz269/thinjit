//! Internal functions with a pinned context, a count and a register file.
//! Successive calls overwrite all outputs before reading them. Keep the Rust models independent
//! of the generated control flow, especially on cold paths.
use thinjit::{
    CallConv, FuncId, Function, FunctionBuilder as Builder,
    IntCC::*,
    Signature, SourceLoc,
    Type::{F64, I64},
    Value,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Case {
    Gcd,
    Newton,
    Collatz,
    Poll,
    PollLast,
    Tagged,
    Flags,
    Indexed,
    Fields,
    Remainder,
    Divisible,
    Constant,
    Rotate,
    Pressure,
    Dispatch,
    Resume,
    Recursive,
    Helper,
    Protected,
    Particles,
    Mixed,
    FloatSlots,
    FloatExit,
    FloatMiddle,
    FloatRejoin,
    Region,
    Large,
}
use Case::*;

pub const CASES: &[(Case, &str, &str)] = &[
    (
        Gcd,
        "gcd",
        "nested Euclidean loop with dependent remainders",
    ),
    (
        Newton,
        "newton",
        "Newton iteration with raw doubles and a convergence test",
    ),
    (
        Collatz,
        "collatz",
        "tagged branch, multiply or shift, and a loop poll",
    ),
    (Poll, "poll", "loop back edge with a byte collection check"),
    (
        PollLast,
        "poll-last",
        "registers in memory, a branch back to the head and a rare jump to it",
    ),
    (
        Tagged,
        "tagged",
        "small integers, type guards and signed overflow",
    ),
    (
        Flags,
        "flags",
        "comparison through an empty edge and a diamond",
    ),
    (
        Indexed,
        "indexed",
        "bounds check, scaled index and register-file writes",
    ),
    (
        Fields,
        "fields",
        "tagged object pointer, shape guard and field loads",
    ),
    (
        Remainder,
        "remainder",
        "signed remainder with floor correction",
    ),
    (
        Divisible,
        "divisible",
        "floor remainder consumed only by a zero test",
    ),
    (
        Constant,
        "constant",
        "paired quotient and remainder by a constant",
    ),
    (
        Rotate,
        "rotate",
        "loop-carried parallel copies with a cycle",
    ),
    (Pressure, "pressure", "sixteen live integer accumulators"),
    (
        Dispatch,
        "dispatch",
        "jump table with block arguments and default",
    ),
    (
        Resume,
        "resume",
        "generator state, indirect internal call and resume",
    ),
    (
        Recursive,
        "recursive",
        "two internal calls with live frame values",
    ),
    (
        Helper,
        "helper",
        "external helper and live values across the call",
    ),
    (
        Protected,
        "protected",
        "helper with a normal edge and landing pad",
    ),
    (
        Mixed,
        "mixed",
        "tagged loop, variables, cold helper, poll and deferred stores",
    ),
    (
        Particles,
        "particles",
        "unpack tagged floats, multiply and accumulate raw fields",
    ),
    (
        FloatSlots,
        "float-slots",
        "raw doubles in variables and private stack slots",
    ),
    (FloatExit, "float-exit", "cold exit laid out after the loop"),
    (
        FloatMiddle,
        "float-middle",
        "same exit laid out inside the loop",
    ),
    (
        FloatRejoin,
        "float-rejoin",
        "rare helper rejoining a floating-point loop",
    ),
    (
        Region,
        "region",
        "32 guarded bytecode sites with shared cold exits",
    ),
    (
        Large,
        "large",
        "512 guarded bytecode sites with shared cold exits",
    ),
];

pub const WORDS: usize = 256;
pub type Registers = [i64; WORDS];

// Byte offsets in the three-word context built by the runner.
const POLL_PTR: i32 = 0;
const CODE: i32 = 8;
const LIMIT: i32 = 16;

pub fn signature() -> Signature {
    Signature::new(&[I64, I64, I64], &[I64]).with_call_conv(CallConv::Internal)
}
pub fn helper_sig() -> Signature {
    Signature::new(&[I64, I64], &[I64])
}
thinjit::system_v! {
    extern "C" fn mix(x: i64, y: i64) -> i64 {
        x.wrapping_mul(33) ^ y
    }
}
pub fn helper_addr() -> *const u8 {
    mix as *const u8
}

impl Case {
    pub fn count(self) -> i64 {
        match self {
            Recursive => 17,
            Mixed => 1024,
            Gcd | Newton | Collatz => 512,
            Region | Large => 64,
            _ => 8192,
        }
    }
    fn sites(self) -> usize {
        if self == Large { 512 } else { 32 }
    }
    pub fn input(self) -> Registers {
        let mut r = std::array::from_fn(|i| ((i as i64 * 73 + 19) % 127 - 63) * 2);
        // Integers stay tagged. The divisor is always positive and nonzero.
        r[0] = 6;
        r[1] = 0;
        r[2] = 37;
        r[3] = 0x51;
        r[4] = 0.25f64.to_bits() as i64;
        if self == Particles {
            for j in 0..128 {
                let x = (1 + j % 16) as f64 / 8.;
                let bits = x.to_bits() + (1 << 60);
                r[8 + j] = ((bits << 3) | 5) as i64;
            }
        }
        if self == Mixed {
            r[10] = 1;
            r[76] = 3;
        }
        r
    }

    pub fn expected(self, n: i64, r: &mut Registers, poll: u8, limit: i64) -> i64 {
        match self {
            Recursive => {
                fn fib(n: i64, frame: &mut [i64]) -> i64 {
                    if n < 2 {
                        return n * 2;
                    }
                    frame[0] = n - 1;
                    let a = fib(n - 1, &mut frame[1..]);
                    frame[0] = n - 2;
                    a + fib(n - 2, &mut frame[1..])
                }
                fib(n, r)
            }
            Rotate => {
                let (mut a, mut b, mut c, mut sum) = (r[0], r[6], r[7], r[8]);
                for _ in 0..n {
                    sum += a;
                    (a, b, c) = (b, c, a)
                }
                sum ^ a ^ b ^ c
            }
            PollLast => {
                (r[136], r[137], r[138]) = (0, 0, 0);
                for i in 0..n {
                    r[136] = i + 1;
                    r[137] += i;
                    r[138] += i64::from(poll != 0);
                }
                r[137]
            }
            Pressure => {
                let mut a = [0; 16];
                a.copy_from_slice(&r[8..24]);
                for i in 0..n {
                    for (j, x) in a.iter_mut().enumerate() {
                        *x += i ^ (j as i64)
                    }
                }
                a.iter().sum()
            }
            Particles => {
                let mut a = 0.;
                for i in 0..n {
                    if r[8 + i as usize % 128] & 5 != 5 {
                        return -1;
                    }
                    let x = (1 + i % 16) as f64 / 8.;
                    a += x * f64::from_bits(r[4] as u64);
                }
                a.to_bits() as i64
            }
            Mixed => {
                r[136] = 0;
                for i in 0..n {
                    for j in 0..8 {
                        let x = r[8 + (i as usize + j) % 128];
                        r[136] += if x & 1 != 0 { mix(x, i) } else { x };
                    }
                    r[137] = i + 1;
                    if poll != 0 {
                        return -1;
                    }
                }
                r[136]
            }
            FloatSlots | FloatExit | FloatMiddle | FloatRejoin => {
                let delta = f64::from_bits(r[4] as u64);
                let mut a = delta;
                for i in 0..n {
                    if self == FloatSlots {
                        a += delta / (i + 1) as f64;
                    } else {
                        if self == FloatRejoin && i % 256 == 255 {
                            a += mix(i, 7) as f64;
                        } else if self != FloatRejoin && poll != 0 {
                            return (delta + mix(i, 7) as f64).to_bits() as i64;
                        }
                        a += delta;
                    }
                }
                a.to_bits() as i64
            }
            _ => {
                let mut a = 0i64;
                for i in 0..n {
                    let x = r[8 + i as usize % 128];
                    match self {
                        Gcd => {
                            let (mut x, mut y) = (i + 1, r[2]);
                            while y != 0 {
                                (x, y) = (y, x % y);
                            }
                            a += x;
                        }
                        Collatz => {
                            let mut x = i + 1;
                            while x != 1 {
                                if poll != 0 {
                                    return -1;
                                }
                                x = if x % 2 == 0 { x / 2 } else { 3 * x + 1 };
                                a += 1;
                            }
                        }
                        Newton => {
                            let x = (i + 1) as f64;
                            let mut y = x / 2.;
                            while (y * y - x).abs() > 1e-9 * x {
                                y = (y + x / y) / 2.;
                            }
                            a = a.wrapping_add(y.to_bits() as i64);
                        }
                        Poll => {
                            if poll != 0 {
                                return -1;
                            }
                            a += i;
                        }
                        Tagged => {
                            if x & 1 != 0 {
                                return -1;
                            }
                            let Some(sum) = a.checked_add(x) else {
                                return -1;
                            };
                            a = sum;
                        }
                        Flags => a += if x < 0 { -x } else { x },
                        Indexed => {
                            if i % 128 >= limit {
                                return -1;
                            }
                            a += x;
                            r[136 + i as usize % 120] = a;
                        }
                        Fields => {
                            if r[3] != 0x51 {
                                return -1;
                            }
                            a += r[5] + r[6] * i;
                        }
                        Remainder => a += x.rem_euclid(r[2]),
                        Divisible => a += i64::from(x % r[2] == 0),
                        Constant => a += i / 7 + i % 7,
                        Dispatch => {
                            a += match i % 8 {
                                0 => 2,
                                1 => 7,
                                2 => -5,
                                3 => 9,
                                _ => 1,
                            }
                        }
                        Resume => {
                            if r[1] != 0 {
                                return -1;
                            }
                            a += i * 2 + r[0];
                        }
                        Helper | Protected => a = a.wrapping_add(mix(i, r[0])),
                        Region | Large => {
                            for j in 0..self.sites() {
                                let w = r[8 + j % 128];
                                if w & 1 != 0 {
                                    return -1;
                                }
                                let Some(sum) = a.checked_add(w) else {
                                    return -1;
                                };
                                a = sum;
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                a
            }
        }
    }

    pub fn build(self, name: &str, helper: FuncId) -> Function {
        let mut f = Function::new(name, signature());
        let mut b = Builder::new(&mut f);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.pin_param(0);
        b.switch_to_block(entry);
        let [ctx, n, regs] = *b.block_params(entry) else {
            unreachable!()
        };
        match self {
            Mixed => mixed(&mut b, ctx, n, regs, helper),
            Particles => particles(&mut b, n, regs),
            Recursive => recursive(&mut b, ctx, n, regs),
            PollLast => poll_last(&mut b, ctx, n, regs),
            Pressure | Rotate => copies(&mut b, self, n, regs),
            FloatSlots | FloatExit | FloatMiddle | FloatRejoin => {
                floats(&mut b, self, ctx, n, regs, helper)
            }
            _ => integer(&mut b, self, ctx, n, regs, helper),
        }
        b.finalize();
        f
    }
}

// Emit a separate block on the success edge, as a bytecode emitter would.
fn guard(b: &mut Builder, bad: Value, exit: thinjit::Block) {
    let next = b.create_block();
    b.ins().brif(bad, exit, &[], next, &[]);
    b.switch_to_block(next);
}

fn indexed(b: &mut Builder, regs: Value, index: Value) -> Value {
    let bytes = b.ins().ishl_imm(index, 3);
    b.ins().iadd(regs, bytes)
}

fn integer(b: &mut Builder, case: Case, ctx: Value, n: Value, regs: Value, helper: FuncId) {
    let zero = b.ins().iconst(I64, 0);
    // Negative counts encode a resume request to the same compiled function.
    if case == Resume {
        let resume = b.create_block();
        let start = b.create_block();
        let request = b.ins().icmp_imm(Slt, n, 0);
        b.ins().brif(request, resume, &[], start, &[]);
        b.switch_to_block(resume);
        let index = b.ins().bnot(n);
        let word = b.ins().ishl_imm(index, 1);
        let base = b.ins().load(I64, regs, 0);
        let y = b.ins().iadd(word, base);
        b.ins().return_(&[y]);
        b.switch_to_block(start);
    }
    let head = b.create_block();
    let body = b.create_block();
    let end = b.create_block();
    let slow = b.create_block();
    let i = b.append_block_param(head, I64);
    let acc = b.append_block_param(head, I64);
    let mut a = acc;
    b.ins().jump(head, &[zero, zero]);
    b.switch_to_block(head);
    let more = b.ins().icmp(Slt, i, n);
    b.ins().brif(more, body, &[], end, &[]);
    b.switch_to_block(body);
    b.set_srcloc(SourceLoc::new(1));
    let y = match case {
        Gcd => {
            let loop_head = b.create_block();
            let step = b.create_block();
            let done = b.create_block();
            let x = b.append_block_param(loop_head, I64);
            let d = b.append_block_param(loop_head, I64);
            let x0 = b.ins().iadd_imm(i, 1);
            let d0 = b.ins().load(I64, regs, 16);
            b.ins().jump(loop_head, &[x0, d0]);
            b.switch_to_block(loop_head);
            let more = b.ins().icmp_imm(Ne, d, 0);
            b.ins().brif(more, step, &[], done, &[]);
            b.switch_to_block(step);
            let remainder = b.ins().srem(x, d);
            b.ins().jump(loop_head, &[d, remainder]);
            b.switch_to_block(done);
            x
        }
        Newton => {
            let loop_head = b.create_block();
            let step = b.create_block();
            let done = b.create_block();
            let guess = b.append_block_param(loop_head, F64);
            let k = b.ins().iadd_imm(i, 1);
            let x = b.ins().fcvt_from_sint(F64, k);
            let two = b.ins().f64const(2.);
            let eps = b.ins().f64const(1e-9);
            let initial = b.ins().fdiv(x, two);
            b.ins().jump(loop_head, &[initial]);
            b.switch_to_block(loop_head);
            let square = b.ins().fmul(guess, guess);
            let diff = b.ins().fsub(square, x);
            let error = b.ins().fabs(diff);
            let threshold = b.ins().fmul(eps, x);
            let more = b.ins().fcmp(thinjit::FloatCC::Gt, error, threshold);
            b.ins().brif(more, step, &[], done, &[]);
            b.switch_to_block(step);
            let q = b.ins().fdiv(x, guess);
            let sum = b.ins().fadd(guess, q);
            let next = b.ins().fdiv(sum, two);
            b.ins().jump(loop_head, &[next]);
            b.switch_to_block(done);
            b.ins().bitcast(I64, guess)
        }
        Collatz => {
            let loop_head = b.create_block();
            let step = b.create_block();
            let odd = b.create_block();
            let even = b.create_block();
            let done = b.create_block();
            let word = b.append_block_param(loop_head, I64);
            let steps = b.append_block_param(loop_head, I64);
            let x = b.ins().iadd_imm(i, 1);
            let tagged = b.ins().ishl_imm(x, 1);
            b.ins().jump(loop_head, &[tagged, zero]);
            b.switch_to_block(loop_head);
            let more = b.ins().icmp_imm(Ne, word, 2);
            b.ins().brif(more, step, &[], done, &[]);
            b.switch_to_block(step);
            let ptr = b.ins().load(I64, ctx, POLL_PTR);
            let stop = b.ins().uload8(I64, ptr, 0);
            guard(b, stop, slow);
            let next = b.ins().iadd_imm(steps, 1);
            let bit = b.ins().band_imm(word, 2);
            b.ins().brif(bit, odd, &[], even, &[]);
            b.switch_to_block(odd);
            let triple = b.ins().imul_imm(word, 3);
            let plus = b.ins().iadd_imm(triple, 2);
            b.ins().jump(loop_head, &[plus, next]);
            b.switch_to_block(even);
            let half = b.ins().sshr_imm(word, 1);
            b.ins().jump(loop_head, &[half, next]);
            b.switch_to_block(done);
            steps
        }
        Poll => {
            let ptr = b.ins().load(I64, ctx, POLL_PTR);
            let stop = b.ins().uload8(I64, ptr, 0);
            guard(b, stop, slow);
            i
        }
        Tagged | Region | Large => {
            let sites = if case == Tagged { 1 } else { case.sites() };
            for j in 0..sites {
                b.set_srcloc(SourceLoc::new(j as u32 + 1));
                let x = if case == Tagged {
                    let k = b.ins().band_imm(i, 127);
                    let addr = indexed(b, regs, k);
                    b.ins().load(I64, addr, 64)
                } else {
                    b.ins().load(I64, regs, 64 + 8 * (j % 128) as i32)
                };
                let tag = b.ins().band_imm(x, 1);
                let bad = b.ins().icmp_imm(Ne, tag, 0);
                guard(b, bad, slow);
                let (sum, overflow) = b.ins().sadd_overflow(a, x);
                guard(b, overflow, slow);
                a = sum;
            }
            zero
        }
        Flags | Remainder | Divisible | Indexed => {
            let k = b.ins().band_imm(i, 127);
            if case == Indexed {
                let limit = b.ins().load(I64, ctx, LIMIT);
                let bad = b.ins().icmp(Uge, k, limit);
                guard(b, bad, slow);
            }
            let addr = indexed(b, regs, k);
            let x = b.ins().load(I64, addr, 64);
            match case {
                Indexed => x,
                Flags => {
                    let neg = b.ins().icmp_imm(Slt, x, 0);
                    let branch = b.create_block();
                    let flip = b.create_block();
                    let join = b.create_block();
                    let y = b.append_block_param(join, I64);
                    b.ins().jump(branch, &[]);
                    b.switch_to_block(branch);
                    b.ins().brif(neg, flip, &[], join, &[x]);
                    b.switch_to_block(flip);
                    let v = b.ins().ineg(x);
                    b.ins().jump(join, &[v]);
                    b.switch_to_block(join);
                    y
                }
                _ => {
                    let divisor = b.ins().load(I64, regs, 16);
                    let rem = b.ins().srem(x, divisor);
                    let signs = b.ins().bxor(rem, divisor);
                    let differ = b.ins().icmp_imm(Slt, signs, 0);
                    let adjust = b.create_block();
                    let done = b.create_block();
                    let y = b.append_block_param(done, I64);
                    b.ins().brif(differ, adjust, &[], done, &[rem]);
                    b.switch_to_block(adjust);
                    let exact = b.ins().icmp_imm(Eq, rem, 0);
                    let sum = b.ins().iadd(rem, divisor);
                    let fixed = b.ins().select(exact, rem, sum);
                    b.ins().jump(done, &[fixed]);
                    b.switch_to_block(done);
                    if case == Divisible {
                        let divisible = b.ins().icmp_imm(Eq, y, 0);
                        b.ins().uextend(I64, divisible)
                    } else {
                        y
                    }
                }
            }
        }
        Fields => {
            let obj = b.ins().iadd_imm(regs, 25);
            let shape = b.ins().load(I64, obj, -1);
            let bad = b.ins().icmp_imm(Ne, shape, 0x51);
            guard(b, bad, slow);
            let x = b.ins().load(I64, obj, 15);
            let y = b.ins().load(I64, obj, 23);
            let prod = b.ins().imul(y, i);
            b.ins().iadd(x, prod)
        }
        Constant => {
            let by = b.ins().iconst(I64, 7);
            let q = b.ins().sdiv(i, by);
            let r = b.ins().srem(i, by);
            b.ins().iadd(q, r)
        }
        Dispatch => {
            let k = b.ins().band_imm(i, 7);
            let join = b.create_block();
            let y = b.append_block_param(join, I64);
            let [v, w, x, z, d] = [2, 7, -5, 9, 1].map(|n| b.ins().iconst(I64, n));
            let table = b.create_jump_table(
                (join, &[d]),
                &[(join, &[v]), (join, &[w]), (join, &[x]), (join, &[z])],
            );
            b.ins().br_table(k, table);
            b.switch_to_block(join);
            y
        }
        Resume => {
            let busy = b.ins().uload8(I64, regs, 8);
            guard(b, busy, slow);
            let target = b.ins().load(I64, ctx, CODE);
            let sig = b.import_signature(signature());
            let request = b.ins().bnot(i);
            let call = b.ins().call_indirect(sig, target, &[ctx, request, regs]);
            b.inst_results(call)[0]
        }
        Helper | Protected => {
            let h = b.import_function(helper, helper_sig());
            let x = b.ins().load(I64, regs, 0);
            if case == Protected {
                let normal = b.create_block();
                let result = b.append_block_param(normal, I64);
                b.ins().try_call(h, &[i, x], normal, &[], slow, &[]);
                b.switch_to_block(normal);
                result
            } else {
                let call = b.ins().call(h, &[i, x]);
                b.inst_results(call)[0]
            }
        }
        _ => unreachable!(),
    };
    let next = b.ins().iadd(a, y);
    if case == Indexed {
        let by = b.ins().iconst(I64, 120);
        let k = b.ins().urem(i, by);
        let addr = indexed(b, regs, k);
        b.ins().store(next, addr, 136 * 8);
    }
    let j = b.ins().iadd_imm(i, 1);
    b.ins().jump(head, &[j, next]);
    b.switch_to_block(end);
    b.ins().return_(&[acc]);
    if !matches!(
        case,
        Collatz | Poll | Tagged | Region | Large | Indexed | Fields | Resume | Protected
    ) {
        return;
    }
    b.set_cold_block(slow);
    b.switch_to_block(slow);
    let fail = b.ins().iconst(I64, -1);
    b.ins().return_(&[fail]);
}

/// The VM's registers stay in memory, so no branch passes anything. The loop
/// ends in a branch to its head; only the rare path jumps there.
fn poll_last(b: &mut Builder, ctx: Value, n: Value, regs: Value) {
    let [head, body, rare, end] = [(); 4].map(|()| b.create_block());
    let zero = b.ins().iconst(I64, 0);
    for k in 136..139 {
        b.ins().store(zero, regs, k * 8);
    }
    b.ins().jump(head, &[]);
    b.switch_to_block(head);
    let i = b.ins().load(I64, regs, 136 * 8);
    let more = b.ins().icmp(Slt, i, n);
    b.ins().brif(more, body, &[], end, &[]);
    b.switch_to_block(body);
    let acc = b.ins().load(I64, regs, 137 * 8);
    let acc = b.ins().iadd(acc, i);
    b.ins().store(acc, regs, 137 * 8);
    let next = b.ins().iadd_imm(i, 1);
    b.ins().store(next, regs, 136 * 8);
    let flag = b.ins().load(I64, ctx, POLL_PTR);
    let pending = b.ins().uload8(I64, flag, 0);
    b.ins().brif(pending, rare, &[], head, &[]);
    b.switch_to_block(end);
    let acc = b.ins().load(I64, regs, 137 * 8);
    b.ins().return_(&[acc]);
    b.set_cold_block(rare);
    b.switch_to_block(rare);
    let seen = b.ins().load(I64, regs, 138 * 8);
    let seen = b.ins().iadd_imm(seen, 1);
    b.ins().store(seen, regs, 138 * 8);
    b.ins().jump(head, &[]);
}

fn recursive(b: &mut Builder, ctx: Value, n: Value, regs: Value) {
    let leaf = b.create_block();
    let calls = b.create_block();
    let small = b.ins().icmp_imm(Slt, n, 2);
    b.ins().brif(small, leaf, &[], calls, &[]);
    b.switch_to_block(leaf);
    let tagged = b.ins().ishl_imm(n, 1);
    b.ins().return_(&[tagged]);
    b.switch_to_block(calls);
    let sig = b.import_signature(signature());
    let mut call = |offset| {
        let target = b.ins().load(I64, ctx, CODE);
        let k = b.ins().iadd_imm(n, offset);
        let frame = b.ins().iadd_imm(regs, 8);
        b.ins().store(k, regs, 0);
        let c = b.ins().call_indirect(sig, target, &[ctx, k, frame]);
        b.inst_results(c)[0]
    };
    let x = call(-1);
    let y = call(-2);
    let sum = b.ins().iadd(x, y);
    b.ins().return_(&[sum]);
}

fn copies(b: &mut Builder, case: Case, n: Value, regs: Value) {
    let head = b.create_block();
    let body = b.create_block();
    let end = b.create_block();
    let i = b.append_block_param(head, I64);
    let indices: Vec<i32> = if case == Rotate {
        vec![0, 6, 7, 8]
    } else {
        (8..24).collect()
    };
    let mut args = vec![b.ins().iconst(I64, 0)];
    let mut values = Vec::new();
    for k in indices {
        args.push(b.ins().load(I64, regs, k * 8));
        values.push(b.append_block_param(head, I64));
    }
    b.ins().jump(head, &args);
    b.switch_to_block(head);
    let more = b.ins().icmp(Slt, i, n);
    b.ins().brif(more, body, &[], end, &[]);
    b.switch_to_block(body);
    args.clear();
    args.push(b.ins().iadd_imm(i, 1));
    if case == Rotate {
        args.extend([
            values[1],
            values[2],
            values[0],
            b.ins().iadd(values[3], values[0]),
        ]);
    } else {
        for (k, &v) in values.iter().enumerate() {
            let x = b.ins().bxor_imm(i, k as i64);
            args.push(b.ins().iadd(v, x));
        }
    }
    b.ins().jump(head, &args);
    b.switch_to_block(end);
    let result = values
        .into_iter()
        .reduce(|x, y| {
            if case == Rotate {
                b.ins().bxor(x, y)
            } else {
                b.ins().iadd(x, y)
            }
        })
        .unwrap();
    b.ins().return_(&[result]);
}

fn floats(b: &mut Builder, case: Case, ctx: Value, n: Value, regs: Value, helper: FuncId) {
    let delta = b.ins().load(F64, regs, 32);
    let head = b.create_block();
    let check = b.create_block();
    let body = b.create_block();
    let end = b.create_block();
    let i = b.append_block_param(head, I64);
    let a = b.append_block_param(head, F64);
    let zero = b.ins().iconst(I64, 0);
    b.ins().jump(head, &[zero, delta]);
    b.switch_to_block(head);
    let more = b.ins().icmp(Slt, i, n);
    b.ins().brif(more, check, &[], end, &[]);
    b.switch_to_block(check);
    let mut exit = None;
    let acc = if case == FloatSlots {
        b.ins().jump(body, &[]);
        a
    } else {
        let helper = b.import_function(helper, helper_sig());
        let rare = b.create_block();
        b.set_cold_block(rare);
        let join = case == FloatRejoin;
        let bad = if join {
            let k = b.ins().band_imm(i, 255);
            b.ins().icmp_imm(Eq, k, 255)
        } else {
            let ptr = b.ins().load(I64, ctx, POLL_PTR);
            b.ins().uload8(I64, ptr, 0)
        };
        let acc = if join {
            let param = b.append_block_param(body, F64);
            b.ins().brif(bad, rare, &[], body, &[a]);
            param
        } else {
            b.ins().brif(bad, rare, &[], body, &[]);
            a
        };
        let emit = move |b: &mut Builder| {
            b.switch_to_block(rare);
            let seven = b.ins().iconst(I64, 7);
            let call = b.ins().call(helper, &[i, seven]);
            let x = b.inst_results(call)[0];
            let y = b.ins().fcvt_from_sint(F64, x);
            if join {
                let sum = b.ins().fadd(a, y);
                b.ins().jump(body, &[sum]);
            } else {
                let sum = b.ins().fadd(delta, y);
                let bits = b.ins().bitcast(I64, sum);
                b.ins().return_(&[bits]);
            }
        };
        if case == FloatExit {
            exit = Some(emit)
        } else {
            emit(b)
        }
        acc
    };
    b.switch_to_block(body);
    let j = b.ins().iadd_imm(i, 1);
    let step = if case == FloatSlots {
        let d = b.ins().fcvt_from_sint(F64, j);
        let x = b.ins().fdiv(delta, d);
        let slot = b.declare_var(F64);
        b.def_var(slot, x);
        let next = b.create_block();
        b.ins().jump(next, &[]);
        b.switch_to_block(next);
        b.use_var(slot)
    } else {
        delta
    };
    let next = b.ins().fadd(acc, step);
    b.ins().jump(head, &[j, next]);
    b.switch_to_block(end);
    let bits = b.ins().bitcast(I64, a);
    b.ins().return_(&[bits]);
    if let Some(emit) = exit {
        emit(b);
    }
}

// A longer trace through the emitter. Keep a cached pointer and a partial
// result in variables, materializing the current state at observable exits.
fn mixed(b: &mut Builder, ctx: Value, n: Value, regs: Value, helper: FuncId) {
    let file = b.declare_var(I64);
    let sum = b.declare_var(I64);
    let head = b.create_block();
    let body = b.create_block();
    let stop = b.create_block();
    let end = b.create_block();
    let i = b.append_block_param(head, I64);
    let zero = b.ins().iconst(I64, 0);
    b.def_var(file, regs);
    b.def_var(sum, zero);
    b.ins().jump(head, &[zero]);
    b.switch_to_block(head);
    let more = b.ins().icmp(Slt, i, n);
    b.ins().brif(more, body, &[], end, &[]);
    b.switch_to_block(body);
    let h = b.import_function(helper, helper_sig());
    for j in 0..8 {
        b.set_srcloc(SourceLoc::new(j + 1));
        let slow = b.create_block();
        let join = b.create_block();
        let word = b.append_block_param(join, I64);
        let at = b.ins().iadd_imm(i, i64::from(j));
        let k = b.ins().band_imm(at, 127);
        let base = b.use_var(file);
        let addr = indexed(b, base, k);
        let x = b.ins().load(I64, addr, 64);
        let tag = b.ins().band_imm(x, 1);
        b.ins().brif(tag, slow, &[], join, &[x]);
        b.set_cold_block(slow);
        b.switch_to_block(slow);
        let c = b.ins().call(h, &[x, i]);
        let y = b.inst_results(c)[0];
        b.ins().jump(join, &[y]);
        b.switch_to_block(join);
        let old = b.use_var(sum);
        let new = b.ins().iadd(old, word);
        b.def_var(sum, new);
    }
    let next = b.ins().iadd_imm(i, 1);
    let base = b.use_var(file);
    b.ins().store(next, base, 137 * 8);
    let ptr = b.ins().load(I64, ctx, POLL_PTR);
    let asked = b.ins().uload8(I64, ptr, 0);
    b.ins().brif(asked, stop, &[], head, &[next]);
    b.set_cold_block(stop);
    b.switch_to_block(stop);
    let saved = b.use_var(sum);
    let base = b.use_var(file);
    b.ins().store(saved, base, 136 * 8);
    let fail = b.ins().iconst(I64, -1);
    b.ins().return_(&[fail]);
    b.switch_to_block(end);
    let result = b.use_var(sum);
    let base = b.use_var(file);
    b.ins().store(result, base, 136 * 8);
    b.ins().return_(&[result]);
}

fn particles(b: &mut Builder, n: Value, regs: Value) {
    let head = b.create_block();
    let body = b.create_block();
    let slow = b.create_block();
    let end = b.create_block();
    let i = b.append_block_param(head, I64);
    let acc = b.append_block_param(head, F64);
    let zero = b.ins().iconst(I64, 0);
    let init = b.ins().f64const(0.);
    b.ins().jump(head, &[zero, init]);
    b.switch_to_block(head);
    let more = b.ins().icmp(Slt, i, n);
    b.ins().brif(more, body, &[], end, &[]);
    b.switch_to_block(body);
    let k = b.ins().band_imm(i, 127);
    let addr = indexed(b, regs, k);
    let w = b.ins().load(I64, addr, 64);
    let tag = b.ins().band_imm(w, 5);
    let bad = b.ins().icmp_imm(Ne, tag, 5);
    guard(b, bad, slow);
    let sign = b.ins().ishl_imm(w, 62);
    let payload = b.ins().ushr_imm(w, 3);
    let bits = b.ins().iadd(sign, payload);
    let bits = b.ins().iadd_imm(bits, -(1 << 60));
    let x = b.ins().bitcast(F64, bits);
    let dt = b.ins().load(F64, regs, 32);
    let step = b.ins().fmul(x, dt);
    let next = b.ins().fadd(acc, step);
    let j = b.ins().iadd_imm(i, 1);
    b.ins().jump(head, &[j, next]);
    b.switch_to_block(end);
    let bits = b.ins().bitcast(I64, acc);
    b.ins().return_(&[bits]);
    b.set_cold_block(slow);
    b.switch_to_block(slow);
    let fail = b.ins().iconst(I64, -1);
    b.ins().return_(&[fail]);
}
