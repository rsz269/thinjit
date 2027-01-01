//! Compiles small functions and runs them.

use Type::*;
use thinjit::{
    CallConv, FloatCC, FuncId, Function, FunctionBuilder, IntCC, Module, RETURN_ADDRESS_AT,
    Signature, Type, Value,
};

/// Builds a function with `body`, which gets the builder and the entry block's
/// parameters, compiles it in `m` and gives its address.
fn compile(
    m: &mut Module,
    params: &[Type],
    returns: &[Type],
    body: impl FnOnce(&mut FunctionBuilder, &[Value]),
) -> *const u8 {
    let (id, func) = build(m, "f", params, returns, body);
    m.define_function(id, &func)
        .unwrap_or_else(|e| panic!("{e}\n{func}"));
    m.finalize().unwrap();
    m.get_function(id).unwrap()
}

fn build(
    m: &mut Module,
    name: &str,
    params: &[Type],
    returns: &[Type],
    body: impl FnOnce(&mut FunctionBuilder, &[Value]),
) -> (FuncId, Function) {
    let sig = Signature::new(params, returns);
    let id = m.declare_function(name, sig.clone());
    let mut func = Function::new(name, sig);
    let mut b = FunctionBuilder::new(&mut func);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let ps = b.block_params(entry).to_vec();
    body(&mut b, &ps);
    b.finalize();
    (id, func)
}

macro_rules! jit {
    ($m:expr, fn($($p:ty),*) -> $r:ty, $params:expr, $returns:expr, $body:expr) => {{
        let p = compile($m, $params, $returns, $body);
        unsafe { std::mem::transmute::<*const u8, thinjit::system_v!(extern "C" fn($($p),*) -> $r)>(p) }
    }};
}

#[test]
fn loop_sums() {
    // sum of 0..n
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let head = b.create_block();
        let body = b.create_block();
        let exit = b.create_block();
        let i = b.append_block_param(head, I64);
        let acc = b.append_block_param(head, I64);
        let res = b.append_block_param(exit, I64);
        let zero = b.ins().iconst(I64, 0);
        b.ins().jump(head, &[zero, zero]);
        b.switch_to_block(head);
        let more = b.ins().icmp(IntCC::Slt, i, p[0]);
        b.ins().brif(more, body, &[], exit, &[acc]);
        b.switch_to_block(body);
        let acc2 = b.ins().iadd(acc, i);
        let i2 = b.ins().iadd_imm(i, 1);
        b.ins().jump(head, &[i2, acc2]);
        b.switch_to_block(exit);
        b.ins().return_(&[res]);
    });
    assert_eq!(f(0), 0);
    assert_eq!(f(10), 45);
    assert_eq!(f(100_000), 4_999_950_000);
}

/// A shift by a constant combined with another value, which code
/// generation may fold.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ShiftForm {
    /// `x << c` with `x >> (bits - c)` by `iadd`, `bor` or `bxor`, maybe the
    /// other way round: a rotation.
    Rot(u8, bool),
    /// `(x >> c) & (2^w - 1)`: a bit field.
    Field(u32),
    /// `iadd`, `isub`, `band`, `bor` or `bxor` of `y` and `x` shifted by
    /// `ishl`, `ushr` or `sshr`, maybe the shifted one first.
    Op(u8, u8, bool),
}

fn build_shift_form(b: &mut FunctionBuilder, p: &[Value], ty: Type, c: i64, form: ShiftForm) {
    let bits = ty.bits() as i64;
    let (x, y) = (p[0], p[1]);
    let r = match form {
        ShiftForm::Rot(op, swap) => {
            let l = b.ins().ishl_imm(x, c);
            let h = b.ins().ushr_imm(x, bits - c);
            let (l, h) = if swap { (h, l) } else { (l, h) };
            match op {
                0 => b.ins().iadd(l, h),
                1 => b.ins().bor(l, h),
                _ => b.ins().bxor(l, h),
            }
        }
        ShiftForm::Field(w) => {
            let mask = if w == 64 {
                -1
            } else {
                (1i64 << w).wrapping_sub(1)
            };
            let mask = (mask << (64 - bits)) >> (64 - bits);
            let f = b.ins().ushr_imm(x, c);
            b.ins().band_imm(f, mask)
        }
        ShiftForm::Op(op, kind, shifted_first) => {
            let s = match kind {
                0 => b.ins().ishl_imm(x, c),
                1 => b.ins().ushr_imm(x, c),
                _ => b.ins().sshr_imm(x, c),
            };
            let (p, q) = if shifted_first { (s, y) } else { (y, s) };
            match op {
                0 => b.ins().iadd(p, q),
                1 => b.ins().isub(p, q),
                2 => b.ins().band(p, q),
                3 => b.ins().bor(p, q),
                _ => b.ins().bxor(p, q),
            }
        }
    };
    b.ins().return_(&[r]);
}

/// What `build_shift_form` computes, at `bits` bits, sign-extended.
fn shift_form_model(bits: u32, c: u32, form: ShiftForm, x: i64, y: i64) -> i64 {
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let sext = |v: u64| ((v << (64 - bits)) as i64) >> (64 - bits);
    let (ux, uy) = (x as u64 & mask, y as u64 & mask);
    let shl = |v: u64, n: u32| (v << n) & mask;
    let r = match form {
        ShiftForm::Rot(op, swap) => {
            let (l, h) = (shl(ux, c), ux >> (bits - c));
            let (p, q) = if swap { (h, l) } else { (l, h) };
            match op {
                0 => p.wrapping_add(q),
                1 => p | q,
                _ => p ^ q,
            }
        }
        ShiftForm::Field(w) => (ux >> c) & if w == 64 { u64::MAX } else { (1 << w) - 1 },
        ShiftForm::Op(op, kind, shifted_first) => {
            let s = match kind {
                0 => shl(ux, c),
                1 => ux >> c,
                _ => (sext(ux) >> c) as u64 & mask,
            };
            let (p, q) = if shifted_first { (s, uy) } else { (uy, s) };
            match op {
                0 => p.wrapping_add(q),
                1 => p.wrapping_sub(q),
                2 => p & q,
                3 => p | q,
                _ => p ^ q,
            }
        }
    };
    sext(r & mask)
}

#[test]
fn shifts_by_constants_combined() {
    let mut forms = Vec::new();
    for op in 0..3 {
        for swap in [false, true] {
            forms.push(ShiftForm::Rot(op, swap));
        }
    }
    for w in [1, 2, 8, 31, 32, 63, 64] {
        forms.push(ShiftForm::Field(w));
    }
    for op in 0..5 {
        for kind in 0..3 {
            for first in [false, true] {
                forms.push(ShiftForm::Op(op, kind, first));
            }
        }
    }
    let xs = [
        0i64,
        1,
        -1,
        0x0123_4567_89ab_cdef,
        i64::MIN,
        i64::MAX,
        -0x7654_3210_fedc_ba98,
    ];
    let ys = [0i64, 5, -3, 0x5555_aaaa_5555_aaaa];
    let mut m = Module::new();
    for ty in [I64, I32] {
        let bits = ty.bits();
        for c in [1, 3, 31, bits - 1] {
            for &form in &forms {
                if matches!(form, ShiftForm::Field(w) if w > bits) {
                    continue;
                }
                let k = c as i64;
                let f: Box<dyn Fn(i64, i64) -> i64> = if ty == I64 {
                    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
                        build_shift_form(b, p, I64, k, form)
                    });
                    Box::new(move |x, y| f(x, y))
                } else {
                    let f = jit!(&mut m, fn(i32, i32) -> i32, &[I32, I32], &[I32], |b, p| {
                        build_shift_form(b, p, I32, k, form)
                    });
                    Box::new(move |x, y| f(x as i32, y as i32) as i64)
                };
                for &x in &xs {
                    for &y in &ys {
                        let want = shift_form_model(bits, c, form, x, y);
                        assert_eq!((ty, c, form, x, y, f(x, y)), (ty, c, form, x, y, want));
                    }
                }
            }
        }
    }
}

#[test]
fn branch_arguments_are_a_parallel_move() {
    // Fibonacci by swapping two block parameters: (a, b) -> (b, a + b).
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let head = b.create_block();
        let exit = b.create_block();
        let n = b.append_block_param(head, I64);
        let x = b.append_block_param(head, I64);
        let y = b.append_block_param(head, I64);
        let zero = b.ins().iconst(I64, 0);
        let one = b.ins().iconst(I64, 1);
        b.ins().jump(head, &[p[0], zero, one]);
        b.switch_to_block(head);
        let sum = b.ins().iadd(x, y);
        let n1 = b.ins().iadd_imm(n, -1);
        b.ins().brif(n, head, &[n1, y, sum], exit, &[]);
        b.switch_to_block(exit);
        b.ins().return_(&[x]);
    });
    assert_eq!(f(0), 0);
    assert_eq!(f(1), 1);
    assert_eq!(f(10), 55);
    assert_eq!(f(90), 2880067194370816120);
}

#[test]
fn recursive_calls_through_the_module() {
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let id = m.declare_function("fib", sig.clone());
    let mut func = Function::new("fib", sig.clone());
    let mut b = FunctionBuilder::new(&mut func);
    let me = b.import_function(id, sig);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let n = b.block_params(entry)[0];
    let small = b.create_block();
    let big = b.create_block();
    let two = b.ins().iconst(I64, 2);
    let lt = b.ins().icmp(IntCC::Slt, n, two);
    b.ins().brif(lt, small, &[], big, &[]);
    b.switch_to_block(small);
    b.ins().return_(&[n]);
    b.switch_to_block(big);
    let n1 = b.ins().iadd_imm(n, -1);
    let n2 = b.ins().iadd_imm(n, -2);
    let c1 = b.ins().call(me, &[n1]);
    let r1 = b.inst_results(c1)[0];
    let c2 = b.ins().call(me, &[n2]);
    let r2 = b.inst_results(c2)[0];
    let s = b.ins().iadd(r1, r2);
    b.ins().return_(&[s]);
    m.define_function(id, &func).unwrap();
    m.finalize().unwrap();
    let fib: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    assert_eq!(fib(20), 6765);
}

/// Values used only in their block share slots with those of other blocks, and
/// with each other once they are dead: a function with a thousand temporaries
/// recurses 1,000 deep in a 256 KiB stack, where slots of their own (8 KB a
/// frame) would need 8 MB.
#[test]
fn temporaries_share_slots() {
    fn chain(mut x: i64) -> i64 {
        for i in 0..500 {
            x = x.wrapping_mul(3).wrapping_add(i);
        }
        x
    }
    fn want(n: i64) -> i64 {
        (1..=n).map(chain).fold(0, i64::wrapping_add)
    }
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let id = m.declare_function("rec", sig.clone());
    let mut func = Function::new("rec", sig.clone());
    let mut b = FunctionBuilder::new(&mut func);
    let me = b.import_function(id, sig);
    let (entry, done, more) = (b.create_block(), b.create_block(), b.create_block());
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let n = b.block_params(entry)[0];
    b.ins().brif(n, more, &[], done, &[]);
    b.switch_to_block(done);
    b.ins().return_(&[n]);
    b.switch_to_block(more);
    let mut x = n;
    for i in 0..500 {
        let t = b.ins().imul_imm(x, 3);
        x = b.ins().iadd_imm(t, i);
    }
    let n1 = b.ins().iadd_imm(n, -1);
    let call = b.ins().call(me, &[n1]);
    let rest = b.inst_results(call)[0];
    let sum = b.ins().iadd(x, rest);
    b.ins().return_(&[sum]);
    m.define_function(id, &func).unwrap();
    m.finalize().unwrap();
    // SAFETY: `rec` was built with one i64 in and one out.
    let rec: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    let got = std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(move || rec(1000))
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(got, want(1000));
}

thinjit::system_v! {
    extern "C" fn mix(a: i64, b: i64, c: f64, d: i32) -> f64 {
        (a * 10 + b) as f64 + c * d as f64
    }
}

#[test]
fn external_and_indirect_calls() {
    let mut m = Module::new();
    let sig = Signature::new(&[I64, I64, F64, I32], &[F64]);
    let ext = m.declare_extern("mix", sig.clone(), mix as *const u8);
    let f = jit!(&mut m, fn(i64) -> f64, &[I64], &[F64], |b, p| {
        let fr = b.import_function(ext, sig.clone());
        let sr = b.import_signature(sig.clone());
        let a = b.ins().iconst(I64, 4);
        let c = b.ins().f64const(0.5);
        let d = b.ins().iconst(I32, 3);
        let r1 = b.ins().call(fr, &[a, p[0], c, d]);
        let r1 = b.inst_results(r1)[0];
        let addr = b.ins().iconst(I64, mix as *const () as usize as i64);
        let r2 = b.ins().call_indirect(sr, addr, &[p[0], a, r1, d]);
        let r2 = b.inst_results(r2)[0];
        b.ins().return_(&[r2]);
    });
    // mix(4, 2, 0.5, 3) = 43.5; mix(2, 4, 43.5, 3) = 154.5
    assert_eq!(f(2), 154.5);
}

#[test]
fn integer_arithmetic() {
    use thinjit::ir::BinaryOp;
    let ops = [
        (BinaryOp::Iadd, i64::wrapping_add as fn(i64, i64) -> i64),
        (BinaryOp::Isub, i64::wrapping_sub),
        (BinaryOp::Imul, i64::wrapping_mul),
        (BinaryOp::Umulhi, |a, b| {
            ((a as u64 as u128 * b as u64 as u128) >> 64) as i64
        }),
        (BinaryOp::Sdiv, |a, b| a.wrapping_div(b)),
        (BinaryOp::Srem, |a, b| a.wrapping_rem(b)),
        (BinaryOp::Udiv, |a, b| ((a as u64) / (b as u64)) as i64),
        (BinaryOp::Urem, |a, b| ((a as u64) % (b as u64)) as i64),
        (BinaryOp::Band, |a, b| a & b),
        (BinaryOp::Bor, |a, b| a | b),
        (BinaryOp::Bxor, |a, b| a ^ b),
        (BinaryOp::Ishl, |a, b| a.wrapping_shl(b as u32)),
        (BinaryOp::Sshr, |a, b| a.wrapping_shr(b as u32)),
        (BinaryOp::Ushr, |a, b| {
            ((a as u64).wrapping_shr(b as u32)) as i64
        }),
        (BinaryOp::Rotr, |a, b| a.rotate_right(b as u32 & 63)),
    ];
    let inputs = [
        (7, 3),
        (-7, 3),
        (i64::MAX, 2),
        (-1, 63),
        (12345678901, -97),
        (1 << 40, 65),
    ];
    let mut m = Module::new();
    for (op, reference) in ops {
        let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let r = binary(b, op, p[0], p[1]);
            b.ins().return_(&[r]);
        });
        for (x, y) in inputs {
            assert_eq!((op, x, y, f(x, y)), (op, x, y, reference(x, y)));
        }
    }
}

fn binary(b: &mut FunctionBuilder, op: thinjit::ir::BinaryOp, x: Value, y: Value) -> Value {
    use thinjit::ir::BinaryOp::*;
    let i = b.ins();
    match op {
        Iadd => i.iadd(x, y),
        Isub => i.isub(x, y),
        Imul => i.imul(x, y),
        Umulhi => i.umulhi(x, y),
        Sdiv => i.sdiv(x, y),
        Udiv => i.udiv(x, y),
        Srem => i.srem(x, y),
        Urem => i.urem(x, y),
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
        Fdiv => i.fdiv(x, y),
    }
}

#[test]
fn narrow_integers() {
    // i8 arithmetic, then right shifts and division that see the sign.
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let x = b.ins().ireduce(I8, p[0]);
        let y = b.ins().ireduce(I8, p[1]);
        let s = b.ins().iadd(x, y); // wraps in 8 bits
        let sh = b.ins().iconst(I8, 9); // modulo 8: 1
        let a = b.ins().sshr(s, sh);
        let u = b.ins().ushr(s, sh);
        let d = b.ins().sdiv(s, y);
        let lt = b.ins().icmp(IntCC::Slt, s, y);
        let ult = b.ins().icmp(IntCC::Ult, s, y);
        let parts = [a, u, d, lt, ult];
        let mut acc = b.ins().iconst(I64, 0);
        for (n, &v) in parts.iter().enumerate() {
            let wide = if n == 1 {
                b.ins().uextend(I64, v)
            } else {
                b.ins().sextend(I64, v)
            };
            let k = b.ins().iconst(I64, 1 << (12 * n));
            let scaled = b.ins().imul(wide, k);
            acc = b.ins().iadd(acc, scaled);
        }
        b.ins().return_(&[acc]);
    });
    let reference = |x: i64, y: i64| {
        let (x, y) = (x as i8, y as i8);
        let s = x.wrapping_add(y);
        let parts = [
            (s >> 1) as i64,
            ((s as u8) >> 1) as i64,
            s.wrapping_div(y) as i64,
            (s < y) as i64,
            ((s as u8) < (y as u8)) as i64,
        ];
        parts.iter().enumerate().fold(0i64, |acc, (n, &v)| {
            acc.wrapping_add(v.wrapping_mul(1 << (12 * n)))
        })
    };
    for (x, y) in [
        (100, 100),
        (-3, 5),
        (0x1_7f, 1),
        (-128, -1),
        (7, -2),
        (0x5_00, 3),
    ] {
        assert_eq!((x, y, f(x, y)), (x, y, reference(x, y)));
    }
}

#[test]
fn overflow_arithmetic() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let (s, o1) = b.ins().sadd_overflow(p[0], p[1]);
        let (_, o2) = b.ins().smul_overflow(p[0], p[1]);
        let x = b.ins().ireduce(I32, p[0]);
        let y = b.ins().ireduce(I32, p[1]);
        let (_, o3) = b.ins().ssub_overflow(x, y);
        let flags = [o1, o2, o3];
        let mut acc = b.ins().iconst(I64, 0);
        for (n, &o) in flags.iter().enumerate() {
            let w = b.ins().uextend(I64, o);
            let k = b.ins().iconst(I64, n as i64);
            let sh = b.ins().ishl(w, k);
            acc = b.ins().bor(acc, sh);
        }
        let s8 = b.ins().iconst(I64, 8);
        let s = b.ins().ishl(s, s8);
        let r = b.ins().bor(acc, s);
        b.ins().return_(&[r]);
    });
    let reference = |x: i64, y: i64| {
        let (s, o1) = x.overflowing_add(y);
        let o2 = x.overflowing_mul(y).1;
        let o3 = (x as i32).overflowing_sub(y as i32).1;
        (o1 as i64 | (o2 as i64) << 1 | (o3 as i64) << 2) | s << 8
    };
    for (x, y) in [
        (1, 2),
        (i64::MAX, 1),
        (1 << 32, 1 << 32),
        (i32::MIN as i64, 1),
        (-5, i64::MIN),
    ] {
        assert_eq!((x, y, f(x, y)), (x, y, reference(x, y)));
    }
}

/// A branch or select on `icmp eq/ne flag, 0` of an overflow flag or a
/// compare's bool, the way the host checks its integer arithmetic.
#[test]
fn branching_on_a_compared_flag() {
    let mut m = Module::new();
    let f = jit!(
        &mut m,
        fn(i64, i64, f64) -> i64,
        &[I64, I64, F64],
        &[I64],
        |b, p| {
            let (s, o) = b.ins().ssub_overflow(p[0], p[1]);
            let zero = b.ins().iconst(I8, 0);
            let no = b.ins().icmp(IntCC::Eq, o, zero);
            let fine = b.create_block();
            let over = b.create_block();
            b.ins().brif(no, fine, &[], over, &[]);
            b.switch_to_block(over);
            let k = b.ins().iconst(I64, -1);
            b.ins().return_(&[k]);
            b.switch_to_block(fine);
            // The same through a select, and of a float compare that is false
            // for NaN.
            let (_, o) = b.ins().sadd_overflow(s, s);
            let zero = b.ins().iconst(I8, 0);
            let yes = b.ins().icmp(IntCC::Ne, o, zero);
            let one = b.ins().iconst(I64, 1);
            let two = b.ins().iconst(I64, 2);
            let x = b.ins().select(yes, one, two);
            let h = b.ins().f64const(0.5);
            let lt = b.ins().fcmp(FloatCC::Lt, p[2], h);
            let zero = b.ins().iconst(I8, 0);
            let ge = b.ins().icmp(IntCC::Eq, lt, zero);
            let four = b.ins().iconst(I64, 4);
            let eight = b.ins().iconst(I64, 8);
            let y = b.ins().select(ge, four, eight);
            let r = b.ins().bor(x, y);
            b.ins().return_(&[r]);
        }
    );
    let reference = |x: i64, y: i64, z: f64| {
        let Some(s) = x.checked_sub(y) else {
            return -1;
        };
        let a = if s.checked_add(s).is_none() { 1 } else { 2 };
        a | if z < 0.5 { 8 } else { 4 }
    };
    for (x, y) in [
        (5, 3),
        (i64::MIN, 1),
        (i64::MAX, -1),
        (-1, i64::MAX),
        (0, i64::MIN),
    ] {
        for z in [0.0, 1.0, f64::NAN] {
            assert_eq!(
                (x, y, z.to_bits(), f(x, y, z)),
                (x, y, z.to_bits(), reference(x, y, z))
            );
        }
    }
}

/// The flags of a compare in the block before a loop head that it falls
/// into are not the ones the head finds when the loop comes back: there,
/// a compare that set the zero flag ends the body.
#[test]
fn flags_do_not_reach_a_loop_head_through_its_back_edge() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let n = b.declare_var(I64);
        let seven = b.ins().icmp_imm(IntCC::Eq, p[0], 7);
        let (head, body, hit, exit) = (
            b.create_block(),
            b.create_block(),
            b.create_block(),
            b.create_block(),
        );
        b.ins().jump(head, &[]);
        b.switch_to_block(head);
        b.ins().brif(seven, hit, &[], body, &[]);
        b.switch_to_block(body);
        let k = b.use_var(n);
        let k = b.ins().iadd_imm(k, 1);
        b.def_var(n, k);
        // `cmp k, #2`: equal on the second time round, and back to the head.
        let more = b.ins().icmp_imm(IntCC::Ule, k, 2);
        b.ins().brif(more, head, &[], exit, &[]);
        b.switch_to_block(hit);
        let h = b.ins().iconst(I64, 100);
        b.ins().return_(&[h]);
        b.switch_to_block(exit);
        let k = b.use_var(n);
        b.ins().return_(&[k]);
    });
    for (x, want) in [(5, 3), (7, 100), (0, 3)] {
        assert_eq!((x, f(x)), (x, want));
    }
}

/// As above, with the loop entered, and its back edge returning, through
/// a block that only jumps on and is left out: the block before still
/// does not fall through to the head alone.
#[test]
fn flags_do_not_reach_a_loop_head_through_a_block_left_out() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let n = b.declare_var(I64);
        let seven = b.ins().icmp_imm(IntCC::Eq, p[0], 7);
        let hop = b.create_block();
        let (head, body, hit, exit) = (
            b.create_block(),
            b.create_block(),
            b.create_block(),
            b.create_block(),
        );
        b.ins().jump(hop, &[]);
        b.switch_to_block(hop);
        b.ins().jump(head, &[]);
        b.switch_to_block(head);
        b.ins().brif(seven, hit, &[], body, &[]);
        b.switch_to_block(body);
        let k = b.use_var(n);
        let k = b.ins().iadd_imm(k, 1);
        b.def_var(n, k);
        let more = b.ins().icmp_imm(IntCC::Ule, k, 2);
        b.ins().brif(more, hop, &[], exit, &[]);
        b.switch_to_block(hit);
        let h = b.ins().iconst(I64, 100);
        b.ins().return_(&[h]);
        b.switch_to_block(exit);
        let k = b.use_var(n);
        b.ins().return_(&[k]);
    });
    for (x, want) in [(5, 3), (7, 100), (0, 3)] {
        assert_eq!((x, f(x)), (x, want));
    }
}

/// What a function returns is computed in `rax`, also where the `return` is in
/// a block of its own, after blocks with only a jump; but not where another way
/// goes to that block, or the value is used again.
#[test]
fn returning_from_a_block_of_its_own() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let (mid, out) = (b.create_block(), b.create_block());
        let x = b.ins().imul(p[0], p[1]);
        let y = b.ins().ishl_imm(x, 1);
        b.ins().jump(mid, &[]);
        b.switch_to_block(mid);
        b.ins().jump(out, &[]);
        b.switch_to_block(out);
        b.ins().return_(&[y]);
    });
    let g = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let (low, high, out) = (b.create_block(), b.create_block(), b.create_block());
        let x = b.ins().iadd(p[0], p[1]);
        b.ins().brif(p[0], high, &[], low, &[]);
        b.switch_to_block(high);
        let y = b.ins().imul(x, p[1]);
        b.ins().jump(out, &[]);
        b.switch_to_block(out);
        let z = b.ins().isub(y, x);
        b.ins().return_(&[z]);
        b.switch_to_block(low);
        b.ins().return_(&[x]);
    });
    for (x, y) in [(3, 5), (0, 7), (-4, 9), (i64::MAX, 2)] {
        let s = x.wrapping_add(y);
        let want = match x {
            0 => s,
            _ => s.wrapping_mul(y).wrapping_sub(s),
        };
        let twice = x.wrapping_mul(y).wrapping_mul(2);
        assert_eq!((x, y, f(x, y), g(x, y)), (x, y, twice, want));
    }
}

/// So is what it is computed from, step by step, also past a branch on overflow
/// to cold code; but not a value used on both ways.
#[test]
fn returning_what_several_steps_compute() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(*const i64) -> i64, &[I64], &[I64], |b, p| {
        let next = b.create_block();
        let at = b.ins().load(I64, p[0], 0);
        let x = b.ins().load(I64, at, 8);
        let x = b.ins().ishl_imm(x, 1);
        b.ins().jump(next, &[]);
        b.switch_to_block(next);
        let y = b.ins().load(I64, p[0], 8);
        let x = b.ins().iadd(x, y);
        let x = b.ins().iadd_imm(x, 2);
        b.ins().return_(&[x]);
    });
    let checked = |again: bool| {
        move |b: &mut FunctionBuilder, p: &[Value]| {
            let (go, on, out) = (b.create_block(), b.create_block(), b.create_block());
            b.set_cold_block(out);
            let x = b.ins().load(I64, p[0], 0);
            let y = b.ins().load(I64, p[0], 8);
            // Both even? else out too, with one more on that way.
            let (even, odd) = (b.create_block(), b.create_block());
            b.set_cold_block(odd);
            let both = b.ins().bor(x, y);
            let bit = b.ins().band_imm(both, 1);
            let ok = b.ins().icmp_imm(IntCC::Eq, bit, 0);
            b.ins().brif(ok, even, &[], odd, &[]);
            b.switch_to_block(odd);
            let given = match again {
                true => b.ins().bxor(x, y),
                false => b.ins().iconst(I64, 1),
            };
            b.ins().return_(&[given]);
            b.switch_to_block(even);
            let (r, over) = b.ins().sadd_overflow(x, y);
            let fits = b.ins().icmp_imm(IntCC::Eq, over, 0);
            b.ins().brif(fits, go, &[], out, &[]);
            b.switch_to_block(go);
            b.ins().jump(on, &[]);
            b.switch_to_block(on);
            b.ins().return_(&[r]);
            b.switch_to_block(out);
            let left = match again {
                true => b.ins().bnot(r),
                false => b.ins().bxor(x, y),
            };
            b.ins().return_(&[left]);
        }
    };
    let g = jit!(
        &mut m,
        fn(*const i64) -> i64,
        &[I64],
        &[I64],
        checked(false)
    );
    let h = jit!(&mut m, fn(*const i64) -> i64, &[I64], &[I64], checked(true));
    let most = i64::MAX - 1;
    for (x, y) in [(4, 6), (-8, 8), (3, 6), (4, 7), (most, 2), (i64::MIN, -2)] {
        let inner = [y, x];
        let outer = [inner.as_ptr() as i64, y];
        let steps = x.wrapping_mul(2).wrapping_add(y).wrapping_add(2);
        assert_eq!((x, y, f(outer.as_ptr())), (x, y, steps));
        let (sum, over) = x.overflowing_add(y);
        let want = match ((x | y) & 1, over) {
            (1, _) => (1, x ^ y),
            (_, true) => (x ^ y, !sum),
            _ => (sum, sum),
        };
        let at = [x, y];
        let got = (g(at.as_ptr()), h(at.as_ptr()));
        assert_eq!((x, y, got), (x, y, want));
    }
}

/// An internal function whose only calls are in cold blocks that end it makes
/// its frame there: what it keeps in stack slots before is still there after,
/// the stack is aligned at the call, and both ways return. And one with more in
/// its frame than fits under the stack pointer, or calls that go on.
#[test]
fn a_frame_made_only_where_it_calls() {
    thinjit::system_v! {
        extern "C" fn told(x: i64, y: i64, fp: i64) -> i64 {
            #[repr(align(16))]
            struct Aligned([i64; 2]);
            let kept = std::hint::black_box(Aligned([x, y]));
            assert_eq!(&raw const kept as usize % 16, 0);
            assert_ne!(fp, 0);
            kept.0[0] * 1000 + kept.0[1]
        }
    }
    let ints = |n: usize| Signature::new(&vec![I64; n], &[I64]);
    for (words, goes_on) in [(1, false), (6, false), (40, false), (2, true)] {
        let mut m = Module::new();
        let far = m.declare_extern("told", ints(3), told as *const u8);
        let inner_sig = ints(2).with_call_conv(CallConv::Internal);
        let inner = m.declare_function("inner", inner_sig.clone());
        let mut func = Function::new("inner", inner_sig.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let told_ref = b.import_function(far, ints(3));
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let (x, y) = (b.block_params(entry)[0], b.block_params(entry)[1]);
        let slot = b.create_stack_slot(8 * words);
        for k in 0..words {
            let v = b.ins().iadd_imm(x, i64::from(k));
            b.ins().stack_store(v, slot, 8 * k as i32);
        }
        let (fast, slow, last) = (b.create_block(), b.create_block(), b.create_block());
        b.set_cold_block(slow);
        let low = b.ins().icmp(IntCC::Slt, x, y);
        b.ins().brif(low, fast, &[], slow, &[]);
        b.switch_to_block(fast);
        b.ins().jump(last, &[]);
        b.switch_to_block(last);
        let kept = b.ins().stack_load(I64, slot, 8 * (words as i32 - 1));
        let r = b.ins().isub(y, kept);
        b.ins().return_(&[r]);
        b.switch_to_block(slow);
        let kept = b.ins().stack_load(I64, slot, 0);
        let fp = b.ins().get_frame_pointer();
        let call = b.ins().call(told_ref, &[kept, y, fp]);
        let r = b.inst_results(call)[0];
        let after = b.ins().stack_load(I64, slot, 0);
        let r = b.ins().iadd(r, after);
        match goes_on {
            true => {
                b.ins().stack_store(r, slot, 8);
                b.ins().jump(last, &[]);
            }
            false => {
                b.ins().return_(&[r]);
            }
        }
        m.define_function(inner, &func).unwrap();
        let outer = m.declare_function("outer", ints(2));
        let mut func = Function::new("outer", ints(2));
        let mut b = FunctionBuilder::new(&mut func);
        let inner_ref = b.import_function(inner, inner_sig);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let args = b.block_params(entry).to_vec();
        let call = b.ins().call(inner_ref, &args);
        let r = b.inst_results(call)[0];
        b.ins().return_(&[r]);
        m.define_function(outer, &func).unwrap();
        m.finalize().unwrap();
        let f = m.get_function(outer).unwrap();
        // SAFETY: the signature it was made with.
        let f = unsafe {
            std::mem::transmute::<*const u8, thinjit::system_v!(extern "C" fn(i64, i64) -> i64)>(f)
        };
        let last = i64::from(words) - 1;
        let slow = match goes_on {
            true => 3 - (9 * 1000 + 3 + 9),
            false => 9 * 1000 + 3 + 9,
        };
        assert_eq!((words, f(2, 10), f(9, 3)), (words, 10 - (2 + last), slow));
    }
}

/// A float computed in `rax` and returned at once is still returned in `xmm0`.
#[test]
fn returning_a_float_made_just_before() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> f64, &[I64], &[F64], |b, p| {
        let x = b.ins().bitcast(F64, p[0]);
        b.ins().return_(&[x]);
    });
    let g = jit!(&mut m, fn() -> f64, &[], &[F64], |b, _| {
        let x = b.ins().f64const(2.5);
        b.ins().return_(&[x]);
    });
    let bits = (-1.25f64).to_bits() as i64;
    assert_eq!((f(bits), g()), (-1.25, 2.5));
}

#[test]
fn floats() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(f64, f64) -> f64, &[F64, F64], &[F64], |b, p| {
        let s = b.ins().fadd(p[0], p[1]);
        let d = b.ins().fsub(s, p[1]);
        let q = b.ins().fdiv(d, p[1]);
        let n = b.ins().fneg(q);
        let a = b.ins().fabs(n);
        let r = b.ins().sqrt(a);
        let t = b.ins().fmul(r, p[1]);
        b.ins().return_(&[t]);
    });
    let reference = |x: f64, y: f64| (-(((x + y) - y) / y)).abs().sqrt() * y;
    for (x, y) in [(2.0, 8.0), (-9.0, 3.0), (1e300, 1e-300), (0.0, -0.0)] {
        let (got, want) = (f(x, y), reference(x, y));
        assert!(
            got.to_bits() == want.to_bits() || (got.is_nan() && want.is_nan()),
            "{x} {y}: {got} {want}"
        );
    }
}

#[test]
fn comparisons() {
    let fccs = [
        FloatCC::Eq,
        FloatCC::Ne,
        FloatCC::Lt,
        FloatCC::Le,
        FloatCC::Gt,
        FloatCC::Ge,
        FloatCC::Ordered,
        FloatCC::Unordered,
    ];
    let fref = |cc: FloatCC, x: f64, y: f64| match cc {
        FloatCC::Eq => x == y,
        FloatCC::Ne => x != y,
        FloatCC::Lt => x < y,
        FloatCC::Le => x <= y,
        FloatCC::Gt => x > y,
        FloatCC::Ge => x >= y,
        FloatCC::Ordered => !x.is_nan() && !y.is_nan(),
        FloatCC::Unordered => x.is_nan() || y.is_nan(),
    };
    let mut m = Module::new();
    for cc in fccs {
        let f = jit!(&mut m, fn(f64, f64) -> i64, &[F64, F64], &[I64], |b, p| {
            let c = b.ins().fcmp(cc, p[0], p[1]);
            let r = b.ins().uextend(I64, c);
            b.ins().return_(&[r]);
        });
        for (x, y) in [
            (1.0, 2.0),
            (2.0, 1.0),
            (1.0, 1.0),
            (f64::NAN, 1.0),
            (1.0, f64::NAN),
        ] {
            assert_eq!(
                (cc, x.to_bits(), y.to_bits(), f(x, y)),
                (cc, x.to_bits(), y.to_bits(), fref(cc, x, y) as i64)
            );
        }
    }
    let iccs = [
        IntCC::Eq,
        IntCC::Ne,
        IntCC::Slt,
        IntCC::Sge,
        IntCC::Sgt,
        IntCC::Sle,
        IntCC::Ult,
        IntCC::Uge,
        IntCC::Ugt,
        IntCC::Ule,
    ];
    let iref = |cc: IntCC, x: i64, y: i64| match cc {
        IntCC::Eq => x == y,
        IntCC::Ne => x != y,
        IntCC::Slt => x < y,
        IntCC::Sge => x >= y,
        IntCC::Sgt => x > y,
        IntCC::Sle => x <= y,
        IntCC::Ult => (x as u64) < (y as u64),
        IntCC::Uge => (x as u64) >= (y as u64),
        IntCC::Ugt => (x as u64) > (y as u64),
        IntCC::Ule => (x as u64) <= (y as u64),
    };
    for cc in iccs {
        // Through select, so both comparison and select are tested.
        let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let c = b.ins().icmp(cc, p[0], p[1]);
            let yes = b.ins().iconst(I64, 1);
            let no = b.ins().iconst(I64, 0);
            let r = b.ins().select(c, yes, no);
            b.ins().return_(&[r]);
        });
        for (x, y) in [(1, 2), (2, 1), (1, 1), (-1, 1), (1, -1)] {
            assert_eq!((cc, x, y, f(x, y)), (cc, x, y, iref(cc, x, y) as i64));
        }
    }
}

#[test]
fn frames_larger_than_a_page() {
    // Windows maps a thread's stack a page at a time, as the page below the
    // lowest one used is touched: a frame of more than a page must be made a
    // page at a time. The far end of each slot is written first, on a fresh
    // thread whose stack has had no deep frames yet. Five pages and less are
    // made unrolled, more in a loop.
    for size in [5000u32, 100_000] {
        let mut m = Module::new();
        let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let ss = b.create_stack_slot(size);
            let base = b.ins().stack_addr(ss, 0);
            b.ins().store(p[0], base, 0);
            b.ins().store(p[1], base, size as i32 - 8);
            let x = b.ins().load(I64, base, 0);
            let y = b.ins().load(I64, base, size as i32 - 8);
            let r = b.ins().bxor(x, y);
            b.ins().return_(&[r]);
        });
        let got = std::thread::spawn(move || f(0x1234, 0x5678_0000))
            .join()
            .unwrap();
        assert_eq!((size, got), (size, 0x5678_1234));
    }
}

#[test]
fn memory_and_stack_slots() {
    // Writes the bytes of x into a stack slot piece by piece, then reads them
    // back in other widths.
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let ss = b.create_stack_slot(16);
        let base = b.ins().stack_addr(ss, 0);
        b.ins().store(p[0], base, 0);
        b.ins().istore8(p[1], base, 8);
        b.ins().istore16(p[1], base, 9);
        let w = b.ins().ireduce(I32, p[1]);
        b.ins().store(w, base, 11);
        let x = b.ins().sload8(I64, base, 8);
        let y = b.ins().uload16(I64, base, 9);
        let z = b.ins().sload32(I64, base, 11);
        let lo = b.ins().uload32(I64, base, 0);
        let hi = b.ins().load(I32, base, 4);
        let hi = b.ins().uextend(I64, hi);
        let sum = [x, y, z, lo, hi]
            .into_iter()
            .reduce(|a, v| b.ins().iadd(a, v))
            .unwrap();
        b.ins().return_(&[sum]);
    });
    let reference = |x: i64, y: i64| {
        (y as i8 as i64)
            + (y as u16 as i64)
            + (y as i32 as i64)
            + (x as u32 as i64)
            + ((x as u64 >> 32) as i64)
    };
    for (x, y) in [(0x1234_5678_9abc_def0, -2), (-1, 0x80), (7, 0x1234_8000)] {
        assert_eq!(f(x, y), reference(x, y));
    }
}

#[test]
fn conversions() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let x32 = b.ins().ireduce(I32, p[0]);
        let fl = b.ins().fcvt_from_sint(F64, x32);
        let half = b.ins().f64const(0.5);
        let fl = b.ins().fmul(fl, half);
        let back = b.ins().fcvt_to_sint(I64, fl);
        let bits = b.ins().bitcast(I64, fl);
        let again = b.ins().bitcast(F64, bits);
        let back32 = b.ins().fcvt_to_sint(I32, again);
        let back32 = b.ins().sextend(I64, back32);
        let r = b.ins().iadd(back, back32);
        b.ins().return_(&[r]);
    });
    let reference = |x: i64| ((x as i32 as f64 * 0.5) as i64) * 2;
    for x in [0, 7, -7, 1 << 33 | 5, i32::MIN as i64] {
        assert_eq!(f(x), reference(x));
    }
}

#[test]
fn redefinition_takes_effect_for_callers() {
    let mut m = Module::new();
    let sig = Signature::new(&[], &[I64]);
    let callee = m.declare_function("callee", sig.clone());
    let constant = |m: &mut Module, k: i64| {
        let mut func = Function::new("callee", sig.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let e = b.create_block();
        b.switch_to_block(e);
        let v = b.ins().iconst(I64, k);
        b.ins().return_(&[v]);
        m.define_function(callee, &func).unwrap();
        m.finalize().unwrap();
    };
    constant(&mut m, 1);
    let caller = jit!(&mut m, fn() -> i64, &[], &[I64], |b, _| {
        let fr = b.import_function(callee, sig.clone());
        let c = b.ins().call(fr, &[]);
        let r = b.inst_results(c)[0];
        b.ins().return_(&[r]);
    });
    assert_eq!(caller(), 1);
    constant(&mut m, 2);
    assert_eq!(caller(), 2);
}

#[test]
fn rotr_takes_no_narrow_ints() {
    let mut m = Module::new();
    let (id, func) = build(&mut m, "narrow", &[I8, I8], &[I8], |b, p| {
        let r = b.ins().rotr(p[0], p[1]);
        b.ins().return_(&[r]);
    });
    let err = m.define_function(id, &func).unwrap_err().to_string();
    assert!(err.contains("Rotr takes i32 or i64, not i8"), "{err}");
}

#[test]
fn verifier_finds_problems() {
    let mut m = Module::new();
    let (id, func) = build(&mut m, "bad", &[I64], &[I64], |b, p| {
        let other = b.create_block();
        let x = b.ins().f64const(1.0);
        let y = b.ins().iadd(p[0], x); // i64 + f64
        b.ins().jump(other, &[y]); // other has no parameters
        b.switch_to_block(other);
        let z = b.ins().fcmp(FloatCC::Eq, x, x);
        b.ins().return_(&[z]); // i8, not i64
    });
    let err = m.define_function(id, &func).unwrap_err().to_string();
    assert!(err.contains("inst1: v1 is f64, expected i64"), "{err}");
    assert!(err.contains("block1 takes [], given [I64]"), "{err}");
    assert!(err.contains("return takes [I64], given [I8]"), "{err}");

    // A use not dominated by its definition.
    let (id, func) = build(&mut m, "undominated", &[I64], &[I64], |b, p| {
        let left = b.create_block();
        let right = b.create_block();
        b.ins().brif(p[0], left, &[], right, &[]);
        b.switch_to_block(left);
        let x = b.ins().iconst(I64, 1);
        b.ins().return_(&[x]);
        b.switch_to_block(right);
        b.ins().return_(&[x]);
    });
    let err = m.define_function(id, &func).unwrap_err().to_string();
    assert!(
        err.contains("v1 is used where its definition does not dominate"),
        "{err}"
    );
}

/// A `notrap` load whose result nothing uses makes no code: here one from an
/// address with nothing there, which would fault if it ran, and another kept
/// only in a variable nothing reads. One that is used reads as any load does.
#[test]
#[cfg(target_arch = "x86_64")]
fn an_unused_notrap_load_makes_no_code() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let nowhere = b.ins().iconst(I64, 8);
        b.ins().load_notrap(I64, nowhere, 0);
        let unread = b.declare_var(I64);
        let x = b.ins().load_notrap(I64, nowhere, 16);
        b.def_var(unread, x);
        let got = b.ins().load_notrap(I64, p[0], 8);
        b.ins().return_(&[got]);
    });
    let words = [3_i64, 41];
    assert_eq!(f(words.as_ptr() as i64), 41);
}

/// Entries besides the first (`add_entry`): each has its own parameters and
/// prologue, and shares the pinned one. Here the first entry and two others
/// meet in one block, which reads a variable (zeroed by each prologue) and
/// the pinned pointer.
#[test]
fn entries_besides_the_first() {
    let mut m = Module::new();
    let sig = Signature::new(&[I64, I64], &[I64]);
    let id = m.declare_function("f", sig.clone());
    let mut func = Function::new("f", sig);
    let mut b = FunctionBuilder::new(&mut func);
    let (first, body) = (b.create_block(), b.create_block());
    b.append_block_params_for_function_params(first);
    b.pin_param(0);
    let v = b.append_block_param(body, I64);
    let w = b.append_block_param(body, F64);
    let var = b.declare_var(I64);
    // f(ctx, a): body(2a, 1.5)
    b.switch_to_block(first);
    let a = b.block_params(first)[1];
    let a2 = b.ins().iadd(a, a);
    let half = b.ins().f64const(1.5);
    b.ins().jump(body, &[a2, half]);
    // g(ctx, a, z, c): body(a + c, z), laid out before the body.
    let g = b.create_entry_block(Signature::new(&[I64, I64, F64, I64], &[I64]));
    b.switch_to_block(g);
    let [a, z, c] = b.block_params(g).to_vec()[..] else {
        unreachable!()
    };
    let sum = b.ins().iadd(a, c);
    b.ins().jump(body, &[sum, z]);
    // body: ctx[0] + v + trunc(w) + var, and var set to 100.
    b.switch_to_block(body);
    let ctx = b.func.pinned_values()[0].unwrap();
    let k = b.ins().load(I64, ctx, 0);
    let t = b.ins().fcvt_to_sint(I64, w);
    let r = b.ins().iadd(k, v);
    let r = b.ins().iadd(r, t);
    let old = b.use_var(var);
    let r = b.ins().iadd(r, old);
    let hundred = b.ins().iconst(I64, 100);
    b.def_var(var, hundred);
    b.ins().return_(&[r]);
    // h(ctx): body(7, 2.0), laid out last.
    let h = b.create_entry_block(Signature::new(&[I64], &[I64]));
    b.switch_to_block(h);
    let seven = b.ins().iconst(I64, 7);
    let two = b.ins().f64const(2.0);
    b.ins().jump(body, &[seven, two]);
    b.finalize();
    assert!(
        func.to_string()
            .contains("    entry block2 = (i64, i64, f64, i64) -> (i64)\n")
    );
    let entries = m.define_function(id, &func).unwrap().entries().to_vec();
    m.finalize().unwrap();
    let code = m.get_function(id).unwrap();
    // SAFETY: each entry has the signature it is called with.
    let (f, g, h) = unsafe {
        (
            std::mem::transmute::<
                *const u8,
                thinjit::system_v!(extern "C" fn(*const i64, i64) -> i64),
            >(code),
            std::mem::transmute::<
                *const u8,
                thinjit::system_v!(extern "C" fn(*const i64, i64, f64, i64) -> i64),
            >(code.add(entries[0] as usize)),
            std::mem::transmute::<*const u8, thinjit::system_v!(extern "C" fn(*const i64) -> i64)>(
                code.add(entries[1] as usize),
            ),
        )
    };
    let ctx = [1000_i64];
    assert_eq!(
        (f(&ctx[0], 5), g(&ctx[0], 5, 3.75, 20), h(&ctx[0])),
        (1011, 1028, 1009)
    );
}

/// A link stands for an entry added to a function, or for its start; a
/// function's entries are those of its last finalized definition. Near calls
/// and calls through a cell.
#[test]
fn links_to_entries() {
    let sig = Signature::new(&[I64, I64], &[I64]).with_call_conv(CallConv::Pinned);
    // f(c, x) = x + k, and an entry for each of `more`: x + it.
    let define = |m: &mut Module, id: FuncId, k: i64, more: &[i64]| {
        let mut func = Function::new("f", sig.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let (first, body) = (b.create_block(), b.create_block());
        b.append_block_params_for_function_params(first);
        let n = b.append_block_param(body, I64);
        b.switch_to_block(first);
        let start = b.ins().iconst(I64, k);
        b.ins().jump(body, &[start]);
        for &k in more {
            let e = b.create_entry_block(sig.clone());
            b.switch_to_block(e);
            let v = b.ins().iconst(I64, k);
            b.ins().jump(body, &[v]);
        }
        b.switch_to_block(body);
        let x = b.func.pinned_values()[1].unwrap();
        let r = b.ins().iadd(x, n);
        b.ins().return_(&[r]);
        b.finalize();
        m.define_function(id, &func).unwrap();
    };
    // Of another module: declared in none here.
    let mut bigger = Module::new();
    let ids = (0..9).map(|_| bigger.declare_function("g", sig.clone()));
    let unknown = ids.last().unwrap();
    for mut m in [Module::with_code_near(triple as *const u8), Module::new()] {
        let f = m.declare_function("f", sig.clone());
        let (link, other) = (
            m.declare_link("link", sig.clone()),
            m.declare_link("other", Signature::new(&[I64], &[I64])),
        );
        // What the link gives for (0, x), or -1 where it is not set.
        let (caller, func) = build(&mut m, "caller", &[I64], &[I64], |b, p| {
            let link = b.import_function(link, sig.clone());
            let (yes, no) = (b.create_block(), b.create_block());
            let set = b.ins().is_linked(link);
            b.ins().brif(set, yes, &[], no, &[]);
            b.switch_to_block(yes);
            let zero = b.ins().iconst(I64, 0);
            let c = b.ins().call(link, &[zero, p[0]]);
            let r = b.inst_results(c)[0];
            b.ins().return_(&[r]);
            b.switch_to_block(no);
            let none = b.ins().iconst(I64, -1);
            b.ins().return_(&[none]);
        });
        m.define_function(caller, &func).unwrap();
        define(&mut m, f, 100, &[200, 300]);
        // Not finalized yet.
        assert!(m.set_link_to_entry(link, f, 0).is_err());
        m.finalize().unwrap();
        let code = m.get_function(caller).unwrap();
        // SAFETY: `caller`, with its signature; `m` is dropped after the calls.
        let call: thinjit::system_v!(extern "C" fn(i64) -> i64) =
            unsafe { std::mem::transmute(code) };
        let mut got = vec![call(1)];
        for entry in [Some(0), None, Some(1), Some(0)] {
            match entry {
                Some(n) => m.set_link_to_entry(link, f, n).unwrap(),
                None => m.set_link(link, Some(f)).unwrap(),
            }
            got.push(call(1));
        }
        // Refused, the link left as it is: no such entry or function, another
        // signature, what is no link.
        let refused = [
            m.set_link_to_entry(link, f, 2),
            m.set_link_to_entry(link, caller, 0),
            m.set_link_to_entry(link, unknown, 0),
            m.set_link_to_entry(other, f, 0),
            m.set_link_to_entry(f, f, 0),
        ];
        got.push(refused.iter().filter(|r| r.is_err()).count() as i64);
        got.push(call(1));
        // Defined again: the link goes on to the old code until it is set.
        define(&mut m, f, 1000, &[2000]);
        m.finalize().unwrap();
        got.push(call(1));
        assert!(m.set_link_to_entry(link, f, 1).is_err());
        m.set_link_to_entry(link, f, 0).unwrap();
        got.push(call(1));
        m.set_link(link, None).unwrap();
        got.push(call(1));
        assert_eq!(got, [-1, 201, 101, 301, 201, 5, 201, 201, 2001, -1]);
    }
}

/// Entries the verifier refuses, and branches to one.
#[test]
fn verifier_checks_entries() {
    let mut m = Module::new();
    let (id, mut func) = build(&mut m, "bad_entries", &[I64, I64], &[I64], |b, p| {
        b.pin_param(0);
        // Takes the pinned parameter as its own as well.
        let e = b.create_block();
        b.append_block_param(e, I64);
        b.append_block_param(e, I64);
        b.func.add_entry(e, Signature::new(&[I64, I64], &[I64]));
        // Returns something else.
        let r = b.create_entry_block(Signature::new(&[I64], &[F64]));
        // Takes no integer where the pinned one goes.
        let f = b.create_entry_block(Signature::new(&[F64], &[I64]));
        b.ins().jump(r, &[]);
        for blk in [e, r, f] {
            b.switch_to_block(blk);
            b.ins().return_(&[p[1]]);
        }
    });
    // No code.
    let none = func.create_block();
    func.add_entry(none, Signature::new(&[I64], &[I64]));
    // Twice.
    let first = func.layout()[0];
    func.add_entry(first, Signature::new(&[I64, I64], &[I64]));
    let err = m.define_function(id, &func).unwrap_err().to_string();
    let parts = [
        "entry block1 takes [I64, I64], but its signature less the pinned parameter is [I64]",
        "entry block2 must return what the function does, in its calling convention",
        "entry block3 must take the pinned parameter, an integer, where the function does",
        "entry block4 has no code",
        "entry block0 is an entry already",
        "branch to an entry block",
    ];
    assert_eq!(
        parts.map(|part| (part, err.contains(part))),
        parts.map(|part| (part, true)),
        "{err}"
    );
}

/// Atomic load/store with constant offsets (exercising RCPC/RCPC2 `ldapur`/`stlur`
/// folding in `-256..=255` as well as out-of-range offsets on AArch64).
#[test]
fn atomic_load_store_with_offsets() {
    let mut m = Module::new();
    let (id, func) = build(&mut m, "atomic_off", &[I64], &[I64], |b, p| {
        let base = p[0];
        let v1 = b.ins().iconst(I64, 0x1122_3344_5566_7788);
        let v2 = b.ins().iconst(I64, 0x0102_0304_0506_0708);
        let v3 = b.ins().iconst(I64, 42);
        // Offset 0, positive in-range (+16), negative in-range (-16), out-of-range (+320)
        let a0 = b.ins().iadd_imm(base, 0);
        let a1 = b.ins().iadd_imm(base, 16);
        let a2 = b.ins().iadd_imm(base, -16);
        let a3 = b.ins().iadd_imm(base, 320);
        b.ins().atomic_store(v1, a0);
        b.ins().atomic_store(v2, a1);
        b.ins().atomic_store(v3, a2);
        b.ins().atomic_store(v3, a3);
        let r0 = b.ins().iadd_imm(base, 0);
        let r1 = b.ins().iadd_imm(base, 16);
        let r2 = b.ins().iadd_imm(base, -16);
        let r3 = b.ins().iadd_imm(base, 320);
        let l0 = b.ins().atomic_load(I64, r0);
        let l1 = b.ins().atomic_load(I64, r1);
        let l2 = b.ins().atomic_load(I64, r2);
        let l3 = b.ins().atomic_load(I64, r3);
        let s = b.ins().iadd(l0, l1);
        let s = b.ins().iadd(s, l2);
        let s = b.ins().iadd(s, l3);
        b.ins().return_(&[s]);
    });
    m.define_function(id, &func).unwrap();
    m.finalize().unwrap();
    let f: thinjit::system_v!(extern "C" fn(*mut i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    let mut buf = [0i64; 64];
    let got = f(unsafe { buf.as_mut_ptr().add(4) });
    assert_eq!(
        got,
        0x1122_3344_5566_7788i64 + 0x0102_0304_0506_0708 + 42 + 42
    );
}

#[test]
fn printing() {
    let mut m = Module::new();
    let (_, func) = build(&mut m, "show", &[I64, F64], &[I64], |b, p| {
        let next = b.create_block();
        let v = b.append_block_param(next, I64);
        let c = b.ins().iconst(I64, 3);
        let s = b.ins().iadd(p[0], c);
        let l = b.ins().sload8(I64, s, -4);
        let w = b.ins().load_notrap(I64, s, 8);
        let l = b.ins().iadd(l, w);
        b.ins().jump(next, &[l]);
        b.switch_to_block(next);
        b.ins().return_(&[v]);
    });
    assert_eq!(
        func.to_string(),
        "function %show(i64, f64) -> i64 {\n\
         block0(v0: i64, v1: f64):\n    v3 = iconst.i64 3\n    v4 = iadd v0, v3\n    v5 = sload8.i64 v4 - 4\n    v6 = load.i64 notrap v4 + 8\n    v7 = iadd v5, v6\n    jump block1(v7)\n\
         block1(v2: i64):\n    return v2\n}\n"
    );
}

#[test]
fn jump_tables() {
    // index 0..4 → 10 * (i + 1) through blocks with and without arguments;
    // anything else → the default, with an argument.
    for index_type in [I8, I32, I64] {
        let mut m = Module::new();
        let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
            let plain = b.create_block();
            let with_arg = b.create_block();
            let arg = b.append_block_param(with_arg, I64);
            let default = b.create_block();
            let darg = b.append_block_param(default, I64);
            let (ten, thirty, forty) = (
                b.ins().iconst(I64, 10),
                b.ins().iconst(I64, 30),
                b.ins().iconst(I64, 40),
            );
            let twenty = b.ins().iconst(I64, 20);
            let minus = b.ins().iconst(I64, -1);
            let jt = b.create_jump_table(
                (default, &[minus]),
                &[
                    (plain, &[]),
                    (with_arg, &[twenty]),
                    (with_arg, &[thirty]),
                    (with_arg, &[forty]),
                ],
            );
            let index = if index_type == I64 {
                p[0]
            } else {
                b.ins().ireduce(index_type, p[0])
            };
            b.ins().br_table(index, jt);
            b.switch_to_block(plain);
            b.ins().return_(&[ten]);
            b.switch_to_block(with_arg);
            b.ins().return_(&[arg]);
            b.switch_to_block(default);
            b.ins().return_(&[darg]);
        });
        let bits = index_type.bits();
        for x in [
            0i64,
            1,
            2,
            3,
            4,
            5,
            -1,
            256,
            1 << 32,
            (1 << 32) + 2,
            i64::MIN,
        ] {
            // The index is unsigned, of the index type's width.
            let i = if bits == 64 {
                x as u64
            } else {
                (x as u64) & ((1u64 << bits) - 1)
            };
            let want = if i < 4 { 10 * (i as i64 + 1) } else { -1 };
            assert_eq!((index_type, x, f(x)), (index_type, x, want));
        }
    }
}

/// Jump tables of 0 to 5 targets, which may be compares and branches, with
/// the default, the last target or the first laid out after the branch.
#[test]
fn small_jump_tables_go_where_the_index_says() {
    for n in 0..=5 {
        for next in ["default", "last", "first"] {
            let mut m = Module::new();
            let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
                let default = b.create_block();
                let cases: Vec<_> = (0..n).map(|_| b.create_block()).collect();
                let targets: Vec<(thinjit::Block, &[Value])> =
                    cases.iter().map(|&c| (c, &[][..])).collect();
                let jt = b.create_jump_table((default, &[]), &targets);
                let index = b.ins().ireduce(I32, p[0]);
                b.ins().br_table(index, jt);
                let mut order: Vec<(thinjit::Block, i64)> = cases
                    .iter()
                    .enumerate()
                    .map(|(k, &c)| (c, 100 + k as i64))
                    .collect();
                match next {
                    "default" => order.insert(0, (default, -1)),
                    "last" => {
                        order.reverse();
                        order.push((default, -1));
                    }
                    _ => order.push((default, -1)),
                }
                for (c, v) in order {
                    b.switch_to_block(c);
                    let v = b.ins().iconst(I64, v);
                    b.ins().return_(&[v]);
                }
            });
            for x in [0i64, 1, 2, 3, 4, 5, 6, -1, 1 << 32, (1 << 32) + 2] {
                let i = x as u32 as i64;
                let want = if i < n { 100 + i } else { -1 };
                assert_eq!((n, next, x, f(x)), (n, next, x, want));
            }
        }
    }
}

#[test]
fn a_big_jump_table_in_a_loop() {
    // Sums 0..n of (i % 100) * 3 by dispatching on i % 100 to 100 blocks.
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let head = b.create_block();
        let i = b.append_block_param(head, I64);
        let acc = b.append_block_param(head, I64);
        let next = b.create_block();
        let add = b.append_block_param(next, I64);
        let exit = b.create_block();
        let zero = b.ins().iconst(I64, 0);
        b.ins().jump(head, &[zero, zero]);
        b.switch_to_block(head);
        let more = b.ins().icmp(IntCC::Slt, i, p[0]);
        let dispatch = b.create_block();
        b.ins().brif(more, dispatch, &[], exit, &[]);
        b.switch_to_block(dispatch);
        let hundred = b.ins().iconst(I64, 100);
        let r = b.ins().urem(i, hundred);
        let cases: Vec<_> = (0..100).map(|_| b.create_block()).collect();
        let targets: Vec<(thinjit::Block, &[Value])> =
            cases.iter().map(|&c| (c, &[][..])).collect();
        let jt = b.create_jump_table((exit, &[]), &targets);
        b.ins().br_table(r, jt);
        for (k, &c) in cases.iter().enumerate() {
            b.switch_to_block(c);
            let v = b.ins().iconst(I64, 3 * k as i64);
            b.ins().jump(next, &[v]);
        }
        b.switch_to_block(next);
        let acc2 = b.ins().iadd(acc, add);
        let i2 = b.ins().iadd_imm(i, 1);
        b.ins().jump(head, &[i2, acc2]);
        b.switch_to_block(exit);
        b.ins().return_(&[acc]);
    });
    let want = |n: i64| (0..n).map(|i| (i % 100) * 3).sum::<i64>();
    for n in [0, 1, 99, 100, 1234] {
        assert_eq!((n, f(n)), (n, want(n)));
    }
}

#[test]
fn frame_and_stack_pointers() {
    // `inner` gives the frame pointer saved in its frame (its caller's);
    // `outer` checks that it is its own, and that its stack pointer is below
    // its frame pointer and aligned.
    let mut m = Module::new();
    let (inner, func) = build(&mut m, "inner", &[], &[I64], |b, _| {
        let fp = b.ins().get_frame_pointer();
        let saved = b.ins().load(I64, fp, 0);
        b.ins().return_(&[saved]);
    });
    m.define_function(inner, &func).unwrap();
    let f = jit!(&mut m, fn() -> i64, &[], &[I64], |b, _| {
        let callee = b.import_function(inner, Signature::new(&[], &[I64]));
        let c = b.ins().call(callee, &[]);
        let saved = b.inst_results(c)[0];
        let fp = b.ins().get_frame_pointer();
        let sp = b.ins().get_stack_pointer();
        let same = b.ins().icmp(IntCC::Eq, saved, fp);
        let below = b.ins().icmp(IntCC::Ule, sp, fp);
        let fifteen = b.ins().iconst(I64, 15);
        let low = b.ins().band(sp, fifteen);
        let zero = b.ins().iconst(I64, 0);
        let aligned = b.ins().icmp(IntCC::Eq, low, zero);
        let ok = b.ins().band(same, below);
        let ok = b.ins().band(ok, aligned);
        let ok = b.ins().uextend(I64, ok);
        b.ins().return_(&[ok]);
    });
    assert_eq!(f(), 1);
}

#[test]
fn a_value_live_in_a_block_laid_out_before_its_own() {
    // Laid out: entry, uses, defines, end; run: entry, defines, uses, end. `v`
    // is live in `uses`, before its definition in layout order, across a call
    // to a function that keeps values in registers.
    let mut m = Module::new();
    let (g, func) = build(&mut m, "g", &[I64], &[I64], |b, p| {
        let ws: Vec<Value> = (1..=8).map(|k| b.ins().imul_imm(p[0], k)).collect();
        let s = ws[1..].iter().fold(ws[0], |s, &w| b.ins().bxor(s, w));
        b.ins().return_(&[s]);
    });
    m.define_function(g, &func).unwrap();
    let f = compile(&mut m, &[I64], &[I64], |b, p| {
        let callee = b.import_function(g, Signature::new(&[I64], &[I64]));
        let (uses, defines, end) = (b.create_block(), b.create_block(), b.create_block());
        b.ins().jump(defines, &[]);
        b.switch_to_block(uses);
        b.switch_to_block(defines);
        let v = b.ins().iadd_imm(p[0], 1);
        b.ins().jump(uses, &[]);
        b.switch_to_block(uses);
        let c = b.ins().call(callee, &[p[0]]);
        let c = b.inst_results(c)[0];
        b.ins().jump(end, &[]);
        b.switch_to_block(end);
        let r = b.ins().iadd(v, c);
        b.ins().return_(&[r]);
    });
    // SAFETY: built with one i64 in and one out.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) = unsafe { std::mem::transmute(f) };
    for x in [0i64, 5, -7, 1 << 40] {
        let g = (1..=8).fold(0, |s, k| s ^ x.wrapping_mul(k));
        let want = (x + 1).wrapping_add(g);
        assert_eq!((x, f(x)), (x, want));
    }
}

/// Defines `g(x)`, the xor of `x * k` for k in 1..=8, which keeps its eight
/// products in registers at once and so overwrites the caller's temporaries.
fn define_clobberer(m: &mut Module) -> FuncId {
    let (g, func) = build(m, "g", &[I64], &[I64], |b, p| {
        let ws: Vec<Value> = (1..=8).map(|k| b.ins().imul_imm(p[0], k)).collect();
        let s = ws[1..].iter().fold(ws[0], |s, &w| b.ins().bxor(s, w));
        b.ins().return_(&[s]);
    });
    m.define_function(g, &func).unwrap();
    g
}

fn clobberer_model(x: i64) -> i64 {
    (1..=8).fold(0, |s, k| s ^ x.wrapping_mul(k))
}

thinjit::system_v! {
    extern "C" fn weigh6(a: i64, b: i64, c: i64, d: i64, e: i64, f: i64) -> i64 {
        [a, b, c, d, e, f]
            .iter()
            .enumerate()
            .fold(0i64, |s, (k, &x)| {
                s.wrapping_add(x.wrapping_mul(k as i64 + 1))
            })
    }
}

#[test]
fn a_callee_made_where_argument_registers_are_free() {
    // Seven products hold the temporary registers when the callee's address
    // is made, so it may get an argument register: it must be out of the way
    // before the arguments are set up.
    let mut m = Module::new();
    let sig = Signature::new(&[I64; 6], &[I64]);
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let sr = b.import_signature(sig.clone());
        let ws: Vec<Value> = (1..=7).map(|k| b.ins().imul_imm(p[0], k)).collect();
        let callee = b.ins().bnot(p[1]);
        let mut args: Vec<Value> = ws[..4].iter().map(|&w| b.ins().iadd_imm(w, 1)).collect();
        let s = b.ins().iadd(ws[4], ws[5]);
        args.push(b.ins().iadd(s, ws[6]));
        args.push(p[0]);
        let r = b.ins().call_indirect(sr, callee, &args);
        let r = b.inst_results(r)[0];
        b.ins().return_(&[r]);
    });
    let not_addr = !(weigh6 as *const () as usize as i64);
    for x in [0i64, 3, -5, 1 << 33] {
        let a: Vec<i64> = (1..=4).map(|k| x.wrapping_mul(k).wrapping_add(1)).collect();
        let e = x.wrapping_mul(5 + 6 + 7);
        let want = weigh6(a[0], a[1], a[2], a[3], e, x);
        assert_eq!((x, f(x, not_addr)), (x, want));
    }
}

#[test]
fn a_loop_head_parameter_read_in_an_inner_loop_with_a_call() {
    // `p`, a parameter of the outer loop's head, is read in the inner loop
    // before a call: the next inner iteration reads it again, after the call.
    let mut m = Module::new();
    let g = define_clobberer(&mut m);
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let callee = b.import_function(g, Signature::new(&[I64], &[I64]));
        let (head, inner, exit) = (b.create_block(), b.create_block(), b.create_block());
        let hp = b.append_block_param(head, I64);
        let hacc = b.append_block_param(head, I64);
        let i = b.append_block_param(inner, I64);
        let acc = b.append_block_param(inner, I64);
        let r = b.append_block_param(exit, I64);
        let n = p[0];
        let zero = b.ins().iconst(I64, 0);
        b.ins().jump(head, &[zero, zero]);
        b.switch_to_block(head);
        let more = b.ins().icmp(IntCC::Slt, hp, n);
        b.ins().brif(more, inner, &[zero, hacc], exit, &[hacc]);
        b.switch_to_block(inner);
        let u = b.ins().imul_imm(hp, 7);
        let u = b.ins().iadd(acc, u);
        let c = b.ins().call(callee, &[i]);
        let c = b.inst_results(c)[0];
        let acc = b.ins().iadd(u, c);
        let i2 = b.ins().iadd_imm(i, 1);
        let three = b.ins().iconst(I64, 3);
        let again = b.ins().icmp(IntCC::Slt, i2, three);
        let p2 = b.ins().iadd_imm(hp, 1);
        b.ins().brif(again, inner, &[i2, acc], head, &[p2, acc]);
        b.switch_to_block(exit);
        b.ins().return_(&[r]);
    });
    for n in [0i64, 1, 4] {
        let mut acc = 0i64;
        for p in 0..n {
            for i in 0..3 {
                acc = acc.wrapping_add(p * 7).wrapping_add(clobberer_model(i));
            }
        }
        assert_eq!((n, f(n)), (n, acc));
    }
}

#[test]
fn a_loop_head_parameter_read_before_its_block_in_layout() {
    // Laid out: entry, back, head, work, exit; run: entry, head, work, back,
    // head, ... `back` reads `head`'s parameter after `work`'s call, but is
    // laid out before both, so the layout is not in dominance order.
    let mut m = Module::new();
    let g = define_clobberer(&mut m);
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let callee = b.import_function(g, Signature::new(&[I64], &[I64]));
        let (back, head, work, exit) = (
            b.create_block(),
            b.create_block(),
            b.create_block(),
            b.create_block(),
        );
        let bc = b.append_block_param(back, I64);
        let hp = b.append_block_param(head, I64);
        let hacc = b.append_block_param(head, I64);
        let r = b.append_block_param(exit, I64);
        let n = p[0];
        let zero = b.ins().iconst(I64, 0);
        b.ins().jump(head, &[zero, zero]);
        b.switch_to_block(back);
        b.switch_to_block(head);
        let more = b.ins().icmp(IntCC::Slt, hp, n);
        b.ins().brif(more, work, &[], exit, &[hacc]);
        b.switch_to_block(work);
        let c = b.ins().call(callee, &[hacc]);
        let c = b.inst_results(c)[0];
        b.ins().jump(back, &[c]);
        b.switch_to_block(back);
        let u = b.ins().imul_imm(hp, 5);
        let acc = b.ins().iadd(bc, u);
        let p2 = b.ins().iadd_imm(hp, 1);
        b.ins().jump(head, &[p2, acc]);
        b.switch_to_block(exit);
        b.ins().return_(&[r]);
    });
    for n in [0i64, 1, 5] {
        let mut acc = 0i64;
        for p in 0..n {
            acc = clobberer_model(acc).wrapping_add(p * 5);
        }
        assert_eq!((n, f(n)), (n, acc));
    }
}

mod unwinding {
    //! A minimal unwinder, as a runtime would write one: walk the frames, by
    //! their sizes, from the raising frame to a call site with a landing pad, then
    //! resume there.

    use super::*;
    use std::cell::Cell;

    thread_local! {
        static MODULE: Cell<*const Module> = const { Cell::new(std::ptr::null()) };
        static RAISED: Cell<i64> = const { Cell::new(0) };
    }

    thinjit::system_v! {
        /// Raises `value` from the frame of a `SystemV` function, whose frame
        /// pointer is `fp`.
        extern "C" fn raise(fp: usize, value: i64) -> i64 {
            raise_from(fp + 8, value)
        }
    }

    thinjit::system_v! {
        /// As `raise`, from an internal function's.
        extern "C" fn raise_internal(fp: usize, value: i64) -> i64 {
            raise_from(fp + RETURN_ADDRESS_AT as usize, value)
        }
    }

    /// Raises `value` from the compiled frame whose return address is at `at`.
    fn raise_from(mut at: usize, value: i64) -> i64 {
        RAISED.with(|r| r.set(value));
        let module = unsafe { &*MODULE.with(|m| m.get()) };
        loop {
            // SAFETY: where a live compiled frame keeps its return address.
            let ret = unsafe { *(at as *const usize) };
            let caller = module.frame_at(ret).expect("called by compiled code");
            at += caller.size as usize;
            if let Some(pad) = module.landing_pad(ret) {
                // SAFETY: the pad belongs to the frame of the caller, which is
                // live, with that frame pointer.
                unsafe { resume(at - caller.return_at as usize, pad) }
            }
        }
    }

    /// Jumps to `pc` with `rbp` set to `fp`; the pad sets `rsp` itself. Every
    /// other register is clobbered at a pad: the callee-saved ones are here,
    /// as frames abandoned on the way might have left them, and `r10` and
    /// `r11`, which code may keep values in.
    #[cfg(target_arch = "x86_64")]
    unsafe fn resume(fp: usize, pc: usize) -> ! {
        unsafe {
            std::arch::asm!(
                "mov rbx, -1",
                "mov r12, -2",
                "mov r13, -3",
                "mov r14, -4",
                "mov r15, -5",
                "mov r10, -6",
                "mov r11, -7",
                "mov rbp, rdi",
                "mov rsp, rdi",
                "jmp rsi",
                in("rdi") fp,
                in("rsi") pc,
                options(noreturn)
            )
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn resume(fp: usize, pc: usize) -> ! {
        // SAFETY: `pc` is a landing pad of the live frame `fp`; every other
        // register is clobbered as the pad expects.
        unsafe {
            std::arch::asm!(
                "mov x19, #-1",
                "mov x20, #-2",
                "mov x21, #-3",
                "mov x22, #-4",
                "mov x23, #-5",
                "mov x24, #-6",
                "mov x25, #-7",
                "mov x26, #-8",
                "mov x27, #-9",
                "mov x28, #-10",
                "mov x9, #-11",
                "mov x10, #-12",
                "mov x29, x0",
                "mov sp, x0",
                "br x1",
                in("x0") fp,
                in("x1") pc,
                options(noreturn)
            )
        }
    }

    thinjit::system_v! {
        extern "C" fn last_raised() -> i64 {
            RAISED.with(|r| r.get())
        }
    }

    #[test]
    fn try_call_lands_at_its_pad() {
        let mut m = Module::new();
        let sig1 = Signature::new(&[I64], &[I64]);
        let raise_id = m.declare_extern(
            "raise",
            Signature::new(&[I64, I64], &[I64]),
            raise as *const u8,
        );
        let last_id = m.declare_extern(
            "last_raised",
            Signature::new(&[], &[I64]),
            last_raised as *const u8,
        );

        // thrower(x): raises 7 * x if x < 0, else gives 2 * x.
        let (thrower, func) = build(&mut m, "thrower", &[I64], &[I64], |b, p| {
            let r = b.import_function(raise_id, Signature::new(&[I64, I64], &[I64]));
            let bad = b.create_block();
            let good = b.create_block();
            let zero = b.ins().iconst(I64, 0);
            let neg = b.ins().icmp(IntCC::Slt, p[0], zero);
            b.ins().brif(neg, bad, &[], good, &[]);
            b.switch_to_block(bad);
            let fp = b.ins().get_frame_pointer();
            let seven = b.ins().iconst(I64, 7);
            let v = b.ins().imul(p[0], seven);
            b.ins().call(r, &[fp, v]);
            b.ins().trap();
            b.switch_to_block(good);
            let two = b.ins().iadd(p[0], p[0]);
            b.ins().return_(&[two]);
        });
        m.define_function(thrower, &func).unwrap();

        // middle(x) = thrower(x) + 1, with a plain call: unwound through.
        let (middle, func) = build(&mut m, "middle", &[I64], &[I64], |b, p| {
            let t = b.import_function(thrower, Signature::new(&[I64], &[I64]));
            let c = b.ins().call(t, &[p[0]]);
            let r = b.inst_results(c)[0];
            let r = b.ins().iadd_imm(r, 1);
            b.ins().return_(&[r]);
        });
        m.define_function(middle, &func).unwrap();

        // The indirect call needs middle's address, known after finalizing it.
        m.finalize().unwrap();
        MIDDLE.with(|c| c.set(m.get_function(middle).unwrap() as usize));
        let (catcher, func) = build_catcher(&mut m, middle, last_id, &sig1);
        m.define_function(catcher, &func)
            .unwrap_or_else(|e| panic!("{e}\n{func}"));
        m.finalize().unwrap();
        MODULE.with(|c| c.set(&m));
        let f: thinjit::system_v!(extern "C" fn(i64, i64) -> i64) =
            unsafe { std::mem::transmute(m.get_function(catcher).unwrap()) };
        // The callee-saved registers come back as they were, raised or not.
        for (x, indirect) in [(5, 0), (-3, 0), (-3, 1)] {
            // SAFETY: `f` is the catcher, a function of two integers; `rbx` is
            // saved around the call by hand, since Rust reserves it.
            let (got, kept) = unsafe { call_keeping(f as usize, x, indirect) };
            assert_eq!((x, indirect, kept), (x, indirect, 0));
            assert_eq!(got, f(x, indirect));
        }
        for indirect in [0, 1] {
            assert_eq!(f(5, indirect), 11); // 2 * 5 + 1, + 0
            // Raised: (x + 100) * 1000 + 7x, and the flag for k surviving.
            assert_eq!(f(-3, indirect), 97 * 1000 - 21 + (1 << 40));
            // Many times over: the stack must not grow or break.
            for x in 1..2000 {
                assert_eq!(f(-x, indirect), (100 - x) * 1000 - 7 * x + (1 << 40));
            }
        }
        MODULE.with(|c| c.set(std::ptr::null()));
    }

    thread_local! {
        static MIDDLE: Cell<usize> = const { Cell::new(0) };
    }

    /// With `CallConv::Pinned`, a context and a pointer into an array used as a
    /// stack, which each call moves on by a constant: both are the function's
    /// own after the call, and at its landing pad.
    #[test]
    fn pinned_parameters_survive_calls_and_unwinding() {
        let mut m = Module::new();
        let raise_id = m.declare_extern(
            "raise",
            Signature::new(&[I64, I64], &[I64]),
            raise_internal as *const u8,
        );
        // down(ctx, at): counts itself in ctx[0]; at[0] is its argument, 0 to
        // end and raise if ctx[1], else it calls itself with one less, from
        // at[2], and gives what that gives, or 1000 if it raised at 1, plus
        // at[0].
        let sig = Signature::new(&[I64, I64], &[I64]).with_call_conv(CallConv::Pinned);
        let down = m.declare_function("down", sig.clone());
        let mut f = Function::new("down", sig.clone());
        let mut b = FunctionBuilder::new(&mut f);
        let [entry, end, bad, good, more, ok, pad] = [(); 7].map(|()| b.create_block());
        b.append_block_params_for_function_params(entry);
        let got = b.append_block_param(ok, I64);
        b.switch_to_block(entry);
        let p = b.block_params(entry).to_vec();
        let n = b.ins().load(I64, p[0], 0);
        let n = b.ins().iadd_imm(n, 1);
        b.ins().store(n, p[0], 0);
        let x = b.ins().load(I64, p[1], 0);
        b.ins().brif(x, more, &[], end, &[]);
        b.switch_to_block(end);
        let raises = b.ins().load(I64, p[0], 8);
        b.ins().brif(raises, bad, &[], good, &[]);
        b.switch_to_block(bad);
        let r = b.import_function(raise_id, Signature::new(&[I64, I64], &[I64]));
        let fp = b.ins().get_frame_pointer();
        b.ins().call(r, &[fp, raises]);
        b.ins().trap();
        b.switch_to_block(good);
        b.ins().return_(&[x]);
        b.switch_to_block(more);
        let less = b.ins().iadd_imm(x, -1);
        b.ins().store(less, p[1], 16);
        let next = b.ins().iadd_imm(p[1], 16);
        let callee = b.import_function(down, sig.clone());
        b.ins().try_call(callee, &[p[0], next], ok, &[], pad, &[]);
        b.switch_to_block(ok);
        let x = b.ins().load(I64, p[1], 0);
        let sum = b.ins().iadd(got, x);
        b.ins().return_(&[sum]);
        b.switch_to_block(pad);
        let x = b.ins().load(I64, p[1], 0);
        let sum = b.ins().iadd_imm(x, 1000);
        b.ins().return_(&[sum]);
        b.finalize();
        m.define_function(down, &f).unwrap();
        let (enter, f) = build(&mut m, "enter", &[I64, I64], &[I64], |b, p| {
            let down = b.import_function(down, sig);
            let c = b.ins().call(down, p);
            let r = b.inst_results(c)[0];
            b.ins().return_(&[r]);
        });
        m.define_function(enter, &f).unwrap();
        m.finalize().unwrap();
        MODULE.with(|c| c.set(&m));
        // SAFETY: `enter` was built with this signature.
        let f: thinjit::system_v!(extern "C" fn(*mut i64, *mut i64) -> i64) =
            unsafe { std::mem::transmute(m.get_function(enter).unwrap()) };
        for (raises, want) in [(0, 55), (3, 1055)] {
            let (mut ctx, mut at) = ([0, raises], [0; 32]);
            at[0] = 10;
            let got = f(ctx.as_mut_ptr(), at.as_mut_ptr());
            assert_eq!((got, ctx, at[18], at[20]), (want, [11, raises], 1, 0));
        }
        MODULE.with(|c| c.set(std::ptr::null()));
    }

    /// A variable used often enough to live in a register, changed before a
    /// `try_call` and read at its landing pad, where registers are clobbered;
    /// and a function without a pad that keeps one in a register, which must
    /// still give its caller the callee-saved registers back.
    #[test]
    fn variables_in_registers_survive_unwinding() {
        let mut m = Module::new();
        let sig1 = Signature::new(&[I64], &[I64]);
        let raise_sig = Signature::new(&[I64, I64], &[I64]);
        let raise_id = m.declare_extern("raise", raise_sig.clone(), raise as *const u8);
        let last_id = m.declare_extern(
            "last_raised",
            Signature::new(&[], &[I64]),
            last_raised as *const u8,
        );
        // thrower(x): raises 7 * x if x < 0, else gives 2 * x + 1.
        let (thrower, func) = build(&mut m, "thrower", &[I64], &[I64], |b, p| {
            let r = b.import_function(raise_id, raise_sig.clone());
            let bad = b.create_block();
            let good = b.create_block();
            let neg = b.ins().icmp_imm(IntCC::Slt, p[0], 0);
            b.ins().brif(neg, bad, &[], good, &[]);
            b.switch_to_block(bad);
            let fp = b.ins().get_frame_pointer();
            let v = b.ins().imul_imm(p[0], 7);
            b.ins().call(r, &[fp, v]);
            b.ins().trap();
            b.switch_to_block(good);
            let two = b.ins().iadd(p[0], p[0]);
            let two = b.ins().iadd_imm(two, 1);
            b.ins().return_(&[two]);
        });
        m.define_function(thrower, &func).unwrap();
        // catcher(x): v = 3x; v += 1; try thrower(x): v + result; at the
        // pad: v * 1000 + the raised value.
        let (catcher, func) = build(&mut m, "catcher", &[I64], &[I64], |b, p| {
            let callee = b.import_function(thrower, sig1.clone());
            let last = b.import_function(last_id, Signature::new(&[], &[I64]));
            let v = b.declare_var(I64);
            let ok = b.create_block();
            let r = b.append_block_param(ok, I64);
            let pad = b.create_block();
            let x3 = b.ins().imul_imm(p[0], 3);
            b.def_var(v, x3);
            let cur = b.use_var(v);
            let more = b.ins().iadd_imm(cur, 1);
            b.def_var(v, more);
            b.ins().try_call(callee, &[p[0]], ok, &[], pad, &[]);
            b.switch_to_block(ok);
            let cur = b.use_var(v);
            let sum = b.ins().iadd(cur, r);
            b.ins().return_(&[sum]);
            b.switch_to_block(pad);
            let raised = b.ins().call(last, &[]);
            let raised = b.inst_results(raised)[0];
            let cur = b.use_var(v);
            let s = b.ins().imul_imm(cur, 1000);
            let s = b.ins().iadd(s, raised);
            b.ins().return_(&[s]);
        });
        m.define_function(catcher, &func)
            .unwrap_or_else(|e| panic!("{e}\n{func}"));
        // plain(x): a variable summed in a loop, no calls.
        let (plain, func) = build(&mut m, "plain", &[I64, I64], &[I64], |b, p| {
            let v = b.declare_var(I64);
            let head = b.create_block();
            let exit = b.create_block();
            let i = b.append_block_param(head, I64);
            let zero = b.ins().iconst(I64, 0);
            b.ins().jump(head, &[zero]);
            b.switch_to_block(head);
            let cur = b.use_var(v);
            let cur = b.ins().iadd(cur, i);
            b.def_var(v, cur);
            let i2 = b.ins().iadd_imm(i, 1);
            let more = b.ins().icmp(IntCC::Slt, i2, p[0]);
            b.ins().brif(more, head, &[i2], exit, &[]);
            b.switch_to_block(exit);
            let cur = b.use_var(v);
            let twice = b.use_var(v);
            let s = b.ins().iadd(cur, twice);
            b.ins().return_(&[s]);
        });
        m.define_function(plain, &func).unwrap();
        m.finalize().unwrap();
        MODULE.with(|c| c.set(&m));
        let f: thinjit::system_v!(extern "C" fn(i64) -> i64) =
            unsafe { std::mem::transmute(m.get_function(catcher).unwrap()) };
        for x in [5i64, 0, -3, -100] {
            let v = 3 * x + 1;
            let want = if x < 0 {
                v * 1000 + 7 * x
            } else {
                v + 2 * x + 1
            };
            assert_eq!((x, f(x)), (x, want));
        }
        MODULE.with(|c| c.set(std::ptr::null()));
        for n in [1i64, 10, 1000] {
            // SAFETY: `plain` is a function of two integers.
            let (got, changed) =
                unsafe { call_keeping(m.get_function(plain).unwrap() as usize, n, 0) };
            assert_eq!((n, got, changed), (n, 2 * (n * (n - 1) / 2), 0));
        }
    }

    /// Calls `f(x, y)` with known values in the callee-saved registers, and
    /// gives its result and which of those registers changed (a bit each).
    #[cfg(target_arch = "x86_64")]
    unsafe fn call_keeping(f: usize, x: i64, y: i64) -> (i64, i64) {
        let (got, changed): (i64, i64);
        // SAFETY: the caller's guarantee that `f` is such a function.
        unsafe {
            std::arch::asm!(
                "push rbx",
                "sub rsp, 8",
                "mov rbx, 101",
                "mov r12, 102",
                "mov r13, 103",
                "mov r14, 104",
                "mov r15, 105",
                "call rax",
                "xor ecx, ecx",
                "cmp rbx, 101", "setne dl", "or cl, dl",
                "cmp r12, 102", "setne dl", "shl dl, 1", "or cl, dl",
                "cmp r13, 103", "setne dl", "shl dl, 2", "or cl, dl",
                "cmp r14, 104", "setne dl", "shl dl, 3", "or cl, dl",
                "cmp r15, 105", "setne dl", "shl dl, 4", "or cl, dl",
                "add rsp, 8",
                "pop rbx",
                // Not any register: that may be `rbx`, written above.
                inlateout("rax") f as i64 => got,
                in("rdi") x,
                in("rsi") y,
                lateout("rcx") changed,
                clobber_abi("C"),
                out("r12") _, out("r13") _, out("r14") _, out("r15") _,
            );
        }
        (got, changed)
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn call_keeping(f: usize, x: i64, y: i64) -> (i64, i64) {
        let (got, changed): (i64, i64);
        // SAFETY: the caller's guarantee that `f` is such a function.
        unsafe {
            std::arch::asm!(
                "stp x19, x20, [sp, #-16]!",
                "mov x19, #101",
                "mov x20, #102",
                "mov x21, #103",
                "mov x22, #104",
                "mov x23, #105",
                "mov x24, #106",
                "mov x25, #107",
                "mov x26, #108",
                "mov x27, #109",
                "mov x28, #110",
                "blr x15",
                "mov x9, #0",
                "cmp x19, #101", "cset x10, ne", "orr x9, x9, x10",
                "cmp x20, #102", "cset x10, ne", "orr x9, x9, x10, lsl #1",
                "cmp x21, #103", "cset x10, ne", "orr x9, x9, x10, lsl #2",
                "cmp x22, #104", "cset x10, ne", "orr x9, x9, x10, lsl #3",
                "cmp x23, #105", "cset x10, ne", "orr x9, x9, x10, lsl #4",
                "cmp x24, #106", "cset x10, ne", "orr x9, x9, x10, lsl #5",
                "cmp x25, #107", "cset x10, ne", "orr x9, x9, x10, lsl #6",
                "cmp x26, #108", "cset x10, ne", "orr x9, x9, x10, lsl #7",
                "cmp x27, #109", "cset x10, ne", "orr x9, x9, x10, lsl #8",
                "cmp x28, #110", "cset x10, ne", "orr x9, x9, x10, lsl #9",
                "ldp x19, x20, [sp], #16",
                in("x15") f,
                in("x0") x,
                in("x1") y,
                lateout("x0") got,
                lateout("x9") changed,
                clobber_abi("C"),
                out("x21") _, out("x22") _, out("x23") _,
                out("x24") _, out("x25") _, out("x26") _, out("x27") _, out("x28") _,
            );
        }
        (got, changed)
    }

    /// catcher(x, indirect): k = x + 100; tries middle(x), directly or through
    /// its address. Normally it gives the result; at the pad it gives
    /// k * 1000 + the raised value, plus 1 << 40 if k (passed to the pad) still
    /// equals k (read from its slot). The edges' arguments are computed in the
    /// calling block, where they could have lived in registers.
    fn build_catcher(
        m: &mut Module,
        middle: FuncId,
        last_id: FuncId,
        sig1: &Signature,
    ) -> (FuncId, Function) {
        build(m, "catcher", &[I64, I64], &[I64], |b, p| {
            let callee = b.import_function(middle, sig1.clone());
            let last = b.import_function(last_id, Signature::new(&[], &[I64]));
            let sr = b.import_signature(sig1.clone());
            let ok = b.create_block();
            let r = b.append_block_param(ok, I64);
            let extra = b.append_block_param(ok, I64);
            let pad = b.create_block();
            let kp = b.append_block_param(pad, I64);
            let direct = b.create_block();
            let indirect = b.create_block();
            let k = b.ins().iadd_imm(p[0], 100);
            let zero = b.ins().iconst(I64, 0);
            b.ins().brif(p[1], indirect, &[], direct, &[]);
            let _ = zero;
            b.switch_to_block(direct);
            let (k_here, zero_here) = (b.ins().iadd_imm(p[0], 100), b.ins().band_imm(p[0], 0));
            b.ins()
                .try_call(callee, &[p[0]], ok, &[zero_here], pad, &[k_here]);
            b.switch_to_block(indirect);
            let (k_here, zero_here) = (b.ins().iadd_imm(p[0], 100), b.ins().band_imm(p[0], 0));
            let target = b.ins().iconst(I64, MIDDLE.with(|c| c.get()) as i64);
            b.ins()
                .try_call_indirect(sr, target, &[p[0]], ok, &[zero_here], pad, &[k_here]);
            b.switch_to_block(ok);
            let sum = b.ins().iadd(r, extra);
            b.ins().return_(&[sum]);
            b.switch_to_block(pad);
            let raised = b.ins().call(last, &[]);
            let raised = b.inst_results(raised)[0];
            let thousand = b.ins().iconst(I64, 1000);
            let s = b.ins().imul(kp, thousand);
            let s = b.ins().iadd(s, raised);
            let same = b.ins().icmp(IntCC::Eq, kp, k); // k is still in its slot
            let same = b.ins().uextend(I64, same);
            let big = b.ins().iconst(I64, 1 << 40);
            let flag = b.ins().imul(same, big);
            let s = b.ins().iadd(s, flag);
            b.ins().return_(&[s]);
        })
    }
}

#[test]
fn atomics_compute_what_rust_does() {
    use thinjit::ir::AtomicRmwOp;
    let ops = [
        AtomicRmwOp::Add,
        AtomicRmwOp::Sub,
        AtomicRmwOp::And,
        AtomicRmwOp::Or,
        AtomicRmwOp::Xor,
        AtomicRmwOp::Xchg,
    ];
    let mut m = Module::new();
    for ty in [I8, I16, I32, I64] {
        let mask = if ty == I64 {
            u64::MAX
        } else {
            (1u64 << ty.bits()) - 1
        };
        for op in ops {
            // f(addr, x): old = rmw(addr, x); gives old, and leaves the new
            // value in memory.
            let f = jit!(
                &mut m,
                fn(*mut u64, i64) -> i64,
                &[I64, I64],
                &[I64],
                |b, p| {
                    let x = if ty == I64 {
                        p[1]
                    } else {
                        b.ins().ireduce(ty, p[1])
                    };
                    let old = b.ins().atomic_rmw(op, p[0], x);
                    let old = if ty == I64 {
                        old
                    } else {
                        b.ins().uextend(I64, old)
                    };
                    b.ins().return_(&[old]);
                }
            );
            for (start, x) in [(5u64, 3i64), (0xf0f0, 0x0ff0), (u64::MAX, 1), (0x80, -1)] {
                // Bytes beyond the access must not change.
                let mut cell = start | 0xabcd_0000_0000_0000 & !mask;
                let old = f(&mut cell, x) as u64;
                let (s, xv) = (start & mask, x as u64 & mask);
                let new = match op {
                    AtomicRmwOp::Add => s.wrapping_add(xv),
                    AtomicRmwOp::Sub => s.wrapping_sub(xv),
                    AtomicRmwOp::And => s & xv,
                    AtomicRmwOp::Or => s | xv,
                    AtomicRmwOp::Xor => s ^ xv,
                    AtomicRmwOp::Xchg => xv,
                } & mask;
                let rest = (start | 0xabcd_0000_0000_0000 & !mask) & !mask;
                assert_eq!(
                    (ty, op, start, x, old, cell),
                    (ty, op, start, x, s, rest | new)
                );
            }
        }
        // load, store and compare-and-swap: g(addr, expected, new) does
        // old = cas(addr, expected, new); store(load(addr) + 1)... and gives old.
        let g = jit!(
            &mut m,
            fn(*mut u64, i64, i64) -> i64,
            &[I64, I64, I64],
            &[I64],
            |b, p| {
                let (e, n) = if ty == I64 {
                    (p[1], p[2])
                } else {
                    (b.ins().ireduce(ty, p[1]), b.ins().ireduce(ty, p[2]))
                };
                let old = b.ins().atomic_cas(p[0], e, n);
                b.ins().fence();
                let now = b.ins().atomic_load(ty, p[0]);
                let one = b.ins().iconst(ty, 1);
                let next = b.ins().iadd(now, one);
                b.ins().atomic_store(next, p[0]);
                let old = if ty == I64 {
                    old
                } else {
                    b.ins().uextend(I64, old)
                };
                b.ins().return_(&[old]);
            }
        );
        for (start, e, n) in [(10u64, 10i64, 20i64), (10, 11, 20), (mask, -1, 0)] {
            let mut cell = start;
            let old = g(&mut cell, e, n) as u64;
            let swapped = if start & mask == e as u64 & mask {
                n as u64 & mask
            } else {
                start & mask
            };
            let want = (start & !mask) | (swapped.wrapping_add(1) & mask);
            assert_eq!(
                (ty, start, e, n, old, cell),
                (ty, start, e, n, start & mask, want)
            );
        }
    }
}

#[test]
fn atomics_are_atomic_across_threads() {
    // Four threads each add 1 a hundred thousand times, by atomic_rmw add and
    // by a compare-and-swap loop.
    use thinjit::ir::AtomicRmwOp;
    let mut m = Module::new();
    let add = jit!(
        &mut m,
        fn(*const i64, i64) -> i64,
        &[I64, I64],
        &[I64],
        |b, p| {
            let head = b.create_block();
            let i = b.append_block_param(head, I64);
            let body = b.create_block();
            let exit = b.create_block();
            let zero = b.ins().iconst(I64, 0);
            b.ins().jump(head, &[zero]);
            b.switch_to_block(head);
            let more = b.ins().icmp(IntCC::Slt, i, p[1]);
            b.ins().brif(more, body, &[], exit, &[]);
            b.switch_to_block(body);
            let one = b.ins().iconst(I64, 1);
            b.ins().atomic_rmw(AtomicRmwOp::Add, p[0], one);
            // And once more with compare-and-swap, retrying until it wins.
            let retry = b.create_block();
            let done = b.create_block();
            b.ins().jump(retry, &[]);
            b.switch_to_block(retry);
            let seen = b.ins().atomic_load(I64, p[0]);
            let want = b.ins().iadd(seen, one);
            let old = b.ins().atomic_cas(p[0], seen, want);
            let won = b.ins().icmp(IntCC::Eq, old, seen);
            b.ins().brif(won, done, &[], retry, &[]);
            b.switch_to_block(done);
            let i2 = b.ins().iadd(i, one);
            b.ins().jump(head, &[i2]);
            b.switch_to_block(exit);
            b.ins().return_(&[zero]);
        }
    );
    let counter = std::sync::atomic::AtomicI64::new(0);
    let n = 100_000;
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| add(counter.as_ptr(), n));
        }
    });
    assert_eq!(counter.into_inner(), 4 * 2 * n);
}

/// Two loads of a word that another thread changes come to differ, with a
/// `compiler_fence` between them; without it the second is given what the first
/// read, and they never do.
#[test]
fn a_load_after_a_compiler_fence_reads_again() {
    let mut m = Module::new();
    let mut looks = |fence: bool| {
        jit!(
            &mut m,
            fn(*mut i64, i64) -> i64,
            &[I64, I64],
            &[I64],
            |b, p| {
                let head = b.create_block();
                let i = b.append_block_param(head, I64);
                let [on, differ, end] = [(); 3].map(|()| b.create_block());
                b.ins().jump(head, &[p[1]]);
                b.switch_to_block(head);
                let first = b.ins().load(I64, p[0], 0);
                if fence {
                    b.ins().compiler_fence();
                }
                let second = b.ins().load(I64, p[0], 0);
                let same = b.ins().icmp(IntCC::Eq, second, first);
                b.ins().brif(same, on, &[], differ, &[]);
                b.switch_to_block(on);
                let i = b.ins().iadd_imm(i, -1);
                b.ins().brif(i, head, &[i], end, &[]);
                b.switch_to_block(differ);
                let one = b.ins().iconst(I64, 1);
                b.ins().return_(&[one]);
                b.switch_to_block(end);
                let zero = b.ins().iconst(I64, 0);
                b.ins().return_(&[zero]);
            }
        )
    };
    let (with, without) = (looks(true), looks(false));
    let word = std::sync::atomic::AtomicI64::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let seen = std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                word.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let seen = (
            with(word.as_ptr(), 1_000_000_000),
            without(word.as_ptr(), 1_000_000),
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        seen
    });
    assert_eq!(seen, (1, 0));
}

#[test]
fn immediate_shorthands() {
    // Each shorthand against Rust, on i64 and on i8 (where the constant and the
    // shift amount are taken modulo the width).
    type Op = fn(&mut FunctionBuilder, Value, Value, i64) -> Value;
    type Reference = fn(i64, i64, i64) -> i64;
    let cases: [(&str, Op, Reference); 9] = [
        (
            "band_imm",
            |b, x, _, k| b.ins().band_imm(x, k),
            |x, _, k| x & k,
        ),
        (
            "bor_imm",
            |b, x, _, k| b.ins().bor_imm(x, k),
            |x, _, k| x | k,
        ),
        (
            "bxor_imm",
            |b, x, _, k| b.ins().bxor_imm(x, k),
            |x, _, k| x ^ k,
        ),
        (
            "imul_imm",
            |b, x, _, k| b.ins().imul_imm(x, k),
            |x, _, k| x.wrapping_mul(k),
        ),
        (
            "ishl_imm",
            |b, x, _, k| b.ins().ishl_imm(x, k),
            |x, _, k| x.wrapping_shl(k as u32),
        ),
        (
            "sshr_imm",
            |b, x, _, k| b.ins().sshr_imm(x, k),
            |x, _, k| x.wrapping_shr(k as u32),
        ),
        (
            "ushr_imm",
            |b, x, _, k| b.ins().ushr_imm(x, k),
            |x, _, k| (x as u64).wrapping_shr(k as u32) as i64,
        ),
        (
            "icmp_imm",
            |b, x, _, k| {
                let c = b.ins().icmp_imm(IntCC::Slt, x, k);
                if b.value_type(x) == I64 {
                    b.ins().uextend(I64, c)
                } else {
                    c
                }
            },
            |x, _, k| (x < k) as i64,
        ),
        (
            "band_not",
            |b, x, y, _| b.ins().band_not(x, y),
            |x, y, _| x & !y,
        ),
    ];
    let mut m = Module::new();
    for (name, build_op, reference) in cases {
        for k in [0i64, 1, 3, 7, 63, -2, 0x1234_5678_9abc] {
            for narrow in [false, true] {
                let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
                    let r = if narrow {
                        let x = b.ins().ireduce(I8, p[0]);
                        let y = b.ins().ireduce(I8, p[1]);
                        let r = build_op(b, x, y, k);
                        b.ins().sextend(I64, r)
                    } else {
                        build_op(b, p[0], p[1], k)
                    };
                    b.ins().return_(&[r]);
                });
                for (x, y) in [(5i64, 3i64), (-100, 0x0f), (i64::MAX, -1), (0x7f, 0x80)] {
                    let want = if narrow {
                        // In 8 bits: the operands, the constant and shift
                        // amounts reduced, the result sign-extended.
                        let (x8, y8, k8) = (x as i8 as i64, y as i8 as i64, k as i8 as i64);
                        let r = match name {
                            "ishl_imm" | "sshr_imm" | "ushr_imm" => {
                                let s = (k8 & 7) as u32;
                                match name {
                                    "ishl_imm" => x8 << s,
                                    "sshr_imm" => x8 >> s,
                                    _ => ((x8 as u8) >> s) as i64,
                                }
                            }
                            _ => reference(x8, y8, k8),
                        };
                        r as i8 as i64
                    } else {
                        reference(x, y, k)
                    };
                    assert_eq!(
                        (name, narrow, k, x, y, f(x, y)),
                        (name, narrow, k, x, y, want)
                    );
                }
            }
        }
    }
}

#[test]
fn rounding() {
    let two52 = 4_503_599_627_370_496.0f64;
    let inputs = [
        0.5,
        1.5,
        2.5,
        3.5,
        -0.5,
        -1.5,
        -2.5,
        2.7,
        -2.7,
        2.2,
        -2.2,
        0.0,
        -0.0,
        0.49999999999999994,
        -0.49999999999999994,
        two52 - 0.5,
        -(two52 - 0.5),
        two52 + 1.0,
        1e300,
        -1e300,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
    ];
    type Op = fn(&mut FunctionBuilder, Value) -> Value;
    type Reference = fn(f64) -> f64;
    let cases: [(&str, Op, Reference); 4] = [
        ("trunc", |b, x| b.ins().trunc(x), f64::trunc),
        ("nearest", |b, x| b.ins().nearest(x), f64::round_ties_even),
        ("floor", |b, x| b.ins().floor(x), f64::floor),
        ("ceil", |b, x| b.ins().ceil(x), f64::ceil),
    ];
    let mut m = Module::new();
    for (name, op, reference) in cases {
        let f = jit!(&mut m, fn(f64) -> f64, &[F64], &[F64], |b, p| {
            let r = op(b, p[0]);
            b.ins().return_(&[r]);
        });
        for x in inputs {
            let (got, want) = (f(x), reference(x));
            let same = got.to_bits() == want.to_bits() || (got.is_nan() && want.is_nan());
            assert!(same, "{name}({x:e}): {got:e}, expected {want:e}");
        }
    }
}

#[test]
fn variables_in_a_loop() {
    // sum of 0..n, with i and acc as variables instead of block parameters.
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let i = b.declare_var(I64);
        let acc = b.declare_var(I64);
        let head = b.create_block();
        let body = b.create_block();
        let exit = b.create_block();
        b.ins().jump(head, &[]); // both start at zero
        b.switch_to_block(head);
        let iv = b.use_var(i);
        let more = b.ins().icmp(IntCC::Slt, iv, p[0]);
        b.ins().brif(more, body, &[], exit, &[]);
        b.switch_to_block(body);
        let (iv, av) = (b.use_var(i), b.use_var(acc));
        let av = b.ins().iadd(av, iv);
        b.def_var(acc, av);
        let iv = b.ins().iadd_imm(iv, 1);
        b.def_var(i, iv);
        b.ins().jump(head, &[]);
        b.switch_to_block(exit);
        let r = b.use_var(acc);
        b.ins().return_(&[r]);
    });
    assert_eq!(f(0), 0);
    assert_eq!(f(10), 45);
    assert_eq!(f(1000), 499_500);
}

#[test]
fn variables_merge_and_start_at_zero() {
    // g(c, x): an i8, an f64 and an i64 variable, set on one side of a branch
    // or both, read after it. Each call starts from zero again.
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let small = b.declare_var(I8);
        let float = b.declare_var(F64);
        let wide = b.declare_var(I64);
        let yes = b.create_block();
        let no = b.create_block();
        let join = b.create_block();
        b.ins().brif(p[0], yes, &[], no, &[]);
        b.switch_to_block(yes);
        let x8 = b.ins().ireduce(I8, p[1]);
        b.def_var(small, x8);
        let xf = b.ins().fcvt_from_sint(F64, p[1]);
        b.def_var(float, xf);
        b.def_var(wide, p[1]);
        b.ins().jump(join, &[]);
        b.switch_to_block(no);
        let seven = b.ins().iconst(I64, 7);
        b.def_var(wide, seven); // small and float stay unset on this side
        b.ins().jump(join, &[]);
        b.switch_to_block(join);
        let s = b.use_var(small);
        let s = b.ins().sextend(I64, s);
        let fl = b.use_var(float);
        let fl = b.ins().fcvt_to_sint(I64, fl);
        let w = b.use_var(wide);
        // s * 1_000_000 + fl * 1000 + w
        let s = b.ins().imul_imm(s, 1_000_000);
        let fl = b.ins().imul_imm(fl, 1000);
        let r = b.ins().iadd(s, fl);
        let r = b.ins().iadd(r, w);
        b.ins().return_(&[r]);
    });
    assert_eq!(f(1, 300), 44 * 1_000_000 + 300_000 + 300); // 300 as i8 is 44
    assert_eq!(f(0, 300), 7); // unset: zero, even after the call before set them
    assert_eq!(f(1, -2), -2_000_000 - 2000 - 2);
    assert_eq!(f(0, -2), 7);
}

#[test]
#[should_panic(expected = "def_var of v1, a f64, to a variable of type i64")]
fn def_var_checks_the_type() {
    let mut func = Function::new("f", Signature::new(&[I64], &[]));
    let mut b = FunctionBuilder::new(&mut func);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let v = b.declare_var(I64);
    let x = b.ins().f64const(1.0);
    b.def_var(v, x);
}

mod listing {
    //! What compiled code says about itself, for listings.

    use super::*;
    use thinjit::{Compiler, SourceLoc};

    thinjit::system_v! {
        extern "C" fn helper(x: i64) -> i64 {
            x * 3
        }
    }

    #[test]
    fn spans_skip_locations_without_code() {
        // loc 1: a = x + 1; loc 2: a constant, which makes no code; loc 1
        // again: a * 3; loc 3: return. The constant's location gets no span,
        // and the two stretches of loc 1 make one.
        let sig = Signature::new(&[I64], &[I64]);
        let mut func = Function::new("f", sig);
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        b.set_srcloc(SourceLoc::new(1));
        let a = b.ins().iadd_imm(x, 1);
        b.set_srcloc(SourceLoc::new(2));
        let three = b.ins().iconst(I64, 3);
        b.set_srcloc(SourceLoc::new(1));
        let r = b.ins().imul(a, three);
        b.set_srcloc(SourceLoc::new(3));
        b.ins().return_(&[r]);
        let code = Compiler::new().compile(&func).unwrap();
        let spans = code.srclocs();
        let locs: Vec<u32> = spans[1..].iter().map(|s| s.loc.bits()).collect();
        assert_eq!(locs, [1, 3]);
        assert!(spans.windows(2).all(|w| w[0].end == w[1].start));
        assert_eq!(spans.last().unwrap().end as usize, code.size());
    }

    #[test]
    fn an_entry_prologue_has_its_first_instructions_location() {
        // The first entry at loc 1, the second at loc 2: the second's
        // prologue is in loc 2's span, which starts where the entry does.
        let sig = Signature::new(&[I64], &[I64]);
        let mut func = Function::new("f", sig.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        b.set_srcloc(SourceLoc::new(1));
        b.ins().return_(&[x]);
        let second = b.create_entry_block(sig);
        b.switch_to_block(second);
        let y = b.block_params(second)[0];
        b.set_srcloc(SourceLoc::new(2));
        let r = b.ins().iadd_imm(y, 1);
        b.ins().return_(&[r]);
        let code = Compiler::new().compile(&func).unwrap();
        let at = code.entries()[0];
        let span = code.srclocs().iter().find(|s| s.start == at).copied();
        assert_eq!(span.map(|s| s.loc.bits()), Some(2));
    }

    #[test]
    fn an_entry_not_marked_cold_is_laid_out_with_the_hot_code() {
        // The first entry branches to a cold block (loc 9); the second entry,
        // not cold, comes after it in the layout, with a block only it leads
        // to: both go before the cold block.
        let sig = Signature::new(&[I64], &[I64]);
        let mut func = Function::new("f", sig.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        let (cold, hot) = (b.create_block(), b.create_block());
        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        b.set_srcloc(SourceLoc::new(1));
        b.ins().brif(x, hot, &[], cold, &[]);
        b.set_cold_block(cold);
        b.switch_to_block(cold);
        b.set_srcloc(SourceLoc::new(9));
        let k = b.ins().iconst(I64, 9);
        b.ins().return_(&[k]);
        let second = b.create_entry_block(sig);
        b.switch_to_block(second);
        b.set_srcloc(SourceLoc::new(2));
        let y = b.block_params(second)[0];
        let only = b.create_block();
        b.ins().jump(only, &[]);
        b.switch_to_block(only);
        b.set_srcloc(SourceLoc::new(3));
        let r = b.ins().iadd_imm(y, 1);
        b.ins().return_(&[r]);
        b.switch_to_block(hot);
        b.set_srcloc(SourceLoc::new(4));
        b.ins().return_(&[x]);
        b.finalize();
        let code = Compiler::new().compile(&func).unwrap();
        let start = |loc: u32| {
            let spans = code.srclocs().iter();
            spans.filter(|s| s.loc.bits() == loc).map(|s| s.start).min()
        };
        let cold_at = start(9).unwrap();
        assert_eq!(
            [2, 3, 4].map(|loc| start(loc).is_some_and(|at| at < cold_at)),
            [true; 3]
        );
    }

    #[test]
    fn a_cleared_function_builds_like_a_new_one() {
        // `clear` keeps the emptied blocks for reuse: none of their
        // parameters or instructions may come back.
        fn body(func: &mut Function, blocks: usize) {
            let mut b = FunctionBuilder::new(func);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let mut x = b.block_params(entry)[0];
            for _ in 0..blocks {
                let next = b.create_block();
                let p = b.append_block_param(next, I64);
                b.ins().jump(next, &[x]);
                b.switch_to_block(next);
                x = b.ins().iadd_imm(p, 1);
            }
            b.ins().return_(&[x]);
        }
        let sig = Signature::new(&[I64], &[I64]);
        let mut reused = Function::new("f", sig.clone());
        body(&mut reused, 5);
        reused.clear("f", sig.clone());
        body(&mut reused, 2);
        let mut fresh = Function::new("f", sig);
        body(&mut fresh, 2);
        assert_eq!(reused.to_string(), fresh.to_string());
        let a = Compiler::new().compile(&reused).unwrap();
        let b = Compiler::new().compile(&fresh).unwrap();
        assert_eq!(a.code(), b.code());
    }

    #[test]
    fn frame_size_matches_the_prologue() {
        // The prologue is `push rbp; mov rbp, rsp`, then `sub rsp, N` when
        // the frame is not empty; the frame size counts the return address
        // too. Slots of 0, 40 and 400 bytes: no `sub`, an 8-bit and a 32-bit
        // immediate.
        for slot in [0, 40, 400] {
            let sig = Signature::new(&[I64], &[I64]);
            let mut func = Function::new("f", sig);
            let mut b = FunctionBuilder::new(&mut func);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let x = b.block_params(entry)[0];
            let r = if slot > 0 {
                let ss = b.create_stack_slot(slot);
                b.ins().stack_store(x, ss, 0);
                b.ins().stack_load(I64, ss, 0)
            } else {
                x
            };
            b.ins().return_(&[r]);
            let code = Compiler::new().compile(&func).unwrap();
            let c = code.code();
            #[cfg(target_arch = "x86_64")]
            let sub = {
                assert_eq!(&c[..4], [0x55, 0x48, 0x89, 0xe5]);
                match c[4..7] {
                    [0x48, 0x83, 0xec] => c[7] as u32,
                    [0x48, 0x81, 0xec] => u32::from_le_bytes(c[7..11].try_into().unwrap()),
                    _ => 0,
                }
            };
            #[cfg(target_arch = "aarch64")]
            let sub = {
                let w0 = u32::from_le_bytes(c[0..4].try_into().unwrap());
                let w1 = u32::from_le_bytes(c[4..8].try_into().unwrap());
                assert_eq!(w0, 0xa9bf_7bfd); // stp x29, x30, [sp, #-16]!
                assert_eq!(w1, 0x9100_03fd); // mov x29, sp
                let w2 = u32::from_le_bytes(c[8..12].try_into().unwrap());
                if (w2 & 0xffc0_03ff) == 0xd100_03ff {
                    // sub sp, sp, #imm12
                    (w2 >> 10) & 0xfff
                } else {
                    0
                }
            };
            assert_eq!((slot, code.frame_size()), (slot, 16 + sub));
            assert_eq!((slot, code.frame_size() % 16), (slot, 0));
            assert_eq!((slot, sub >= slot), (slot, true));
        }
    }

    /// An internal function's frame holds its return address and its slots,
    /// the calls from it at a multiple of 16, and nothing else.
    #[test]
    fn internal_frames_are_no_larger_than_needed() {
        let size = |slot: u32| {
            let sig = Signature::new(&[], &[I64]).with_call_conv(CallConv::Internal);
            let mut func = Function::new("f", sig);
            let mut b = FunctionBuilder::new(&mut func);
            let entry = b.create_block();
            b.switch_to_block(entry);
            let ss = b.create_frame_slot(slot);
            let at = b.ins().stack_addr(ss, 0);
            b.ins().return_(&[at]);
            let code = Compiler::new().compile(&func).unwrap();
            assert_eq!(code.frame().return_at, RETURN_ADDRESS_AT);
            (code.frame_size(), code.frame_size() % 16)
        };
        assert_eq!([0, 8, 16, 24, 32].map(|s| size(s).0), [16, 16, 32, 32, 48]);
        assert_eq!([0, 8, 16, 24, 32].map(|s| size(s).1), [0; 5]);
    }

    #[test]
    fn spans_relocations_and_data() {
        let mut m = Module::new();
        let sig = Signature::new(&[I64], &[I64]);
        let h = m.declare_extern("helper", sig.clone(), helper as *const u8);
        let local = m.declare_function("local", sig.clone());
        let id = m.declare_function("f", sig.clone());
        // f(x): loc 1: y = helper(x); loc 2: z = local(y); loc 3: br_table on
        // x over two blocks, each loc 4 and 5, returning z + 10 or z + 20. Six
        // entries, as AArch64 compares and branches for up to four.
        let mut func = Function::new("f", sig.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let hr = b.import_function(h, sig.clone());
        let lr = b.import_function(local, sig.clone());
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        b.set_srcloc(SourceLoc::new(1));
        let c = b.ins().call(hr, &[x]);
        let y = b.inst_results(c)[0];
        b.set_srcloc(SourceLoc::new(2));
        let c = b.ins().call(lr, &[y]);
        let z = b.inst_results(c)[0];
        b.set_srcloc(SourceLoc::new(3));
        let (one, two) = (b.create_block(), b.create_block());
        let entries = [(one, &[][..]), (two, &[][..])].repeat(3);
        let jt = b.create_jump_table((two, &[]), &entries);
        b.ins().br_table(x, jt);
        for (n, blk) in [(4, one), (5, two)] {
            b.switch_to_block(blk);
            b.set_srcloc(SourceLoc::new(n));
            let r = b.ins().iadd_imm(z, 10 * (n as i64 - 3));
            b.ins().return_(&[r]);
        }
        let code = Compiler::new().compile(&func).unwrap();

        // The spans cover the code, in order, without gaps; the prologue has no
        // location; the instructions' come in the order built.
        let spans = code.srclocs();
        assert_eq!(spans[0].start, 0);
        assert!(spans[0].loc.is_default());
        assert_eq!(spans.last().unwrap().end as usize, code.size());
        assert!(
            spans
                .windows(2)
                .all(|w| w[0].end == w[1].start && w[0].loc != w[1].loc)
        );
        let locs: Vec<u32> = spans[1..].iter().map(|s| s.loc.bits()).collect();
        assert_eq!(locs, [1, 2, 3, 4, 5]);

        // Two calls, in the spans of locs 1 and 2: each `movabs rax, 0` with the
        // relocation at its immediate on x86-64, and `ldr x16, lit` of a 0 in
        // the literal pool (the last data range) on AArch64.
        let relocs = code.relocs();
        assert_eq!(
            relocs.iter().map(|r| r.func).collect::<Vec<_>>(),
            [h, local]
        );
        for (r, loc) in relocs.iter().zip([1, 2]) {
            let at = r.offset as usize;
            #[cfg(target_arch = "x86_64")]
            {
                assert_eq!(code.code()[at - 2..at], [0x48, 0xb8]);
                assert_eq!(code.code()[at..at + 8], [0; 8]);
            }
            #[cfg(target_arch = "aarch64")]
            {
                let w = u32::from_le_bytes(code.code()[at..at + 4].try_into().unwrap());
                assert_eq!(w & 0xff00_001f, 0x5800_0010);
                let lit = at + (((w >> 5) & 0x7ffff) as usize) * 4;
                assert_eq!(code.code()[lit..lit + 8], [0; 8]);
                let &(start, end) = code.data_ranges().last().unwrap();
                assert!((start as usize..end as usize).contains(&lit));
            }
            let span = spans
                .iter()
                .find(|s| s.start <= r.offset && r.offset < s.end)
                .unwrap();
            assert_eq!(span.loc.bits(), loc);
        }

        // The jump table: six 4-byte entries, in loc 3's span.
        assert_eq!(
            code.data_ranges().len(),
            if cfg!(target_arch = "aarch64") { 2 } else { 1 }
        );
        let (start, end) = code.data_ranges()[0];
        assert_eq!(end - start, 24);
        let span = spans
            .iter()
            .find(|s| s.start <= start && end <= s.end)
            .unwrap();
        assert_eq!(span.loc.bits(), 3);

        // Installed, the calls hold their targets: helper's address, called
        // directly, and local's cell, called through.
        m.define_function(local, &{
            let mut f = Function::new("local", sig.clone());
            let mut b = FunctionBuilder::new(&mut f);
            let e = b.create_block();
            b.append_block_params_for_function_params(e);
            b.switch_to_block(e);
            let v = b.block_params(e)[0];
            let v = b.ins().iadd_imm(v, 1);
            b.ins().return_(&[v]);
            f
        })
        .unwrap();
        m.install(id, &code).unwrap();
        m.finalize().unwrap();
        let at = m.get_function(id).unwrap();
        // SAFETY: the code is mapped readable and executable, and as long as `m`.
        let installed = unsafe { std::slice::from_raw_parts(at, code.size()) };
        let (r0, r1) = (relocs[0].offset as usize, relocs[1].offset as usize);
        #[cfg(target_arch = "x86_64")]
        {
            let word = |o: usize| u64::from_le_bytes(installed[o..o + 8].try_into().unwrap());
            assert_eq!(word(r0), helper as *const () as usize as u64);
            assert_eq!(installed[r0 + 8..r0 + 10], [0xff, 0xd0]); // call rax
            assert_ne!(word(r1), 0);
            assert_eq!(installed[r1 + 8..r1 + 10], [0xff, 0x10]); // call [rax]
        }
        #[cfg(target_arch = "aarch64")]
        {
            let insn = |o: usize| u32::from_le_bytes(installed[o..o + 4].try_into().unwrap());
            // The literal `ldr x16, lit` at `o` reads.
            let decode_addr = |o: usize| -> u64 {
                let lit = o + ((insn(o) >> 5) & 0x7ffff) as usize * 4;
                u64::from_le_bytes(installed[lit..lit + 8].try_into().unwrap())
            };
            assert_eq!(decode_addr(r0), helper as *const () as usize as u64);
            assert_eq!(insn(r0 + 4), 0xd503_201f); // nop (direct extern call)
            assert_ne!(decode_addr(r1), 0);
            assert_eq!(insn(r1 + 4), 0xc8df_fe10); // ldar x16, [x16] (local cell call)
        }
        // `relocated` gives the same bytes without reading the installed code.
        assert_eq!(m.relocated(&code, at as usize), installed);
        // SAFETY: `at` is `f`, finalized with this signature; `m` outlives the calls.
        let f: thinjit::system_v!(extern "C" fn(i64) -> i64) = unsafe { std::mem::transmute(at) };
        assert_eq!(f(0), 1 + 10); // helper(0) is 0
        assert_eq!(f(1), 3 + 1 + 20);
        assert_eq!(f(7), 21 + 1 + 20);
    }
}

/// Division and remainder by constants, which compile without `div`: alone,
/// and as a quotient and remainder pair sharing one division.
#[test]
fn division_by_constants() {
    let numerators: Vec<i64> = {
        let mut ns = vec![0, 1, -1, 2, -2, 3, -3, 7, -7, 99, -99, 1 << 40, -(1 << 40)];
        for k in [7, 8, 15, 16, 30, 31, 32, 33, 62, 63] {
            let p = 1i64.wrapping_shl(k);
            ns.extend([p, p.wrapping_sub(1), p.wrapping_neg(), p.wrapping_add(1)]);
        }
        ns.extend([i64::MAX, i64::MIN, i64::MIN + 1, 0x1234_5678_9abc_def0]);
        ns
    };
    let divisors: [i64; 22] = [
        1,
        -1,
        2,
        3,
        4,
        5,
        7,
        10,
        64,
        641,
        1000003,
        1000000007,
        -2,
        -3,
        -8,
        -10,
        -1000003,
        i32::MAX as i64,
        i32::MIN as i64,
        1 << 30,
        -(1 << 30),
        0x7fff,
    ];
    let mut m = Module::new();
    for d in divisors {
        for signed in [true, false] {
            // `sdiv` by -1 traps on the minimum; Rust's `wrapping_div` does not.
            let quotient_ok = !(signed && d == -1);
            for (want_q, want_r) in [(true, false), (false, true), (true, true)] {
                if want_q && !quotient_ok {
                    continue;
                }
                let body = |b: &mut FunctionBuilder, ty: Type, x: Value| {
                    let c = b.ins().iconst(ty, d);
                    let (q, r) = match signed {
                        true => (
                            want_q.then(|| b.ins().sdiv(x, c)),
                            want_r.then(|| b.ins().srem(x, c)),
                        ),
                        false => (
                            want_q.then(|| b.ins().udiv(x, c)),
                            want_r.then(|| b.ins().urem(x, c)),
                        ),
                    };
                    let out = match (q, r) {
                        (Some(q), Some(r)) => {
                            let k = b.ins().iconst(ty, 1000);
                            let s = b.ins().imul(q, k);
                            b.ins().bxor(s, r)
                        }
                        (Some(q), None) => q,
                        (None, Some(r)) => r,
                        (None, None) => unreachable!(),
                    };
                    b.ins().return_(&[out]);
                };
                let f64_ = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| body(
                    b, I64, p[0]
                ));
                let f32_ = jit!(&mut m, fn(i32) -> i32, &[I32], &[I32], |b, p| body(
                    b, I32, p[0]
                ));
                for &n in &numerators {
                    let want = |q: i64, r: i64| match (want_q, want_r) {
                        (true, true) => q.wrapping_mul(1000) ^ r,
                        (true, false) => q,
                        _ => r,
                    };
                    let w64 = if signed {
                        want(n.wrapping_div(d), n.wrapping_rem(d))
                    } else {
                        want(
                            ((n as u64) / (d as u64)) as i64,
                            ((n as u64) % (d as u64)) as i64,
                        )
                    };
                    let got = f64_(n);
                    assert_eq!(
                        (d, signed, want_q, want_r, n, got),
                        (d, signed, want_q, want_r, n, w64)
                    );
                    let (n32, d32) = (n as i32, d as i32);
                    if d32 == 0 || (signed && d32 == -1 && want_q) {
                        continue;
                    }
                    let w32 = if signed {
                        let (q, r) = (n32.wrapping_div(d32), n32.wrapping_rem(d32));
                        want(q as i64, r as i64) as i32
                    } else {
                        let (q, r) = ((n32 as u32) / (d32 as u32), (n32 as u32) % (d32 as u32));
                        want(q as i32 as i64, r as i32 as i64) as i32
                    };
                    let w32 = if want_q && want_r {
                        let (q, r) = if signed {
                            (n32.wrapping_div(d32), n32.wrapping_rem(d32))
                        } else {
                            (
                                ((n32 as u32) / (d32 as u32)) as i32,
                                ((n32 as u32) % (d32 as u32)) as i32,
                            )
                        };
                        q.wrapping_mul(1000) ^ r
                    } else {
                        w32
                    };
                    let got = f32_(n32);
                    assert_eq!(
                        (d32, signed, want_q, want_r, n32, got),
                        (d32, signed, want_q, want_r, n32, w32)
                    );
                }
            }
        }
    }
}

/// The quotient or the remainder by a constant where it lives: over the
/// dividend's register or another one, read once or twice, only tested for 0,
/// and the dividend in a register, in a slot, or just computed.
#[test]
fn division_by_constants_in_place() {
    let ns = [
        0,
        1,
        -1,
        6,
        7,
        -7,
        8,
        -8,
        21,
        -64,
        1000,
        i64::MAX,
        i64::MIN,
        i64::MIN + 1,
        0x1234_5678_9abc_def0,
        0x8000_0000,
        -0x8000_0000,
    ];
    let divisors = [2, 3, 7, 8, 10, 641, 1 << 30, -2, -3, -8, i32::MIN as i64];
    let mut m = Module::new();
    for (d, ty, op) in divisors
        .iter()
        .flat_map(|&d| [(d, I64), (d, I32)])
        .flat_map(|(d, ty)| ["sdiv", "srem", "udiv", "urem"].map(|op| (d, ty, op)))
    {
        // As the type holds a value, sign-extended.
        let held = |x: i64| if ty == I32 { x as i32 as i64 } else { x };
        let rust = |x: i64| {
            let (x, d) = (held(x), held(d));
            let (ux, ud) = match ty {
                I32 => (x as u32 as u64, d as u32 as u64),
                _ => (x as u64, d as u64),
            };
            held(match op {
                "sdiv" => x.wrapping_div(d),
                "srem" => x.wrapping_rem(d),
                "udiv" => (ux / ud) as i64,
                _ => (ux % ud) as i64,
            })
        };
        let make = |b: &mut FunctionBuilder, x: Value| {
            let c = b.ins().iconst(ty, d);
            match op {
                "sdiv" => b.ins().sdiv(x, c),
                "srem" => b.ins().srem(x, c),
                "udiv" => b.ins().udiv(x, c),
                _ => b.ins().urem(x, c),
            }
        };
        let wide = |b: &mut FunctionBuilder, x: Value| match ty {
            I32 => b.ins().sextend(I64, x),
            _ => x,
        };
        let narrow = |b: &mut FunctionBuilder, x: Value| match ty {
            I32 => b.ins().ireduce(I32, x),
            _ => x,
        };
        // Read twice, the dividend too, after; `held` values take registers.
        for held_values in [0, 12] {
            let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
                let more: Vec<Value> = (0..held_values)
                    .map(|k| b.ins().iadd_imm(p[0], k))
                    .collect();
                let x = narrow(b, p[0]);
                let r = make(b, x);
                let s = b.ins().bxor(r, x);
                let t = b.ins().iadd(s, r);
                let mut t = wide(b, t);
                for v in more {
                    t = b.ins().iadd(t, v);
                }
                b.ins().return_(&[t]);
            });
            for n in ns {
                let r = rust(n);
                let mut want = held((r ^ held(n)).wrapping_add(r));
                for k in 0..held_values {
                    want = want.wrapping_add(n.wrapping_add(k));
                }
                assert_eq!(
                    (d, ty, op, held_values, n, f(n)),
                    (d, ty, op, held_values, n, want)
                );
            }
        }
        // Only tested, by a branch and as a bool.
        let tested = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
            let [yes, no] = [(); 2].map(|()| b.create_block());
            let x = narrow(b, p[0]);
            let r = make(b, x);
            let zero = b.ins().iconst(ty, 0);
            let t = b.ins().icmp(IntCC::Eq, r, zero);
            let r = make(b, x);
            b.ins().brif(r, yes, &[], no, &[]);
            b.switch_to_block(yes);
            let a = b.ins().uextend(I64, t);
            b.ins().return_(&[a]);
            b.switch_to_block(no);
            let a = b.ins().uextend(I64, t);
            let a = b.ins().iadd_imm(a, 10);
            b.ins().return_(&[a]);
        });
        // Round a loop, over its own register.
        let looped = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
            let [head, exit] = [(); 2].map(|()| b.create_block());
            let i = b.append_block_param(head, I64);
            let x = b.append_block_param(head, ty);
            let last = b.append_block_param(exit, ty);
            let zero = b.ins().iconst(I64, 0);
            let x0 = narrow(b, p[0]);
            b.ins().jump(head, &[zero, x0]);
            b.switch_to_block(head);
            let x2 = make(b, x);
            let i2 = b.ins().iadd_imm(i, 1);
            let t = b.ins().icmp_imm(IntCC::Slt, i2, 3);
            b.ins().brif(t, head, &[i2, x2], exit, &[x2]);
            b.switch_to_block(exit);
            let last = wide(b, last);
            b.ins().return_(&[last]);
        });
        for n in ns {
            let want = if rust(n) == 0 { 11 } else { 0 };
            assert_eq!((d, ty, op, n, tested(n)), (d, ty, op, n, want));
            let want = rust(rust(rust(n)));
            assert_eq!((d, ty, op, n, looped(n)), (d, ty, op, n, want));
        }
    }
}

/// What an instruction leaves in the flags is used in the block that follows,
/// if no other block goes there and nothing has changed them.
#[test]
fn flags_kept_into_the_next_block() {
    let mut m = Module::new();
    // `gap`: how the second block is reached. 0: a jump. 1: a branch on the
    // same value. 2: a branch on another one, which takes a `test`. 3: as 1,
    // and from a block at the end that changes the flags. 4: a jump past a
    // block that only jumps, to which that one goes too. 5: as 0, and the
    // value is read nowhere else.
    for gap in 0..6 {
        let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let (x, y) = (p[0], p[1]);
            let [next, far, yes, no, hop] = [(); 5].map(|()| b.create_block());
            let v = b.ins().band_imm(x, 3);
            match gap {
                0 | 5 => b.ins().jump(next, &[]),
                1 | 3 => b.ins().brif(v, next, &[], far, &[]),
                2 => b.ins().brif(y, next, &[], far, &[]),
                _ => b.ins().brif(v, hop, &[], far, &[]),
            };
            if gap == 4 {
                b.switch_to_block(hop);
                b.ins().jump(next, &[]);
            }
            b.switch_to_block(next);
            let t = b.ins().icmp_imm(IntCC::Eq, v, 0);
            b.ins().brif(t, yes, &[], no, &[]);
            for (at, k) in [(yes, 10), (no, 20)] {
                b.switch_to_block(at);
                // The last one does not read `v`: it is only tested.
                let k = b.ins().iconst(I64, k);
                let r = if gap == 5 { k } else { b.ins().iadd(v, k) };
                b.ins().return_(&[r]);
            }
            b.switch_to_block(far);
            let t = b.ins().icmp(IntCC::Slt, x, y);
            match gap {
                3 => b.ins().jump(next, &[]),
                4 => b.ins().brif(t, hop, &[], no, &[]),
                _ => {
                    let t = b.ins().uextend(I64, t);
                    b.ins().return_(&[t])
                }
            };
        });
        for (x, y) in [0, 1, 2, 4, 7, -4, -1]
            .iter()
            .flat_map(|&x| [(x, 0), (x, 5)])
        {
            let v = x & 3;
            let tested = if v == 0 { 10 } else { 20 + v };
            let only = if v == 0 { 10 } else { 20 };
            let less = i64::from(x < y);
            let want = match gap {
                1 if v == 0 => less,
                2 if y == 0 => less,
                4 if v == 0 && x >= y => 20,
                5 => only,
                _ => tested,
            };
            assert_eq!((gap, x, y, f(x, y)), (gap, x, y, want));
        }
    }
    // Not if an instruction between changes them, nor where a loop comes back
    // with others: `v` is read once, at the start of the next block.
    for looped in [false, true] {
        let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let [next, yes, no, back] = [(); 4].map(|()| b.create_block());
            let slot = b.create_stack_slot(8);
            let (x, y) = (p[0], p[1]);
            b.ins().stack_store(y, slot, 0);
            let v = b.ins().band_imm(x, 3);
            if !looped {
                let t = b.ins().iadd(x, y);
                b.ins().stack_store(t, slot, 0);
            }
            b.ins().jump(next, &[]);
            b.switch_to_block(next);
            let t = b.ins().icmp_imm(IntCC::Eq, v, 0);
            b.ins().brif(t, yes, &[], no, &[]);
            for (at, k) in [(no, 2000), (yes, 1000)] {
                b.switch_to_block(at);
                let n = b.ins().stack_load(I64, slot, 0);
                let n = b.ins().iadd_imm(n, k);
                b.ins().stack_store(n, slot, 0);
                // Round again, up to 5000.
                match looped {
                    true => {
                        let more = b.ins().icmp_imm(IntCC::Slt, n, 5000);
                        b.ins().brif(more, next, &[], back, &[]);
                    }
                    false => {
                        b.ins().jump(back, &[]);
                    }
                }
            }
            b.switch_to_block(back);
            let n = b.ins().stack_load(I64, slot, 0);
            b.ins().return_(&[n]);
        });
        for (x, y) in [(0, 0), (0, 1), (1, 0), (3, -3), (4, -4), (-1, 1), (8, 7)] {
            let step = if x & 3 == 0 { 1000 } else { 2000 };
            let mut want = if looped { y } else { x + y };
            loop {
                want += step;
                if !looped || want >= 5000 {
                    break;
                }
            }
            assert_eq!((looped, x, y, f(x, y)), (looped, x, y, want));
        }
    }
    // Bools, of which only the low byte counts: combined, stored, and branched
    // on in the next block.
    for op in ["and", "or", "xor", "or 1"] {
        let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let [next, yes, no] = [(); 3].map(|()| b.create_block());
            let s = b.ins().icmp(IntCC::Slt, p[0], p[1]);
            // Bits above the low byte that do not belong to it.
            let t = b.ins().ireduce(I8, p[0]);
            let v = match op {
                "and" => b.ins().band(t, s),
                "or" => b.ins().bor(t, s),
                "xor" => b.ins().bxor(t, s),
                _ => b.ins().bor_imm(t, 1),
            };
            b.ins().jump(next, &[]);
            b.switch_to_block(next);
            b.ins().brif(v, yes, &[], no, &[]);
            b.switch_to_block(yes);
            let r = b.ins().uextend(I64, v);
            b.ins().return_(&[r]);
            b.switch_to_block(no);
            let r = b.ins().uextend(I64, v);
            let r = b.ins().iadd_imm(r, 1000);
            b.ins().return_(&[r]);
        });
        for x in [0, 1, 255, 256, 0x100_0001, -256, -1, i64::MIN] {
            for y in [0, 300, -300] {
                let (t, s) = (x as u8, u8::from(x < y));
                let v = match op {
                    "and" => t & s,
                    "or" => t | s,
                    "xor" => t ^ s,
                    _ => t | 1,
                };
                let want = i64::from(v) + if v == 0 { 1000 } else { 0 };
                assert_eq!((op, x, y, f(x, y)), (op, x, y, want));
            }
        }
    }
}

/// A load takes the value just stored or loaded at its place, also in the next
/// block and through an address read again from a variable; but not what may
/// have been written over. (`thinjit-ref`'s test of memory has random ones.)
#[test]
fn loads_of_what_was_just_stored() {
    let mut m = Module::new();
    for between in [
        "nothing",
        "the next word",
        "half of it",
        "the same, by another address",
        "a call",
        "an atomic",
        "the variable",
        "a branch",
    ] {
        // `p` points to four words; the last is the address of the first.
        let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let (words, x) = (p[0], p[1]);
            let var = b.create_stack_slot(8);
            b.ins().stack_store(words, var, 0);
            let [next, far] = [(); 2].map(|()| b.create_block());
            let at = b.ins().stack_load(I64, var, 0);
            let seven = b.ins().iconst(I64, 7);
            b.ins().store(x, at, 8);
            match between {
                "the next word" => {
                    b.ins().store(seven, at, 16);
                }
                "half of it" => {
                    b.ins().istore32(seven, at, 12);
                }
                "the same, by another address" => {
                    let other = b.ins().load(I64, words, 24);
                    b.ins().store(seven, other, 8);
                }
                "a call" => {
                    let sig = b.import_signature(Signature::new(&[I64], &[]));
                    let callee = b.ins().iconst(I64, set_second as *const () as i64);
                    b.ins().call_indirect(sig, callee, &[words]);
                }
                "an atomic" => {
                    let second = b.ins().iadd_imm(words, 8);
                    b.ins().atomic_store(seven, second);
                }
                "the variable" => {
                    let second = b.ins().iadd_imm(words, 8);
                    b.ins().stack_store(second, var, 0);
                }
                _ => {}
            }
            match between {
                "a branch" => b.ins().brif(x, next, &[], far, &[]),
                _ => b.ins().jump(next, &[]),
            };
            b.switch_to_block(next);
            let at = b.ins().stack_load(I64, var, 0);
            let y = b.ins().load(I64, at, 8);
            let z = b.ins().load(I64, at, 8);
            let r = b.ins().imul_imm(y, 3);
            let r = b.ins().iadd(r, z);
            b.ins().return_(&[r]);
            b.switch_to_block(far);
            b.ins().store(seven, words, 8);
            b.ins().jump(next, &[]);
        });
        for x in [0, 5, -1, 1 << 40] {
            let mut words = [100i64, 200, 300, 0];
            let at = words.as_mut_ptr() as i64;
            // SAFETY: `at` is the address of `words`, which is not used
            // otherwise meanwhile.
            unsafe { (at as *mut i64).add(3).write(at) };
            let got = f(at, x);
            let read = match between {
                "half of it" => x as u32 as i64 | 7 << 32,
                "the same, by another address" | "a call" | "an atomic" => 7,
                "the variable" => 300,
                "a branch" if x == 0 => 7,
                _ => x,
            };
            let want = read.wrapping_mul(4);
            assert_eq!((between, x, got), (between, x, want));
        }
    }
}

thinjit::system_v! {
    /// Writes 7 to the second word at `at`.
    extern "C" fn set_second(at: *mut i64) {
        // SAFETY: the test above passes the address of four words.
        unsafe { at.add(1).write(7) }
    }
}

/// A value made before a loop and read only at its start is live in a block of
/// the loop that is laid out after it, and jumps back into its middle.
#[test]
fn live_in_a_loop_block_laid_out_after_it() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let (n, x) = (p[0], p[1]);
        let [head, near, join, done, far] = [(); 5].map(|()| b.create_block());
        for block in [head, join] {
            b.append_block_param(block, I64);
            b.append_block_param(block, I64);
        }
        b.append_block_param(done, I64);
        let kept = b.ins().imul(n, x);
        let zero = b.ins().iconst(I64, 0);
        b.ins().jump(head, &[zero, zero]);
        b.switch_to_block(head);
        let &[i, sum] = b.block_params(head) else {
            unreachable!()
        };
        let sum = b.ins().iadd(sum, kept);
        let odd = b.ins().band_imm(i, 1);
        b.ins().brif(odd, far, &[], near, &[]);
        b.switch_to_block(near);
        b.ins().jump(join, &[i, sum]);
        b.switch_to_block(join);
        let &[j, sum2] = b.block_params(join) else {
            unreachable!()
        };
        let next = b.ins().iadd_imm(j, 1);
        let more = b.ins().icmp(IntCC::Slt, next, n);
        b.ins().brif(more, head, &[next, sum2], done, &[sum2]);
        b.switch_to_block(done);
        let r = b.block_params(done)[0];
        b.ins().return_(&[r]);
        b.switch_to_block(far);
        // Values enough to want every register.
        let mut r = sum;
        let many: Vec<_> = (1..20).map(|k| b.ins().imul_imm(i, 2 * k + 1)).collect();
        for v in many {
            r = b.ins().bxor(r, v);
        }
        b.ins().jump(join, &[i, r]);
    });
    for (n, x) in [(1, 5), (2, 7), (9, -3), (20, 1 << 33)] {
        let (kept, mut want) = (i64::wrapping_mul(n, x), 0i64);
        for i in 0..n {
            want = want.wrapping_add(kept);
            if i & 1 == 1 {
                want = (1..20).fold(want, |r, k| r ^ i.wrapping_mul(2 * k + 1));
            }
        }
        assert_eq!((n, x, f(n, x)), (n, x, want));
    }
}

/// Arithmetic and comparisons on two constants, which are folded.
#[test]
fn folded_constants() {
    use thinjit::ir::BinaryOp;
    let ops = [
        (BinaryOp::Iadd, i64::wrapping_add as fn(i64, i64) -> i64),
        (BinaryOp::Isub, i64::wrapping_sub),
        (BinaryOp::Imul, i64::wrapping_mul),
        (BinaryOp::Umulhi, |a, b| {
            ((a as u64 as u128 * b as u64 as u128) >> 64) as i64
        }),
        (BinaryOp::Band, |a, b| a & b),
        (BinaryOp::Bor, |a, b| a | b),
        (BinaryOp::Bxor, |a, b| a ^ b),
        (BinaryOp::Ishl, |a, b| a.wrapping_shl(b as u32)),
        (BinaryOp::Sshr, |a, b| a.wrapping_shr(b as u32)),
        (BinaryOp::Ushr, |a, b| {
            ((a as u64).wrapping_shr(b as u32)) as i64
        }),
        (BinaryOp::Rotr, |a, b| a.rotate_right(b as u32 & 63)),
    ];
    let pairs = [
        (7, 3),
        (-7, 3),
        (i32::MAX as i64, 2),
        (-1, 63),
        (i32::MIN as i64, -1),
        (65536, 65536),
        (5, 65),
    ];
    let mut m = Module::new();
    for (op, reference) in ops {
        for (x, y) in pairs {
            let f = jit!(&mut m, fn() -> i64, &[], &[I64], |b, _| {
                let (cx, cy) = (b.ins().iconst(I64, x), b.ins().iconst(I64, y));
                let r = binary(b, op, cx, cy);
                // And through a second folded instruction.
                let one = b.ins().iconst(I64, 1);
                let r2 = b.ins().iadd(r, one);
                let r3 = b.ins().isub(r2, one);
                b.ins().return_(&[r3]);
            });
            assert_eq!((op, x, y, f()), (op, x, y, reference(x, y)));
            if op == BinaryOp::Umulhi {
                continue;
            }
            let g = jit!(&mut m, fn() -> i32, &[], &[I32], |b, _| {
                let (cx, cy) = (b.ins().iconst(I32, x), b.ins().iconst(I32, y));
                let r = binary(b, op, cx, cy);
                b.ins().return_(&[r]);
            });
            let want = match op {
                BinaryOp::Ishl => (x as i32).wrapping_shl(y as u32),
                BinaryOp::Sshr => (x as i32).wrapping_shr(y as u32),
                BinaryOp::Ushr => ((x as u32).wrapping_shr(y as u32)) as i32,
                BinaryOp::Rotr => (x as i32).rotate_right(y as u32 & 31),
                _ => reference(x as i32 as i64, y as i32 as i64) as i32,
            };
            assert_eq!((op, x, y, g()), (op, x, y, want));
        }
    }
    for cc in [
        IntCC::Eq,
        IntCC::Ne,
        IntCC::Slt,
        IntCC::Ult,
        IntCC::Sge,
        IntCC::Ugt,
    ] {
        for (x, y) in pairs {
            let f = jit!(&mut m, fn() -> i8, &[], &[I8], |b, _| {
                let (cx, cy) = (b.ins().iconst(I64, x), b.ins().iconst(I64, y));
                let r = b.ins().icmp(cc, cx, cy);
                b.ins().return_(&[r]);
            });
            let want = match cc {
                IntCC::Eq => x == y,
                IntCC::Ne => x != y,
                IntCC::Slt => x < y,
                IntCC::Ult => (x as u64) < (y as u64),
                IntCC::Sge => x >= y,
                _ => (x as u64) > (y as u64),
            };
            assert_eq!((cc, x, y, f()), (cc, x, y, want as i8));
        }
    }
}

/// A zeroed slot whose first write in the entry block covers only part of it:
/// the rest must still read as zero.
#[test]
fn zeroed_slot_written_in_part_first() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let ss = b.func.create_zeroed_stack_slot(8);
        let byte = b.ins().ireduce(I8, p[0]);
        b.ins().stack_store(byte, ss, 0);
        let all = b.ins().stack_load(I64, ss, 0);
        b.ins().return_(&[all]);
    });
    for x in [0x1234_5678_9abc_deffi64, -1, 0x42] {
        assert_eq!((x, f(x)), (x, x & 0xff));
    }
}

/// A poll reads exactly one byte. When the edge also passes that byte, its
/// full value must still be available, including bits other than the low bit.
#[test]
fn byte_poll_and_edge_argument() {
    for pass in [false, true] {
        let mut m = Module::new();
        let (id, func) = build(&mut m, "poll", &[I64], &[I64], |b, p| {
            let yes = b.create_block();
            let no = b.create_block();
            let arg = b.append_block_param(yes, I64);
            let one = b.ins().iconst(I64, 1);
            b.set_srcloc(thinjit::SourceLoc::new(1));
            let x = b.ins().uload8(I64, p[0], 1);
            b.set_srcloc(thinjit::SourceLoc::new(2));
            b.ins().brif(x, yes, &[if pass { x } else { one }], no, &[]);
            b.switch_to_block(no);
            let zero = b.ins().iconst(I64, 0);
            b.ins().return_(&[zero]);
            b.switch_to_block(yes);
            b.ins().return_(&[arg]);
        });
        let code = m.define_function(id, &func).unwrap();
        if cfg!(target_arch = "x86_64") && !pass {
            // cmp byte ptr [base + 1], 0 at the load's source location.
            let span = code.srclocs().iter().find(|s| s.loc.bits() == 1).unwrap();
            let bytes = &code.code()[span.start as usize..span.end as usize];
            assert!(
                bytes
                    .windows(4)
                    .any(|w| w[0] == 0x80 && w[1] & 0xf8 == 0x78 && w[2..] == [1, 0])
            );
        }
        m.finalize().unwrap();
        // SAFETY: the module owns the code throughout, the signature matches,
        // and the pointer passed below addresses a live array with byte 1.
        let poll: thinjit::system_v!(extern "C" fn(i64) -> i64) =
            unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
        for x in 0..=u8::MAX {
            let mut data = [0xffu8; 16];
            data[1] = x;
            let want = if pass {
                i64::from(x)
            } else {
                i64::from(x != 0)
            };
            assert_eq!((pass, x, poll(data.as_ptr() as i64)), (pass, x, want));
        }
    }
}

/// A branch after an empty jump may reuse a comparison. With a back edge
/// the second visit sees flags from a different comparison.
#[test]
fn flags_through_an_empty_jump() {
    for back in [false, true] {
        let mut m = Module::new();
        let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
            let test = b.create_block();
            let negative = b.create_block();
            let done = b.create_block();
            let result = b.append_block_param(done, I64);
            let count = b.declare_var(I64);
            let neg = b.ins().icmp_imm(IntCC::Slt, p[0], 0);
            b.ins().jump(test, &[]);
            b.switch_to_block(test);
            b.ins().brif(neg, negative, &[], done, &[p[0]]);
            b.switch_to_block(negative);
            let old = b.use_var(count);
            let n = b.ins().iadd_imm(old, 1);
            b.def_var(count, n);
            if back {
                let again = b.ins().icmp_imm(IntCC::Eq, n, 1);
                b.ins().brif(again, test, &[], done, &[n]);
            } else {
                b.ins().jump(done, &[n]);
            }
            b.switch_to_block(done);
            b.ins().return_(&[result]);
        });
        for x in [i64::MIN, -9, 0, 3, i64::MAX] {
            let want = if x < 0 { 1 + i64::from(back) } else { x };
            assert_eq!((back, x, f(x)), (back, x, want));
        }
    }
}

/// `x & c` compared with 0, which compiles to `test`, at 32 and 64 bits.
#[test]
fn bit_tests() {
    let mut m = Module::new();
    let xs = [
        0i64,
        1,
        2,
        3,
        0x80,
        0x100,
        1 << 31,
        1 << 32,
        (1 << 33) + 1,
        -1,
        i64::MIN,
    ];
    for mask in [1i64, -2, 0x80, 0xff, 0x100, i32::MIN as i64, -1] {
        for cc in [IntCC::Eq, IntCC::Ne] {
            let f = jit!(&mut m, fn(i64) -> i8, &[I64], &[I8], |b, p| {
                let t = b.ins().band_imm(p[0], mask);
                let r = b.ins().icmp_imm(cc, t, 0);
                b.ins().return_(&[r]);
            });
            let g = jit!(&mut m, fn(i32) -> i8, &[I32], &[I8], |b, p| {
                let t = b.ins().band_imm(p[0], mask);
                let r = b.ins().icmp_imm(cc, t, 0);
                b.ins().return_(&[r]);
            });
            for x in xs {
                let want = ((x & mask) == 0) == (cc == IntCC::Eq);
                assert_eq!((mask, cc, x, f(x)), (mask, cc, x, want as i8));
                let x32 = x as i32;
                let want = ((x32 & mask as i32) == 0) == (cc == IntCC::Eq);
                assert_eq!((mask, cc, x32, g(x32)), (mask, cc, x32, want as i8));
            }
        }
    }
}

/// The low 8 and 16 bits, with `x` read afterwards or not: `movzx` on x86-64.
#[test]
fn low_bytes() {
    let mut m = Module::new();
    for (mask, again) in [(0xff, false), (0xff, true), (0xffff, false), (0xffff, true)] {
        let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
            let low = b.ins().band_imm(p[0], mask);
            let twice = b.ins().imul(low, low);
            let r = match again {
                true => b.ins().bxor(twice, p[0]),
                false => twice,
            };
            b.ins().return_(&[r]);
        });
        let g = jit!(&mut m, fn(i32) -> i32, &[I32], &[I32], |b, p| {
            let low = b.ins().band_imm(p[0], mask);
            let sum = b.ins().iadd(low, p[0]);
            b.ins().return_(&[sum]);
        });
        for x in [
            0,
            1,
            0x80,
            0xff,
            0x100,
            0xffff,
            0x1_0000,
            -1,
            i64::MIN,
            0x1234_5678_9abc_def0,
        ] {
            let low = x & mask;
            let want = (low * low) ^ if again { x } else { 0 };
            assert_eq!((mask, x, f(x)), (mask, x, want));
            let y = x as i32;
            assert_eq!(
                (mask, y, g(y)),
                (mask, y, (y & mask as i32).wrapping_add(y))
            );
        }
    }
}

/// `(x >> n) & 1`, tested by a branch, by a compare with 0 or kept as a value,
/// with the shift's result read elsewhere or not, and with either operand a
/// constant or both the same: `bt` on x86-64. `n` counts modulo the width.
#[test]
fn a_bit_at_a_variable_place() {
    let mut m = Module::new();
    for ty in [I64, I32] {
        for shape in 0..8 {
            let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
                let of = |b: &mut thinjit::FunctionBuilder, v| match ty {
                    I32 => b.ins().ireduce(I32, v),
                    _ => v,
                };
                let (x, n) = (of(b, p[0]), of(b, p[1]));
                let (x, n) = match shape {
                    5 => (b.ins().iconst(ty, 0x5a5a_1234), n),
                    6 => (x, x),
                    // Made just before, in `rax`.
                    7 => (x, b.ins().iadd(n, x)),
                    _ => (x, n),
                };
                let s = b.ins().ushr(x, n);
                let t = b.ins().band_imm(s, 1);
                let (yes, no, end) = (b.create_block(), b.create_block(), b.create_block());
                let r = b.append_block_param(end, I64);
                let wide = |b: &mut thinjit::FunctionBuilder, v| match ty {
                    I32 => b.ins().uextend(I64, v),
                    _ => v,
                };
                match shape {
                    1 => {
                        let c = b.ins().icmp_imm(IntCC::Eq, t, 0);
                        b.ins().brif(c, no, &[], yes, &[]);
                    }
                    2 => {
                        let c = b.ins().icmp_imm(IntCC::Ne, t, 0);
                        b.ins().brif(c, yes, &[], no, &[]);
                    }
                    _ => {
                        b.ins().brif(t, yes, &[], no, &[]);
                    }
                }
                b.switch_to_block(yes);
                let one = match shape {
                    // The shift's result, and the bit, read again.
                    3 => wide(b, s),
                    4 => wide(b, t),
                    _ => b.ins().iconst(I64, 1),
                };
                b.ins().jump(end, &[one]);
                b.switch_to_block(no);
                let zero = b.ins().iconst(I64, 0);
                b.ins().jump(end, &[zero]);
                b.switch_to_block(end);
                b.ins().return_(&[r]);
            });
            let shift = |x: i64, n: i64| match ty {
                I32 => i64::from((x as u32).wrapping_shr(n as u32)),
                _ => (x as u64).wrapping_shr(n as u32) as i64,
            };
            for x in [0, 1, -1, i64::MIN, 0x8000_0001, 0x1234_5678_9abc_def0] {
                for n in [0, 1, 4, 31, 32, 33, 63, 64, 100, -1] {
                    let s = match shape {
                        5 => shift(0x5a5a_1234, n),
                        6 => shift(x, x),
                        7 => shift(x, n.wrapping_add(x)),
                        _ => shift(x, n),
                    };
                    let want = match shape {
                        3 if s & 1 != 0 => s,
                        _ => s & 1,
                    };
                    assert_eq!((ty, shape, x, n, f(x, n)), (ty, shape, x, n, want));
                }
            }
        }
    }
}

/// A loop that goes through a block laid out after the rest, with values
/// live around the loop and one defined before it and read after.
#[test]
fn a_loop_through_a_block_laid_out_last() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let head = b.create_block();
        let rare = b.create_block();
        let usual = b.create_block();
        let join = b.create_block();
        let exit = b.create_block();
        let i = b.append_block_param(head, I64);
        let acc = b.append_block_param(head, I64);
        let s = b.append_block_param(join, I64);
        let k = b.ins().imul_imm(p[1], 3);
        let zero = b.ins().iconst(I64, 0);
        b.ins().jump(head, &[zero, zero]);
        b.switch_to_block(head);
        let r = b.ins().urem(i, k);
        let is_rare = b.ins().icmp_imm(IntCC::Eq, r, 0);
        b.ins().brif(is_rare, rare, &[], usual, &[]);
        b.switch_to_block(usual);
        let a = b.ins().iadd(acc, i);
        b.ins().jump(join, &[a]);
        b.switch_to_block(join);
        let i2 = b.ins().iadd_imm(i, 1);
        let more = b.ins().icmp(IntCC::Slt, i2, p[0]);
        b.ins().brif(more, head, &[i2, s], exit, &[]);
        b.switch_to_block(exit);
        let out = b.ins().imul(s, k);
        b.ins().return_(&[out]);
        // Laid out last, after the loop's exit.
        b.switch_to_block(rare);
        let a = b.ins().iadd(acc, k);
        b.ins().jump(join, &[a]);
    });
    for (n, c) in [(1, 1), (10, 1), (100, 7), (1000, 2)] {
        let k = c * 3;
        let mut acc = 0i64;
        for i in 0..n {
            acc += if i % k == 0 { k } else { i };
        }
        assert_eq!((n, c, f(n, c)), (n, c, acc * k));
    }
}

/// A value defined in a block laid out last and used in a block laid out
/// before it, where temporaries want registers: the layout does not put
/// dominators first, and the value must be live from that earlier block.
#[test]
fn a_value_used_in_a_block_laid_out_before_its_definition() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let make = b.create_block();
        let uses = b.create_block();
        b.ins().jump(make, &[]);
        b.switch_to_block(uses);
        // Laid out before `make`, though it runs after.
        let mut acc = b.ins().iadd_imm(p[1], 1);
        let mut ts = Vec::new();
        for k in 0..6 {
            let t = b.ins().imul_imm(acc, 3 + k);
            ts.push(t);
            acc = b.ins().iadd(acc, t);
        }
        b.switch_to_block(make);
        let v = b.ins().imul_imm(p[0], 7);
        let w = b.ins().iadd_imm(p[0], 5);
        b.ins().jump(uses, &[]);
        b.switch_to_block(uses);
        let s = b.ins().iadd(acc, v);
        let s = b.ins().imul(s, w);
        b.ins().return_(&[s]);
    });
    for (x, y) in [(1i64, 2i64), (-5, 100), (1 << 40, 3)] {
        let mut acc = y.wrapping_add(1);
        for k in 0..6 {
            let t = acc.wrapping_mul(3 + k);
            acc = acc.wrapping_add(t);
        }
        let want = acc
            .wrapping_add(x.wrapping_mul(7))
            .wrapping_mul(x.wrapping_add(5));
        assert_eq!((x, y, f(x, y)), (x, y, want));
    }
}

/// An unreachable block laid out before `uses` that jumps to `uses` must not
/// fool the dominance-order check when `make` (laid out after `uses`) actually
/// dominates `uses`.
#[test]
fn unreachable_block_does_not_break_dom_order() {
    thinjit::system_v! {
        extern "C" fn clobber(x: i64) -> i64 {
            x.wrapping_mul(17) ^ 0x5555
        }
    }
    let mut m = Module::new();
    let ext = m.declare_extern(
        "clobber",
        Signature::new(&[I64], &[I64]),
        clobber as *const u8,
    );
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let dead = b.create_block();
        let make = b.create_block();
        let uses = b.create_block();
        let ext = b.import_function(ext, Signature::new(&[I64], &[I64]));
        b.ins().jump(make, &[]);
        // Unreachable block laid out before `uses`, jumping to `uses`.
        b.switch_to_block(dead);
        b.ins().jump(uses, &[]);
        // Laid out before `make`, though `make` dominates it.
        b.switch_to_block(uses);
        let c = b.ins().call(ext, &[p[1]]);
        let mut acc = b.inst_results(c)[0];
        for k in 0..6 {
            let t = b.ins().imul_imm(acc, 3 + k);
            acc = b.ins().iadd(acc, t);
        }
        b.switch_to_block(make);
        let v = b.ins().imul_imm(p[0], 7);
        let w = b.ins().iadd_imm(p[0], 5);
        b.ins().jump(uses, &[]);
        b.switch_to_block(uses);
        let s = b.ins().iadd(acc, v);
        let s = b.ins().imul(s, w);
        b.ins().return_(&[s]);
    });
    for (x, y) in [(1i64, 2i64), (-5, 100), (1 << 40, 3)] {
        let mut acc = clobber(y);
        for k in 0..6 {
            let t = acc.wrapping_mul(3 + k);
            acc = acc.wrapping_add(t);
        }
        let want = acc
            .wrapping_add(x.wrapping_mul(7))
            .wrapping_mul(x.wrapping_add(5));
        assert_eq!((x, y, f(x, y)), (x, y, want));
    }
}

/// An unreachable block does not make the allocator widen every value over
/// every loop: a loop through twelve blocks, each defining a value the next
/// one reads, needs no more frame with an unreachable block than without.
/// (Widened over the loop, the twelve values would all be live at once, and
/// some would go to the frame.)
/// A cold block's code goes after the hot blocks laid out after it, but its
/// values are placed by the layout as built: the positions its code is
/// emitted with must be the layout's. Many values live over different
/// distances in the cold block, before hot blocks of every length.
#[test]
fn a_cold_block_laid_out_before_hot_ones() {
    let mut got = Vec::new();
    let mut want = Vec::new();
    for hot_len in 0..=40i64 {
        let mut m = Module::new();
        let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
            let (cold, hot) = (b.create_block(), b.create_block());
            b.set_cold_block(cold);
            let neg = b.ins().icmp_imm(IntCC::Slt, p[0], 0);
            b.ins().brif(neg, cold, &[], hot, &[]);
            b.switch_to_block(cold);
            let vs: Vec<Value> = (0..24).map(|k| b.ins().iadd_imm(p[0], k * 7 + 1)).collect();
            // Read in reverse: each lives a different distance.
            let mut s = b.ins().iconst(I64, 0);
            for &v in vs.iter().rev() {
                s = b.ins().iadd(s, v);
            }
            b.ins().return_(&[s]);
            b.switch_to_block(hot);
            let mut x = p[0];
            for _ in 0..hot_len {
                x = b.ins().iadd_imm(x, 3);
            }
            b.ins().return_(&[x]);
        });
        for x in [-5i64, -1, 4] {
            got.push((hot_len, x, f(x)));
            want.push((
                hot_len,
                x,
                if x < 0 {
                    24 * x + 1956
                } else {
                    x + 3 * hot_len
                },
            ));
        }
    }
    assert_eq!(got, want);
}

#[test]
fn an_unreachable_block_costs_no_registers() {
    use thinjit::Compiler;
    fn build(dead: bool) -> Function {
        let sig = Signature::new(&[I64], &[I64]);
        let mut func = Function::new("f", sig);
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        let head = b.create_block();
        let i = b.append_block_param(head, I64);
        let blocks: Vec<_> = (0..12).map(|_| b.create_block()).collect();
        let out = b.create_block();
        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        b.ins().jump(head, &[x]);
        if dead {
            let d = b.create_block();
            b.switch_to_block(d);
            b.ins().jump(blocks[3], &[]);
        }
        b.switch_to_block(head);
        let mut t = b.ins().iadd_imm(i, 1);
        b.ins().jump(blocks[0], &[]);
        for (k, &blk) in blocks.iter().enumerate() {
            b.switch_to_block(blk);
            t = b.ins().imul_imm(t, 3 + k as i64);
            if k + 1 < blocks.len() {
                b.ins().jump(blocks[k + 1], &[]);
            }
        }
        let next = b.ins().iadd_imm(i, -1);
        let more = b.ins().icmp_imm(IntCC::Sgt, next, 0);
        b.ins().brif(more, head, &[next], out, &[]);
        b.switch_to_block(out);
        let r = b.ins().iadd(t, i);
        b.ins().return_(&[r]);
        func
    }
    let frames = [false, true].map(|dead| {
        let code = Compiler::new().compile(&build(dead)).unwrap();
        code.frame_size()
    });
    assert_eq!(frames[1], frames[0]);
}

#[test]
fn pin_param_validation_and_unused() {
    // Out-of-bounds pinned parameter fails verification.
    let mut f = Function::new("oob", Signature::new(&[I64], &[I64]));
    let mut b = FunctionBuilder::new(&mut f);
    let e = b.create_block();
    b.append_block_params_for_function_params(e);
    b.pin_param(1);
    b.switch_to_block(e);
    let x = b.block_params(e)[0];
    b.ins().return_(&[x]);
    let err = thinjit::verify(&f).unwrap_err();
    assert!(err.contains("pinned parameter 1 is out of range"), "{err}");

    // Float pinned parameter fails verification.
    let mut f = Function::new("flt", Signature::new(&[F64], &[F64]));
    let mut b = FunctionBuilder::new(&mut f);
    let e = b.create_block();
    b.append_block_params_for_function_params(e);
    b.pin_param(0);
    b.switch_to_block(e);
    let x = b.block_params(e)[0];
    b.ins().return_(&[x]);
    let err = thinjit::verify(&f).unwrap_err();
    assert!(err.contains("expected an integer"), "{err}");

    // Unused pinned integer parameter compiles and runs cleanly.
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        b.pin_param(0);
        b.ins().return_(&[p[1]]);
    });
    assert_eq!(f(10, 42), 42);
}

#[test]
fn oversized_stack_frame_returns_unsupported() {
    let mut f = Function::new("huge", Signature::new(&[], &[]));
    let mut b = FunctionBuilder::new(&mut f);
    let e = b.create_block();
    b.switch_to_block(e);
    let ss = b.create_stack_slot(i32::MAX as u32);
    let at = b.ins().stack_addr(ss, 0);
    b.ins().store(at, at, 0);
    b.ins().return_(&[]);
    let err = thinjit::Compiler::new().compile(&f).unwrap_err();
    assert!(matches!(err, thinjit::Error::Unsupported(_)), "{err}");
}

/// A frame larger than a page whose far end is used first, in a thread whose
/// stack nothing has used so far down. Windows maps a stack a page at a time, as
/// the page below the lowest one touched is reached.
#[test]
fn large_frames_reach_their_far_end() {
    for conv in [CallConv::SystemV, CallConv::Internal] {
        for bytes in [4080, 4096, 8192, 20_000, 36_864, 40_000, 400_000u32] {
            let mut m = Module::new();
            let sig = Signature::new(&[I64], &[I64]).with_call_conv(conv);
            let big = m.declare_function("big", sig.clone());
            let mut func = Function::new("big", sig.clone());
            let mut b = FunctionBuilder::new(&mut func);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let x = b.block_params(entry)[0];
            let slot = b.create_stack_slot(bytes);
            let at = b.ins().stack_addr(slot, 0);
            b.ins().store(x, at, 0);
            let end = b.ins().stack_addr(slot, bytes as i32 - 8);
            b.ins().store(at, end, 0);
            let (r, e) = (b.ins().load(I64, at, 0), b.ins().load(I64, end, 0));
            let same = b.ins().icmp(IntCC::Eq, e, at);
            let none = b.ins().iconst(I64, 0);
            let r = b.ins().select(same, r, none);
            b.ins().return_(&[r]);
            b.finalize();
            m.define_function(big, &func).unwrap();
            let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
                let big = b.import_function(big, sig.clone());
                let c = b.ins().call(big, &[p[0]]);
                let r = b.inst_results(c)[0];
                b.ins().return_(&[r]);
            });
            let got = std::thread::Builder::new()
                .stack_size(1 << 20)
                .spawn(move || f(42))
                .unwrap()
                .join()
                .unwrap();
            assert_eq!((conv, bytes, got), (conv, bytes, 42));
        }
    }
}

/// Calls of functions with Windows' convention: arguments of both kinds by
/// their place among all, and some on the stack, from wherever they are.
#[cfg(target_arch = "x86_64")]
#[test]
fn win64_calls() {
    type Args = (i64, f64, i64, f64, f64, i64, f64, i64);
    /// Each argument counts differently, and the callee uses the room above its
    /// return address as it likes.
    fn mixed((a, b, c, d, e, f, g, h): Args) -> i64 {
        let ints = [a, c, f, h].into_iter().zip([3, 5, 7, 11]);
        let floats = [b, d, e, g].into_iter().zip([13, 17, 19, 23]);
        ints.map(|(x, k)| x.wrapping_mul(k)).sum::<i64>()
            + floats.map(|(x, k)| x as i64 * k).sum::<i64>()
    }
    #[allow(clippy::too_many_arguments)]
    extern "win64" fn eight(a: i64, b: f64, c: i64, d: f64, e: f64, f: i64, g: f64, h: i64) -> i64 {
        mixed((a, b, c, d, e, f, g, h))
    }
    extern "win64" fn two(a: f64, b: i64) -> f64 {
        a * 2.0 + b as f64
    }
    const TYPES: [Type; 8] = [I64, F64, I64, F64, F64, I64, F64, I64];
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut below = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 20) % n
    };
    let (ints, floats) = ([1000i64, -2, 30], [4.0f64, -50.0, 6.0]);
    for case in 0..600 {
        let conv = [CallConv::SystemV, CallConv::Internal][below(2) as usize];
        let mut m = Module::new();
        let sig = Signature::new(&TYPES, &[I64]).with_call_conv(CallConv::Win64);
        let sig2 = Signature::new(&[F64, I64], &[F64]).with_call_conv(CallConv::Win64);
        let eight_id = m.declare_extern("eight", sig.clone(), eight as *const u8);
        let two_id = m.declare_extern("two", sig2.clone(), two as *const u8);
        let params = [I64, I64, I64, F64, F64, F64];
        let own = Signature::new(&params, &[I64]).with_call_conv(conv);
        let inner = m.declare_function("inner", own.clone());
        let mut func = Function::new("inner", own.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let p = b.block_params(entry).to_vec();
        // What is known to be in each value.
        let mut known: Vec<(Value, i64)> = Vec::new();
        for k in 0..3 {
            known.push((p[k], ints[k]));
            known.push((p[k + 3], floats[k] as i64));
        }
        if below(2) == 0 {
            // Values from before a call, and its result.
            let two = b.import_function(two_id, sig2);
            let c = b.ins().call(two, &[p[4], p[0]]);
            known.push((b.inst_results(c)[0], 900));
        }
        let callee = b.ins().iconst(I64, !(eight as *const () as i64));
        let callee = b.ins().bnot(callee);
        let mut args = Vec::new();
        for t in TYPES {
            let all = known.iter().copied();
            let same: Vec<_> = all.filter(|&(v, _)| b.func.value_type(v) == t).collect();
            let (v, x) = same[below(same.len() as u64) as usize];
            let new = match (t, below(4)) {
                (_, 0) => (v, x),
                (F64, 1) => {
                    let c = b.ins().f64const(77.0);
                    (c, 77)
                }
                (F64, _) => (b.ins().fadd(v, v), x + x),
                (_, 1) => (b.ins().iconst(I64, -9), -9),
                _ => (b.ins().iadd_imm(v, 1), x + 1),
            };
            known.push(new);
            args.push(new);
        }
        let values: Vec<Value> = args.iter().map(|a| a.0).collect();
        let r = match below(3) {
            0 => {
                let f = b.import_function(eight_id, sig);
                let c = b.ins().call(f, &values);
                b.inst_results(c)[0]
            }
            1 => {
                let s = b.import_signature(sig);
                let c = b.ins().call_indirect(s, callee, &values);
                b.inst_results(c)[0]
            }
            _ => {
                let f = b.import_function(eight_id, sig);
                let (next, pad) = (b.create_block(), b.create_block());
                let r = b.append_block_param(next, I64);
                b.ins().try_call(f, &values, next, &[], pad, &[]);
                b.switch_to_block(pad);
                b.ins().trap();
                b.switch_to_block(next);
                r
            }
        };
        // Everything again after the call, which must have kept it.
        let mut sum = r;
        let mut want = 0;
        for &(v, x) in &known {
            let v = match b.func.value_type(v) {
                F64 => b.ins().fcvt_to_sint(I64, v),
                _ => v,
            };
            sum = b.ins().imul_imm(sum, 3);
            sum = b.ins().iadd(sum, v);
            want = (want * 3i64).wrapping_add(x);
        }
        b.ins().return_(&[sum]);
        b.finalize();
        m.define_function(inner, &func)
            .unwrap_or_else(|e| panic!("{e}\n{func}"));
        let f = jit!(
            &mut m,
            fn(i64, i64, i64, f64, f64, f64) -> i64,
            &params,
            &[I64],
            |b, p| {
                let inner = b.import_function(inner, own);
                let c = b.ins().call(inner, p);
                let r = b.inst_results(c)[0];
                b.ins().return_(&[r]);
            }
        );
        let a: Vec<i64> = args.iter().map(|a| a.1).collect();
        let result = mixed((
            a[0],
            a[1] as f64,
            a[2],
            a[3] as f64,
            a[4] as f64,
            a[5],
            a[6] as f64,
            a[7],
        ));
        let want = want + result * 3i64.pow(known.len() as u32);
        let got = f(ints[0], ints[1], ints[2], floats[0], floats[1], floats[2]);
        assert_eq!((case, got), (case, want), "{func}");
    }
}

/// Only calls have Windows' convention, and only on x86-64.
#[test]
fn other_uses_of_win64_return_unsupported() {
    let plain = Signature::new(&[I64], &[I64]);
    let win64 = plain.clone().with_call_conv(CallConv::Win64);
    for own in [&win64, &plain] {
        let mut m = Module::new();
        let callee = m.declare_extern("callee", win64.clone(), std::ptr::null());
        let mut func = Function::new("f", own.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        let callee = b.import_function(callee, win64.clone());
        let c = b.ins().call(callee, &[x]);
        let r = b.inst_results(c)[0];
        b.ins().return_(&[r]);
        b.finalize();
        let got = thinjit::Compiler::new().compile(&func);
        let unsupported = matches!(got, Err(thinjit::Error::Unsupported(_)));
        let want = own.call_conv == CallConv::Win64 || cfg!(target_arch = "aarch64");
        assert_eq!((own, unsupported), (own, want));
    }
}

#[test]
fn a_call_with_too_many_arguments_returns_unsupported() {
    // Nine integer arguments: more than either target passes in registers.
    let mut m = Module::new();
    let sig = Signature::new(&[I64; 9], &[I64]);
    let callee = m.declare_function("callee", sig.clone());
    let (_, func) = build(&mut m, "f", &[I64], &[I64], |b, p| {
        let fr = b.import_function(callee, sig.clone());
        let args = [p[0]; 9];
        let c = b.ins().call(fr, &args);
        let r = b.inst_results(c)[0];
        b.ins().return_(&[r]);
    });
    let err = thinjit::Compiler::new().compile(&func).unwrap_err();
    assert!(matches!(err, thinjit::Error::Unsupported(_)), "{err}");
}

#[test]
fn max_register_arguments_int_and_float() {
    thinjit::system_v! {
        extern "C" fn combine(
            i0: i64,
            i1: i64,
            i2: i64,
            i3: i64,
            i4: i64,
            i5: i64,
            f0: f64,
            f1: f64,
            f2: f64,
            f3: f64,
            f4: f64,
            f5: f64,
            f6: f64,
            f7: f64,
        ) -> f64 {
            (i0 + i1 * 2 + i2 * 3 + i3 * 4 + i4 * 5 + i5 * 6) as f64
                + f0
                + f1 * 2.0
                + f2 * 3.0
                + f3 * 4.0
                + f4 * 5.0
                + f5 * 6.0
                + f6 * 7.0
                + f7 * 8.0
        }
    }
    let sig = Signature::new(
        &[
            I64, I64, I64, I64, I64, I64, F64, F64, F64, F64, F64, F64, F64, F64,
        ],
        &[F64],
    );
    let mut m = Module::new();
    let ext = m.declare_extern("combine", sig.clone(), combine as *const u8);
    let id = m.declare_function("call_combine", sig.clone());
    let mut func = Function::new("call_combine", sig.clone());
    let mut b = FunctionBuilder::new(&mut func);
    let e = b.create_block();
    b.append_block_params_for_function_params(e);
    b.switch_to_block(e);
    let p: Vec<Value> = b.block_params(e).to_vec();
    let fref = b.import_function(ext, sig);
    // Rotate integer and float arguments to exercise parameter & call_args moves.
    let c = b.ins().call(
        fref,
        &[
            p[1], p[2], p[3], p[4], p[5], p[0], p[7], p[8], p[9], p[10], p[11], p[12], p[13], p[6],
        ],
    );
    let r = b.inst_results(c)[0];
    b.ins().return_(&[r]);
    m.define_function(id, &func).unwrap();
    m.finalize().unwrap();
    // SAFETY: `call_combine` was finalized with this signature and `m` outlives the call.
    let f: thinjit::system_v!(
        extern "C" fn(i64, i64, i64, i64, i64, i64, f64, f64, f64, f64, f64, f64, f64, f64) -> f64
    ) = unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    let got = f(1, 2, 3, 4, 5, 6, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5, 8.5);
    let want = combine(2, 3, 4, 5, 6, 1, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5, 8.5, 1.5);
    assert_eq!(got, want);
}

#[test]
fn scaled_index_and_offset_address_folding() {
    let mut m = Module::new();
    // arr[i] = arr[i - 1] + arr[i + 1] via `ishl 3` + `iadd` + `load`/`store`.
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let off = b.ins().ishl_imm(p[1], 3);
        let addr1 = b.ins().iadd(p[0], off);
        let a = b.ins().load(I64, addr1, -8);
        let off2 = b.ins().imul_imm(p[1], 8);
        let addr2 = b.ins().iadd(p[0], off2);
        let c = b.ins().load(I64, addr2, 8);
        let sum = b.ins().iadd(a, c);
        let off3 = b.ins().ishl_imm(p[1], 3);
        let addr3 = b.ins().iadd(p[0], off3);
        b.ins().store(sum, addr3, 0);
        // Constant offset folding: `(p[0] + 16) + 8` -> `p[0] + 24`.
        let p16 = b.ins().iadd_imm(p[0], 16);
        let v = b.ins().load(I64, p16, 8);
        b.ins().return_(&[v]);
    });
    let mut arr = [10i64, 20, 30, 40, 50];
    let got = f(arr.as_mut_ptr() as i64, 3);
    assert_eq!(arr[3], 80);
    assert_eq!(got, 80);
}

#[test]
fn internal_calling_convention() {
    let mut m = Module::new();
    let internal_sig = Signature::new(&[I64, I64], &[I64]).with_call_conv(CallConv::Internal);
    let fib_id = m.declare_function("fib_internal", internal_sig.clone());

    // Recursive `fib_internal(ctx, n) = fib(n) + ctx` with `pin_param(0)` and
    // a hot variable (promoted to `r15`), called with `CallConv::Internal`.
    let mut fib_fn = Function::new("fib_internal", internal_sig.clone());
    {
        let mut b = FunctionBuilder::new(&mut fib_fn);
        let entry = b.create_block();
        let base = b.create_block();
        let rec = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.pin_param(0);
        b.switch_to_block(entry);
        let (ctx, n) = (b.block_params(entry)[0], b.block_params(entry)[1]);
        let v = b.declare_var(I64);
        b.def_var(v, n);
        let v1 = b.use_var(v);
        let v2 = b.use_var(v);
        let _ = b.ins().iadd(v1, v2);
        let v3 = b.use_var(v);
        let two = b.ins().iconst(I64, 2);
        let is_base = b.ins().icmp(IntCC::Slt, v3, two);
        b.ins().brif(is_base, base, &[], rec, &[]);

        b.switch_to_block(base);
        let r = b.ins().iadd(n, ctx);
        b.ins().return_(&[r]);

        b.switch_to_block(rec);
        let self_ref = b.import_function(fib_id, internal_sig.clone());
        let n1 = b.ins().iadd_imm(n, -1);
        let c1 = b.ins().call(self_ref, &[ctx, n1]);
        let r1 = b.inst_results(c1)[0];
        let vn = b.use_var(v);
        let n2 = b.ins().iadd_imm(vn, -2);
        let c2 = b.ins().call(self_ref, &[ctx, n2]);
        let r2 = b.inst_results(c2)[0];
        let sum = b.ins().iadd(r1, r2);
        let out = b.ins().isub(sum, ctx);
        b.ins().return_(&[out]);
    }
    m.define_function(fib_id, &fib_fn).unwrap();

    // SystemV wrapper called from Rust, calling `fib_internal`.
    let wrapper_sig = Signature::new(&[I64, I64], &[I64]);
    let wrap_id = m.declare_function("wrap", wrapper_sig.clone());
    let mut wrap_fn = Function::new("wrap", wrapper_sig);
    {
        let mut b = FunctionBuilder::new(&mut wrap_fn);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.pin_param(0);
        b.switch_to_block(e);
        let (ctx, n) = (b.block_params(e)[0], b.block_params(e)[1]);
        let fref = b.import_function(fib_id, internal_sig);
        let c = b.ins().call(fref, &[ctx, n]);
        let r = b.inst_results(c)[0];
        // Also check `ctx` (pinned in `rbx`) survived the internal call.
        let total = b.ins().iadd(r, ctx);
        b.ins().return_(&[total]);
    }
    m.define_function(wrap_id, &wrap_fn).unwrap();
    m.finalize().unwrap();

    // SAFETY: `wrap` is SystemV `(i64, i64) -> i64` and `m` outlives the call.
    let wrap: thinjit::system_v!(extern "C" fn(i64, i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(wrap_id).unwrap()) };
    fn fib(n: i64) -> i64 {
        if n < 2 { n } else { fib(n - 1) + fib(n - 2) }
    }
    for (ctx, n) in [(7, 0), (7, 1), (10, 5), (-3, 10), (42, 12)] {
        // fib_internal(ctx, n) = fib(n) + ctx; wrap adds ctx again.
        assert_eq!((ctx, n, wrap(ctx, n)), (ctx, n, fib(n) + 2 * ctx));
    }
}

/// Blocks that only jump on make no code: a branch to one goes where it leads,
/// and falls through where that is laid out next, so the code is the same with
/// them and without. `empty` gives how many come one after another on each way.
#[test]
#[cfg(target_arch = "x86_64")]
fn empty_blocks_make_no_code() {
    // f(x) = x == 5 ? x + 1 : x * 3, the second on a cold path; or the same
    // of a `br_table` (x == 0).
    let code = |table: bool, empty: usize| {
        let mut f = Function::new("f", Signature::new(&[I64], &[I64]));
        let mut b = FunctionBuilder::new(&mut f);
        let (entry, yes, no) = (b.create_block(), b.create_block(), b.create_block());
        b.set_cold_block(no);
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        let mut ways = [yes, no];
        let mut blocks = Vec::new();
        for way in &mut ways {
            for _ in 0..empty {
                let e = b.create_block();
                blocks.push((e, *way));
                *way = e;
            }
        }
        if table {
            let jt = b.create_jump_table((ways[1], &[]), &[(ways[0], &[])]);
            b.ins().br_table(x, jt);
        } else {
            let c = b.ins().icmp_imm(IntCC::Eq, x, 5);
            b.ins().brif(c, ways[0], &[], ways[1], &[]);
        }
        for (e, to) in blocks {
            b.switch_to_block(e);
            b.ins().jump(to, &[]);
        }
        b.switch_to_block(yes);
        let r = b.ins().iadd_imm(x, 1);
        b.ins().return_(&[r]);
        b.switch_to_block(no);
        let r = b.ins().imul_imm(x, 3);
        b.ins().return_(&[r]);
        b.finalize();
        let mut m = Module::new();
        let id = m.declare_function("f", f.signature.clone());
        m.define_function(id, &f).unwrap();
        m.finalize().unwrap();
        // SAFETY: `f` is `(i64) -> i64`, and `m` outlives the calls.
        let run: thinjit::system_v!(extern "C" fn(i64) -> i64) =
            unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
        let compiled = thinjit::Compiler::new().compile(&f).unwrap();
        let cold = compiled.cold_start().unwrap();
        (compiled.code().to_vec(), cold, [0, 5, 7].map(|x| run(x)))
    };
    for table in [false, true] {
        let (plain, cold, got) = code(table, 0);
        let want = if table { [1, 15, 21] } else { [0, 6, 21] };
        assert_eq!((table, got), (table, want));
        // One branch, to the cold block.
        let jccs = plain
            .windows(2)
            .filter(|w| w[0] == 0x0f && w[1] & 0xf0 == 0x80);
        let jmps = plain.iter().filter(|&&c| c == 0xe9);
        assert_eq!((table, jccs.count(), jmps.count()), (table, 1, 0));
        for empty in 1..4 {
            assert_eq!(
                (table, empty, code(table, empty)),
                (table, empty, (plain.clone(), cold, want))
            );
        }
        // A longer chain is not followed to its end, and still right.
        assert_eq!((table, code(table, 9).2), (table, want));
    }
}

/// Blocks that only jump to one another, in a circle, stay: a loop for ever,
/// compiled and not entered here.
#[test]
fn a_cycle_of_empty_blocks() {
    let mut m = Module::new();
    let (id, f) = build(&mut m, "f", &[I64], &[I64], |b, p| {
        let (one, two, out) = (b.create_block(), b.create_block(), b.create_block());
        b.ins().brif(p[0], out, &[], one, &[]);
        b.switch_to_block(one);
        b.ins().jump(two, &[]);
        b.switch_to_block(two);
        b.ins().jump(one, &[]);
        b.switch_to_block(out);
        b.ins().return_(&[p[0]]);
    });
    m.define_function(id, &f).unwrap();
    m.finalize().unwrap();
    // SAFETY: `f` is `(i64) -> i64`, and `m` outlives the call.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    assert_eq!(f(3), 3);
}

/// A caller of an internal function has its own frame pointer again after the
/// call, whatever the sizes of the two frames, and reads its frame by it; a
/// `SystemV` function gives its caller back its frame pointer.
#[test]
fn the_frame_pointer_after_an_internal_call() {
    for (outer, inner) in [(0, 0), (8, 0), (0, 64), (112, 120), (136, 8), (4096, 5000)] {
        let mut m = Module::new();
        let isig = Signature::new(&[I64], &[I64]).with_call_conv(CallConv::Internal);
        let ids = [
            ("leaf", isig.clone(), inner, None),
            ("middle", isig.clone(), outer, Some(0)),
            ("top", Signature::new(&[I64], &[I64]), outer, Some(1)),
        ]
        .map(|(name, sig, size, callee)| {
            (
                m.declare_function(name, sig.clone()),
                name,
                sig,
                size,
                callee,
            )
        });
        for (id, name, sig, size, callee) in &ids {
            let mut f = Function::new(name, sig.clone());
            let mut b = FunctionBuilder::new(&mut f);
            let e = b.create_block();
            b.append_block_params_for_function_params(e);
            b.switch_to_block(e);
            let x = b.block_params(e)[0];
            let slot = (*size > 0).then(|| b.create_stack_slot(*size));
            if let Some(s) = slot {
                b.ins().stack_store(x, s, 0);
            }
            let mut r = x;
            if let Some(c) = callee {
                let fref = b.import_function(ids[*c].0, isig.clone());
                let before = b.ins().get_frame_pointer();
                let before = b.ins().iadd_imm(before, 0);
                let y = b.ins().iadd_imm(x, 1);
                let call = b.ins().call(fref, &[y]);
                let got = b.inst_results(call)[0];
                let after = b.ins().get_frame_pointer();
                let moved = b.ins().isub(after, before);
                r = b.ins().iadd(got, moved);
            }
            if let Some(s) = slot {
                let kept = b.ins().stack_load(I64, s, 0);
                r = b.ins().iadd(r, kept);
            }
            b.ins().return_(&[r]);
            m.define_function(*id, &f).unwrap();
        }
        m.finalize().unwrap();
        // SAFETY: `top` is SystemV `(i64) -> i64` and `m` outlives the call.
        let top: thinjit::system_v!(extern "C" fn(i64) -> i64) =
            unsafe { std::mem::transmute(m.get_function(ids[2].0).unwrap()) };
        assert_eq!(m.frame_at(0), None);
        assert_eq!(m.frame_at(usize::MAX), None);
        // Each function with a slot adds its own argument.
        let kept = |size, x| if size > 0 { x } else { 0 };
        let want = 12 + kept(inner, 12) + kept(outer, 11) + kept(outer, 10);
        assert_eq!((outer, inner, top(10)), (outer, inner, want));
    }
}

/// `frame_at` finds the function an address is in, among several finalized
/// together and several times. Each starts 16-byte aligned.
#[test]
fn frames_by_address() {
    let mut m = Module::new();
    let mut c = thinjit::Compiler::new();
    let mut all = Vec::new();
    for round in 0..5u32 {
        let first = all.len();
        for k in 0..=round {
            // Frames of different sizes, and code of different lengths.
            let n = round * 8 + k + 1;
            let sig = Signature::new(&[I64], &[I64]);
            let mut f = Function::new("f", sig.clone());
            let mut b = FunctionBuilder::new(&mut f);
            let e = b.create_block();
            b.append_block_params_for_function_params(e);
            b.switch_to_block(e);
            let mut x = b.block_params(e)[0];
            let slot = b.create_stack_slot(n * 64);
            for i in 0..n as i32 {
                b.ins().stack_store(x, slot, i * 8);
                x = b.ins().imul(x, x);
            }
            let at = b.ins().stack_addr(slot, 0);
            let y = b.ins().iadd(x, at);
            b.ins().return_(&[y]);
            let id = m.declare_function(&format!("f{n}"), sig);
            let code = &c.compile(&f).unwrap();
            m.install(id, code).unwrap();
            all.push((id, code.code().len(), n * 64));
        }
        m.finalize().unwrap();
        // Those before are still found.
        for (i, &(id, len, slots)) in all.iter().enumerate() {
            let start = m.get_function(id).unwrap() as usize;
            let size = |at: usize| m.frame_at(at).map(|f| f.size);
            let here = size(start).unwrap();
            assert_eq!((i, start % 16), (i, 0));
            assert!((slots..slots + 64).contains(&here), "{here} {slots}");
            assert_eq!((i, size(start + len - 1)), (i, Some(here)));
            // After it come padding or the next function, with a larger frame.
            assert_ne!((i, size(start + len)), (i, Some(here)));
            if i == first {
                assert_eq!((i, size(start - 1)), (i, None));
            }
        }
    }
}

/// A variable's load used after an internal call, with the variable
/// written again after that use, so that it is dead after the call: the
/// loaded value must not be read from the variable's register, which the
/// callee may clobber (here, with a variable of its own).
#[test]
fn a_variable_loaded_before_an_internal_call_and_used_after() {
    let mut m = Module::new();
    let isig = Signature::new(&[I64, I64], &[I64]).with_call_conv(CallConv::Internal);
    let g_id = m.declare_function("g", isig.clone());
    let mut g = Function::new("g", isig.clone());
    {
        let mut b = FunctionBuilder::new(&mut g);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.switch_to_block(e);
        let y = b.block_params(e)[1];
        let v = b.declare_var(I64);
        let y3 = b.ins().imul_imm(y, 3);
        b.def_var(v, y3);
        let (a, c, d) = (b.use_var(v), b.use_var(v), b.use_var(v));
        let s = b.ins().iadd(a, c);
        let s = b.ins().iadd(s, d);
        b.ins().return_(&[s]);
    }
    m.define_function(g_id, &g).unwrap();
    let f_id = m.declare_function("f", Signature::new(&[I64], &[I64]));
    let mut f = Function::new("f", Signature::new(&[I64], &[I64]));
    {
        let mut b = FunctionBuilder::new(&mut f);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.switch_to_block(e);
        let x = b.block_params(e)[0];
        let w = b.declare_var(I64);
        b.def_var(w, x);
        let a = b.use_var(w);
        let gr = b.import_function(g_id, isig);
        let k = b.ins().iconst(I64, 999);
        let c = b.ins().call(gr, &[x, k]);
        let r = b.inst_results(c)[0];
        let r = b.ins().iadd(a, r);
        b.def_var(w, r);
        let (p, q) = (b.use_var(w), b.use_var(w));
        let s = b.ins().iadd(p, q);
        b.ins().return_(&[s]);
    }
    m.define_function(f_id, &f).unwrap();
    m.finalize().unwrap();
    // SAFETY: `f` is SystemV `(i64) -> i64` and `m` outlives the calls.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(f_id).unwrap()) };
    for x in [0, 5, -40] {
        assert_eq!((x, f(x)), (x, 2 * (x + 9 * 999)));
    }
}

/// A value made before an internal call and stored to a variable after
/// it: the call clobbers the variable's register, so the value must not be
/// computed there.
#[test]
fn a_value_stored_to_a_variable_after_an_internal_call() {
    let mut m = Module::new();
    let isig = Signature::new(&[I64, I64], &[I64]).with_call_conv(CallConv::Internal);
    let g_id = m.declare_function("g", isig.clone());
    let mut g = Function::new("g", isig.clone());
    {
        let mut b = FunctionBuilder::new(&mut g);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.switch_to_block(e);
        let y = b.block_params(e)[1];
        let v = b.declare_var(I64);
        let y3 = b.ins().imul_imm(y, 3);
        b.def_var(v, y3);
        let (a, c, d) = (b.use_var(v), b.use_var(v), b.use_var(v));
        let s = b.ins().iadd(a, c);
        let s = b.ins().iadd(s, d);
        b.ins().return_(&[s]);
    }
    m.define_function(g_id, &g).unwrap();
    let f_id = m.declare_function("f", Signature::new(&[I64], &[I64]));
    let mut f = Function::new("f", Signature::new(&[I64], &[I64]));
    {
        let mut b = FunctionBuilder::new(&mut f);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.switch_to_block(e);
        let x = b.block_params(e)[0];
        let w = b.declare_var(I64);
        b.def_var(w, x);
        let x5 = b.ins().imul_imm(x, 5);
        let gr = b.import_function(g_id, isig);
        let k = b.ins().iconst(I64, 999);
        let c = b.ins().call(gr, &[x, k]);
        let r = b.inst_results(c)[0];
        b.def_var(w, x5);
        let (p, q) = (b.use_var(w), b.use_var(w));
        let s = b.ins().iadd(p, q);
        let s = b.ins().iadd(s, r);
        b.ins().return_(&[s]);
    }
    m.define_function(f_id, &f).unwrap();
    m.finalize().unwrap();
    // SAFETY: `f` is SystemV `(i64) -> i64` and `m` outlives the calls.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(f_id).unwrap()) };
    for x in [0, 5, -40] {
        assert_eq!((x, f(x)), (x, 10 * x + 9 * 999));
    }
}

/// A select between two constants compared with one of them, or with
/// neither, or between equal constants: the comparison is the condition
/// only in the first case.
#[test]
fn comparisons_of_selects_between_constants() {
    let mut m = Module::new();
    for (k1, k2, against, eq) in [
        (1i64, 0i64, 1i64, true),
        (1, 0, 0, true),
        (5, -7, -7, false),
        (5, 5, 5, true),
        (2, 3, 4, false),
    ] {
        let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let cond = b.ins().icmp(IntCC::Slt, p[0], p[1]);
            let a = b.ins().iconst(I64, k1);
            let c = b.ins().iconst(I64, k2);
            let s = b.ins().select(cond, a, c);
            let cc = if eq { IntCC::Eq } else { IntCC::Ne };
            let t = b.ins().icmp_imm(cc, s, against);
            let t = b.ins().uextend(I64, t);
            b.ins().return_(&[t]);
        });
        for (x, y) in [(1i64, 2i64), (2, 1), (3, 3)] {
            let s = if x < y { k1 } else { k2 };
            let want = ((s == against) == eq) as i64;
            assert_eq!(
                (k1, k2, against, eq, x, y, f(x, y)),
                (k1, k2, against, eq, x, y, want)
            );
        }
    }
}

/// A jump whose arguments end there, so that parameters take over their
/// registers, with more parameters than registers: one parameter's register may
/// not go to another while the jump still reads the argument from it.
#[test]
fn parameters_take_over_the_registers_of_arguments() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let next = b.create_block();
        let ps: Vec<Value> = (0..15).map(|_| b.append_block_param(next, I64)).collect();
        let xs: Vec<Value> = (0..14).map(|k| b.ins().imul_imm(p[0], k + 3)).collect();
        let mut args = xs.clone();
        args.push(xs[0]);
        b.ins().jump(next, &args);
        b.switch_to_block(next);
        // The first is read last, so it is the first to lose its register.
        let mut acc = ps[14];
        for &q in ps[..14].iter().rev() {
            let t = b.ins().imul_imm(acc, 31);
            acc = b.ins().bxor(t, q);
        }
        b.ins().return_(&[acc]);
    });
    for x in [1i64, -7, 1 << 40] {
        let mut want = x * 3;
        for k in (0..14).rev() {
            want = want.wrapping_mul(31) ^ x.wrapping_mul(k + 3);
        }
        assert_eq!((x, f(x)), (x, want));
    }
    let g = jit!(&mut m, fn(f64) -> f64, &[F64], &[F64], |b, p| {
        let next = b.create_block();
        let ps: Vec<Value> = (0..11).map(|_| b.append_block_param(next, F64)).collect();
        let xs: Vec<Value> = (0..10)
            .map(|k| {
                let c = b.ins().f64const(f64::from(k) + 2.0);
                b.ins().fmul(p[0], c)
            })
            .collect();
        let mut args = xs.clone();
        args.push(xs[0]);
        b.ins().jump(next, &args);
        b.switch_to_block(next);
        let mut acc = ps[10];
        for &q in ps[..10].iter().rev() {
            let t = b.ins().fadd(acc, acc);
            acc = b.ins().fadd(t, q);
        }
        b.ins().return_(&[acc]);
    });
    let mut want = 3.0 * 2.0;
    for k in (0..10).rev() {
        want = want + want + 3.0 * (f64::from(k) + 2.0);
    }
    assert_eq!(g(3.0), want);
}

/// A branch to one block both ways, its arguments ending there: what one way
/// writes, the other still reads.
#[test]
fn a_branch_to_one_block_both_ways() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let next = b.create_block();
        let x = b.append_block_param(next, I64);
        let y = b.append_block_param(next, I64);
        let c = b.ins().icmp(IntCC::Slt, p[0], p[1]);
        let u = b.ins().imul_imm(p[0], 3);
        let v = b.ins().imul_imm(p[1], 5);
        b.ins().brif(c, next, &[u, v], next, &[v, u]);
        b.switch_to_block(next);
        let t = b.ins().imul_imm(x, 1000);
        let t = b.ins().iadd(t, y);
        b.ins().return_(&[t]);
    });
    assert_eq!((f(2, 7), f(7, 2)), (6035, 10021));
}

/// A loaded variable is read where the variable lives until it is written, and
/// keeps its old value after.
#[test]
fn a_loaded_variable_keeps_its_value() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, f64) -> f64, &[I64, F64], &[F64], |b, p| {
        let v = b.declare_var(I64);
        let w = b.declare_var(F64);
        b.def_var(v, p[0]);
        b.def_var(w, p[1]);
        let (old, old_w) = (b.use_var(v), b.use_var(w));
        let more = b.ins().iadd_imm(old, 10);
        let half = b.ins().fadd(old_w, old_w);
        b.def_var(v, more);
        b.def_var(w, half);
        let (new, new_w) = (b.use_var(v), b.use_var(w));
        let a = b.ins().imul_imm(old, 1000);
        let sum = b.ins().iadd(a, new);
        let sum = b.ins().fcvt_from_sint(F64, sum);
        let d = b.ins().fsub(new_w, old_w);
        let r = b.ins().fadd(sum, d);
        let (again, again_w) = (b.use_var(v), b.use_var(w));
        let again = b.ins().fcvt_from_sint(F64, again);
        let again = b.ins().fadd(again, again_w);
        let r = b.ins().fmul(r, again);
        b.ins().return_(&[r]);
    });
    assert_eq!(f(4, 0.5), (4014.0 + 0.5) * 15.0);
}

/// `x & c` compared with 0, where `x` is a constant from a block laid out later.
#[test]
fn a_constant_tested_before_its_definition() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let make = b.create_block();
        let uses = b.create_block();
        let yes = b.create_block();
        let no = b.create_block();
        b.ins().jump(make, &[]);
        b.switch_to_block(uses);
        b.switch_to_block(make);
        let c = b.ins().iconst(I64, 1);
        b.switch_to_block(uses);
        let t = b.ins().band_imm(c, 1);
        let z = b.ins().icmp_imm(IntCC::Ne, t, 0);
        b.ins().brif(z, yes, &[], no, &[]);
        b.switch_to_block(make);
        b.ins().jump(uses, &[]);
        b.switch_to_block(yes);
        b.ins().return_(&[p[0]]);
        b.switch_to_block(no);
        let n = b.ins().iconst(I64, -1);
        b.ins().return_(&[n]);
    });
    assert_eq!(f(5), 5);
}

/// A bool choosing between two constants 1, 2, 4 or 8 apart, and others: read
/// again after, as a bool and as a number; from the flags alone; and made by
/// comparing floats.
#[test]
fn selects_between_constants() {
    let mut m = Module::new();
    for (k1, k2) in [
        (19i64, 11i64),
        (1, 0),
        (-1, -3),
        (104, 100),
        (11, 19),
        (12, 3),
        (i32::MAX as i64, i32::MIN as i64),
    ] {
        let f = jit!(
            &mut m,
            fn(i64, i64, f64) -> i64,
            &[I64, I64, F64],
            &[I64],
            |b, p| {
                let (a, z) = (b.ins().iconst(I64, k1), b.ins().iconst(I64, k2));
                // A register with every bit in use, free again by the bool.
                let slot = b.create_stack_slot(8);
                let big = b.ins().imul_imm(p[0], 0x0123_4567_89ab_cdef);
                let big = b.ins().bnot(big);
                b.ins().stack_store(big, slot, 0);
                // Read again as a bool by the branch, and as a number.
                let c = b.ins().icmp(IntCC::Slt, p[0], p[1]);
                let s = b.ins().select(c, a, z);
                let n = b.ins().uextend(I64, c);
                let (yes, no, done) = (b.create_block(), b.create_block(), b.create_block());
                let r = b.append_block_param(done, I64);
                b.ins().brif(c, yes, &[], no, &[]);
                b.switch_to_block(yes);
                let t = b.ins().imul_imm(n, 1000);
                b.ins().jump(done, &[t]);
                b.switch_to_block(no);
                b.ins().jump(done, &[n]);
                b.switch_to_block(done);
                // Only in the flags.
                let d = b.ins().icmp(IntCC::Eq, p[0], p[1]);
                let u = b.ins().select(d, a, z);
                // Of floats, where one half of the test is elsewhere in the bool.
                let zero = b.ins().f64const(0.0);
                let e = b.ins().fcmp(FloatCC::Ne, p[2], zero);
                let w = b.ins().select(e, a, z);
                let x = b.ins().uextend(I64, e);
                let mut sum = r;
                for v in [s, u, w, x] {
                    sum = b.ins().imul_imm(sum, 31);
                    sum = b.ins().iadd(sum, v);
                }
                b.ins().return_(&[sum]);
            }
        );
        for (x, y, z) in [(1i64, 2i64, 0.0f64), (2, 1, 1.5), (3, 3, f64::NAN)] {
            let pick = |c: bool| if c { k1 } else { k2 };
            let mut want = if x < y { 1000 } else { 0i64 };
            for v in [pick(x < y), pick(x == y), pick(z != 0.0), (z != 0.0) as i64] {
                want = want.wrapping_mul(31).wrapping_add(v);
            }
            assert_eq!((k1, k2, x, f(x, y, z)), (k1, k2, x, want));
        }
    }
}

/// Results and parameters nothing reads, of every kind, among others that are
/// read; and a comparison read after stores and loads, and after arithmetic,
/// which changes the flags.
#[test]
fn unused_values() {
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, f64) -> i64, &[I64, F64], &[I64], |b, p| {
        let slot = b.create_stack_slot(8);
        let next = b.create_block();
        let ps: Vec<Value> = (0..6)
            .map(|k| b.append_block_param(next, if k % 2 == 0 { I64 } else { F64 }))
            .collect();
        // A chain that ends in nothing, a pair of which half is read, a
        // division of which the quotient is not.
        let a = b.ins().imul_imm(p[0], 3);
        let c = b.ins().iadd_imm(a, 1 << 40);
        let c = b.ins().icmp_imm(IntCC::Slt, c, 9);
        b.ins().select(c, a, p[0]);
        let g = b.ins().fadd(p[1], p[1]);
        b.ins().sqrt(g);
        b.ins().stack_addr(slot, 0);
        let (_, over) = b.ins().sadd_overflow(a, a);
        let (sum, _) = b.ins().sadd_overflow(p[0], a);
        let seven = b.ins().iconst(I64, 7);
        b.ins().sdiv(sum, p[0]);
        let rem = b.ins().srem(sum, seven);
        let over = b.ins().uextend(I64, over);
        b.ins().jump(next, &[sum, g, rem, p[1], over, g]);
        b.switch_to_block(next);
        // Only these two of the six are read.
        let t = b.ins().imul_imm(ps[2], 100);
        let d = b.ins().icmp_imm(IntCC::Sgt, t, 200);
        b.ins().stack_store(t, slot, 0);
        let back = b.ins().stack_load(I64, slot, 0);
        let (yes, no) = (b.create_block(), b.create_block());
        b.ins().brif(d, yes, &[], no, &[]);
        b.switch_to_block(yes);
        let e = b.ins().icmp_imm(IntCC::Eq, ps[4], 0);
        let t = b.ins().iadd(back, ps[4]);
        let (one, two) = (b.create_block(), b.create_block());
        b.ins().brif(e, one, &[], two, &[]);
        b.switch_to_block(one);
        b.ins().return_(&[t]);
        b.switch_to_block(two);
        let t = b.ins().ineg(t);
        b.ins().return_(&[t]);
        b.switch_to_block(no);
        let n = b.ins().iconst(I64, -1);
        b.ins().return_(&[n]);
    });
    // 4x mod 7, times 100, where above 2; the sign from the overflow of 6x.
    assert_eq!(
        (f(5, 0.5), f(2, 0.5), f(4, 0.5), f(1 << 61, 0.5)),
        (600, -1, -1, f(1 << 61, 9.5))
    );
}

/// A call's result whose bits are a float, a call of an address in a register,
/// and one of an address computed just before.
#[test]
fn calls_of_addresses_and_float_bits() {
    thinjit::system_v! {
        extern "C" fn bits(x: i64) -> i64 {
            (x as f64).to_bits() as i64
        }
    }
    let mut m = Module::new();
    let at = bits as *const () as i64;
    let f = jit!(&mut m, fn(i64, i64) -> f64, &[I64, I64], &[F64], |b, p| {
        let sig = b.import_signature(Signature::new(&[I64], &[I64]));
        let call = b.ins().call_indirect(sig, p[1], &[p[0]]);
        let r = b.inst_results(call)[0];
        let x = b.ins().bitcast(F64, r);
        let near = b.ins().iadd_imm(p[1], 0);
        let call = b.ins().call_indirect(sig, near, &[r]);
        let s = b.inst_results(call)[0];
        let y = b.ins().bitcast(F64, s);
        // The bits again, in a register by now.
        let z = b.ins().bitcast(F64, s);
        let t = b.ins().fadd(y, z);
        let t = b.ins().fsub(t, x);
        let i = b.ins().fcvt_to_sint(I64, x);
        let i = b.ins().fcvt_from_sint(F64, i);
        let t = b.ins().fadd(t, i);
        // Read only as a float.
        let call = b.ins().call_indirect(sig, p[1], &[p[0]]);
        let r = b.inst_results(call)[0];
        let x = b.ins().bitcast(F64, r);
        let t = b.ins().fadd(t, x);
        b.ins().return_(&[t]);
    });
    let want = 2.0 * (f64::to_bits(3.0) as f64) - 3.0 + 3.0 + 3.0;
    assert_eq!(f(3, at), want);
    // A float loaded into a variable.
    let g = jit!(&mut m, fn(*const f64) -> f64, &[I64], &[F64], |b, p| {
        let v = b.declare_var(F64);
        let first = b.ins().load(F64, p[0], 0);
        b.def_var(v, first);
        let one = b.use_var(v);
        let second = b.ins().load(F64, p[0], 8);
        b.def_var(v, second);
        let two = b.use_var(v);
        let three = b.ins().fmul(one, two);
        let three = b.ins().fadd(three, one);
        b.ins().return_(&[three]);
    });
    assert_eq!(g([3.0, 5.0].as_ptr()), 18.0);
}

thinjit::system_v! {
    extern "C" fn triple(x: i64) -> i64 {
        x * 3
    }
}

/// How far from its anchor a module made with `with_code_near` puts code.
const WINDOW: usize = if cfg!(target_arch = "x86_64") {
    1 << 30
} else {
    64 << 20
};

/// Code of a module made with `with_code_near` goes near the anchor, and calls
/// the external functions near it with `call rel32` or `bl`; others still
/// through their address.
#[test]
fn near_calls() {
    let anchor = triple as *const u8;
    let mut m = Module::with_code_near(anchor);
    let sig = Signature::new(&[I64], &[I64]);
    let near = m.declare_extern("triple", sig.clone(), anchor);
    // Nothing is mapped this far from the test's own code, and nothing calls it.
    let far_addr = (anchor as usize).wrapping_add(3 << 30) as *const u8;
    let far = m.declare_extern("far", sig.clone(), far_addr);
    let local = m.declare_function("local", sig.clone());
    assert_eq!(m.near_calls(), [true, false, false]);
    let calls = |callee: FuncId| {
        let mut f = Function::new("f", sig.clone());
        let mut b = FunctionBuilder::new(&mut f);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.switch_to_block(e);
        let x = b.block_params(e)[0];
        let fr = b.import_function(callee, sig.clone());
        let r = b.ins().call(fr, &[x]);
        let r = b.inst_results(r)[0];
        let r = b.ins().iadd_imm(r, 1);
        b.ins().return_(&[r]);
        f
    };
    let id = m.declare_function("f", sig.clone());
    let code = m.define_function(id, &calls(near)).unwrap().clone();
    let r = code.relocs()[0];
    assert_eq!((r.func, r.near), (near, true));
    match cfg!(target_arch = "x86_64") {
        true => assert_eq!(code.code()[r.offset as usize - 1], 0xe8),
        false => assert_eq!(code.code()[r.offset as usize + 3], 0x94),
    }
    m.finalize().unwrap();
    let at = m.get_function(id).unwrap();
    assert!((at as usize).abs_diff(anchor as usize) < WINDOW);
    // SAFETY: the code is mapped readable and executable, and as long as `m`.
    let installed = unsafe { std::slice::from_raw_parts(at, code.size()) };
    assert_eq!(m.relocated(&code, at as usize), installed);
    // SAFETY: `at` is `f`, finalized with this signature; `m` outlives the call.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) = unsafe { std::mem::transmute(at) };
    assert_eq!(f(5), 16);
    // The far function and the module's own: through an address.
    for callee in [far, local] {
        let id = m.declare_function("g", sig.clone());
        let code = m.define_function(id, &calls(callee)).unwrap();
        assert!(!code.relocs()[0].near);
    }
}

/// Code with near calls cannot go in a module that does not put its code near
/// their targets; code without them can go in either.
#[test]
fn near_calls_need_a_module_near_their_targets() {
    let sig = Signature::new(&[I64], &[I64]);
    let mut near = Module::with_code_near(triple as *const u8);
    let mut far = Module::new();
    let ext = near.declare_extern("triple", sig.clone(), triple as *const u8);
    far.declare_extern("triple", sig.clone(), triple as *const u8);
    let mut f = Function::new("f", sig.clone());
    let mut b = FunctionBuilder::new(&mut f);
    let e = b.create_block();
    b.append_block_params_for_function_params(e);
    b.switch_to_block(e);
    let x = b.block_params(e)[0];
    let fr = b.import_function(ext, sig.clone());
    let r = b.ins().call(fr, &[x]);
    let r = b.inst_results(r)[0];
    b.ins().return_(&[r]);
    let mut compiler = thinjit::Compiler::new();
    compiler.set_near_calls(near.near_calls());
    let code = compiler.compile(&f).unwrap();
    let id = far.declare_function("f", sig.clone());
    let err = far.install(id, &code).unwrap_err().to_string();
    assert!(err.contains("calls triple directly"), "{err}");
    let id = near.declare_function("f", sig.clone());
    near.install(id, &code).unwrap();
    near.finalize().unwrap();
    // SAFETY: `f`, finalized with this signature; `near` outlives the call.
    let g: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(near.get_function(id).unwrap()) };
    assert_eq!(g(4), 12);
}

/// Past the first range reserved near the anchor (64 MiB, a page per
/// `finalize`), code goes on in another, still near.
#[cfg(target_arch = "x86_64")]
#[test]
fn near_code_past_the_first_reservation() {
    let anchor = triple as *const u8;
    let mut m = Module::with_code_near(anchor);
    m.set_verify(false);
    let sig = Signature::new(&[I64], &[I64]);
    let ext = m.declare_extern("triple", sig.clone(), anchor);
    let mut f = Function::new("f", sig.clone());
    let mut b = FunctionBuilder::new(&mut f);
    let e = b.create_block();
    b.append_block_params_for_function_params(e);
    b.switch_to_block(e);
    let x = b.block_params(e)[0];
    let fr = b.import_function(ext, sig.clone());
    let r = b.ins().call(fr, &[x]);
    let r = b.inst_results(r)[0];
    b.ins().return_(&[r]);
    let pages = (64 << 20) / 4096 + 2;
    let mut last = std::ptr::null();
    for _ in 0..pages {
        let id = m.declare_function("f", sig.clone());
        m.define_function(id, &f).unwrap();
        m.finalize().unwrap();
        last = m.get_function(id).unwrap();
    }
    assert!((last as usize).abs_diff(anchor as usize) < 1 << 30);
    // SAFETY: `f`, finalized with this signature; `m` outlives the call.
    let g: thinjit::system_v!(extern "C" fn(i64) -> i64) = unsafe { std::mem::transmute(last) };
    assert_eq!(g(7), 21);
}

/// When no room is left near the anchor, which is sooner on AArch64, code goes
/// elsewhere and still calls what it called directly, and links.
#[cfg(target_arch = "aarch64")]
#[test]
fn near_code_past_all_that_is_near() {
    let anchor = triple as *const u8;
    let mut m = Module::with_code_near(anchor);
    m.set_verify(false);
    let sig = Signature::new(&[I64], &[I64]);
    let ext = m.declare_extern("triple", sig.clone(), anchor);
    let link = m.declare_link("link", sig.clone());
    let (plus, f) = build(&mut m, "plus", &[I64], &[I64], |b, p| {
        let r = b.ins().iadd_imm(p[0], 1000);
        b.ins().return_(&[r]);
    });
    m.define_function(plus, &f).unwrap();
    // triple(x) and, if the link is set, what it gives for that.
    let (_, f) = build(&mut m, "f", &[I64], &[I64], |b, p| {
        let (ext, link) = (
            b.import_function(ext, sig.clone()),
            b.import_function(link, sig.clone()),
        );
        let (yes, no) = (b.create_block(), b.create_block());
        let r = b.ins().call(ext, &[p[0]]);
        let r = b.inst_results(r)[0];
        let set = b.ins().is_linked(link);
        b.ins().brif(set, yes, &[], no, &[]);
        b.switch_to_block(yes);
        let c = b.ins().call(link, &[r]);
        let s = b.inst_results(c)[0];
        b.ins().return_(&[s]);
        b.switch_to_block(no);
        b.ins().return_(&[r]);
    });
    // SAFETY: both take and give an `i64`; `m` outlives the call.
    let call = |m: &Module, id: FuncId, x: i64| unsafe {
        let code = m.get_function(id).unwrap();
        std::mem::transmute::<*const u8, thinjit::system_v!(extern "C" fn(i64) -> i64)>(code)(x)
    };
    let mut beyond = 0;
    let mut n = 0;
    while beyond < 3 {
        // Many copies at once, or it takes long.
        let mut last = plus;
        for _ in 0..20_000 {
            last = m.declare_function("f", sig.clone());
            m.define_function(last, &f).unwrap();
        }
        m.finalize().unwrap();
        let far = (m.get_function(last).unwrap() as usize).abs_diff(anchor as usize) > WINDOW;
        beyond += usize::from(far);
        assert_eq!(far, beyond > 0);
        n += 1;
        assert!(n < 1000);
        // The link is still as it was when this code was made.
        let was = if n > 1 && n % 2 == 1 { 1021 } else { 21 };
        assert_eq!((n, call(&m, last, 7)), (n, was));
        for (to, want) in [(None, 21), (Some(plus), 1021), (None, 21)] {
            m.set_link(link, to).unwrap();
            assert_eq!((n, to, call(&m, last, 7)), (n, to, want));
        }
        m.set_link(link, (n % 2 == 0).then_some(plus)).unwrap();
    }
}

#[test]
fn division_remainder_zero_test_and_direct_divisor() {
    let mut m = Module::new();
    // 64-bit signed remainder tested directly for zero, divisor in a register.
    let srem64_eq0 = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let r = b.ins().srem(p[0], p[1]);
        let z = b.ins().iconst(I64, 0);
        let c = b.ins().icmp(IntCC::Eq, r, z);
        let yes = b.create_block();
        let no = b.create_block();
        b.ins().brif(c, yes, &[], no, &[]);
        b.switch_to_block(yes);
        let one = b.ins().iconst(I64, 1);
        b.ins().return_(&[one]);
        b.switch_to_block(no);
        let zero = b.ins().iconst(I64, 0);
        b.ins().return_(&[zero]);
    });
    // 32-bit unsigned remainder tested for != 0, divisor produced in rax just before.
    let urem32_ne0 = jit!(&mut m, fn(i32, i32) -> i64, &[I32, I32], &[I64], |b, p| {
        let s = b.create_stack_slot(8);
        b.ins().stack_store(p[1], s, 0);
        let d = b.ins().stack_load(I32, s, 0);
        let r = b.ins().urem(p[0], d);
        let z = b.ins().iconst(I32, 0);
        let c = b.ins().icmp(IntCC::Ne, r, z);
        let res = b.ins().uextend(I64, c);
        b.ins().return_(&[res]);
    });
    // Constant divisor remainder tested for zero.
    let srem64_const = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let d = b.ins().iconst(I64, 7);
        let r = b.ins().srem(p[0], d);
        let z = b.ins().iconst(I64, 0);
        let c = b.ins().icmp(IntCC::Eq, r, z);
        let res = b.ins().uextend(I64, c);
        b.ins().return_(&[res]);
    });
    for (x, y) in [(0, 7), (14, 7), (-14, 7), (15, 7), (-15, -7), (i64::MIN, 2)] {
        assert_eq!((x, y, srem64_eq0(x, y)), (x, y, i64::from(x % y == 0)));
    }
    for (x, y) in [(0u32, 3u32), (9, 3), (10, 3), (u32::MAX, 5), (u32::MAX, 1)] {
        assert_eq!(
            (x, y, urem32_ne0(x as i32, y as i32)),
            (x, y, i64::from(x % y != 0))
        );
    }
    for x in [0, 7, -7, 8, -8, 49, -50, i64::MAX, i64::MIN] {
        assert_eq!((x, srem64_const(x)), (x, i64::from(x % 7 == 0)));
    }
}

#[test]
fn zero_flags_from_alu_and_signed_overflow() {
    let mut m = Module::new();
    // `xor` sets SF/ZF and clears OF/CF, so `slt` with 0 reuses its flags.
    let xor_slt = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let x = b.ins().bxor(p[0], p[1]);
        let z = b.ins().iconst(I64, 0);
        let c = b.ins().icmp(IntCC::Slt, x, z);
        let res = b.ins().uextend(I64, c);
        b.ins().return_(&[res]);
    });
    // `iadd` sets ZF for `== 0`, but MUST NOT reuse OF for `slt` when overflowing!
    let add_slt = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let x = b.ins().iadd(p[0], p[1]);
        let z = b.ins().iconst(I64, 0);
        let c = b.ins().icmp(IntCC::Slt, x, z);
        let res = b.ins().uextend(I64, c);
        b.ins().return_(&[res]);
    });
    let add_eq0 = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let x = b.ins().iadd(p[0], p[1]);
        let z = b.ins().iconst(I64, 0);
        let c = b.ins().icmp(IntCC::Eq, x, z);
        let res = b.ins().uextend(I64, c);
        b.ins().return_(&[res]);
    });
    for (a, b) in [
        (0, 0),
        (1, -1),
        (-1, -1),
        (i64::MAX, 1),
        (i64::MIN, -1),
        (i64::MIN, 0),
        (i64::MAX, i64::MIN),
    ] {
        assert_eq!((a, b, xor_slt(a, b)), (a, b, i64::from((a ^ b) < 0)));
        assert_eq!(
            (a, b, add_slt(a, b)),
            (a, b, i64::from(a.wrapping_add(b) < 0))
        );
        assert_eq!(
            (a, b, add_eq0(a, b)),
            (a, b, i64::from(a.wrapping_add(b) == 0))
        );
    }
}

#[test]
fn folded_explicit_loads() {
    let mut m = Module::new();
    // Compare register vs loaded value, both operand orders, plus int and float ops.
    let cmp_and_ops = jit!(
        &mut m,
        fn(*const i64, i64) -> i64,
        &[I64, I64],
        &[I64],
        |b, p| {
            let a = b.ins().load(I64, p[0], 0);
            let lt1 = b.ins().icmp(IntCC::Slt, p[1], a);
            let b_val = b.ins().load(I64, p[0], 8);
            let lt2 = b.ins().icmp(IntCC::Slt, b_val, p[1]);
            let c_val = b.ins().load(I64, p[0], 16);
            let sum = b.ins().iadd(p[1], c_val);
            let d_val = b.ins().load(I64, p[0], 24);
            let diff = b.ins().isub(sum, d_val);
            // Narrow load must not fold into 64-bit add without zero-extension.
            let byte = b.ins().uload8(I64, p[0], 32);
            let with_byte = b.ins().iadd(diff, byte);
            let lt1 = b.ins().uextend(I64, lt1);
            let lt2 = b.ins().uextend(I64, lt2);
            let t = b.ins().iadd(with_byte, lt1);
            let out = b.ins().iadd(t, lt2);
            b.ins().return_(&[out]);
        }
    );
    let fmul_load = jit!(
        &mut m,
        fn(*const f64, f64) -> f64,
        &[I64, F64],
        &[F64],
        |b, p| {
            let k = b.ins().load(F64, p[0], 0);
            let prod = b.ins().fmul(p[1], k);
            let addend = b.ins().load(F64, p[0], 8);
            let out = b.ins().fadd(prod, addend);
            b.ins().return_(&[out]);
        }
    );
    let buf: [i64; 5] = [10, -5, 100, 30, -1];
    for x in [-10i64, -5, 0, 10, 20] {
        let want = x
            .wrapping_add(buf[2])
            .wrapping_sub(buf[3])
            .wrapping_add((buf[4] as u8) as i64)
            .wrapping_add(i64::from(x < buf[0]))
            .wrapping_add(i64::from(buf[1] < x));
        assert_eq!((x, cmp_and_ops(buf.as_ptr(), x)), (x, want));
    }
    let fbuf: [f64; 2] = [2.5, -1.25];
    for x in [-3.0, 0.0, 4.0] {
        assert_eq!(
            (x, fmul_load(fbuf.as_ptr(), x).to_bits()),
            (x, (x * fbuf[0] + fbuf[1]).to_bits())
        );
    }
}

#[test]
fn call_result_in_rax_and_dead_pinned_after_call() {
    let mut m = Module::new();
    let isig = Signature::new(&[I64, I64], &[I64]).with_call_conv(CallConv::Internal);
    let leaf = m.declare_function("leaf", isig.clone());
    let mut f_leaf = Function::new("leaf", isig.clone());
    {
        let mut b = FunctionBuilder::new(&mut f_leaf);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.switch_to_block(e);
        let p = b.block_params(e).to_vec();
        let s = b.ins().iadd(p[0], p[1]);
        b.ins().return_(&[s]);
    }
    m.define_function(leaf, &f_leaf).unwrap();

    // Pinned param `p[0]` is used in two internal calls, dead after the second;
    // the second call's result is the second operand of `iadd` and returned.
    let caller = m.declare_function("caller", isig.clone());
    let mut f_caller = Function::new("caller", isig.clone());
    f_caller.pin_param(0);
    {
        let mut b = FunctionBuilder::new(&mut f_caller);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.switch_to_block(e);
        let p = b.block_params(e).to_vec();
        let callee = b.import_function(leaf, isig.clone());
        let c1 = b.ins().call(callee, &[p[0], p[1]]);
        let r1 = b.inst_results(c1)[0];
        let x2 = b.ins().iadd_imm(p[1], 1);
        let c2 = b.ins().call(callee, &[p[0], x2]);
        let r2 = b.inst_results(c2)[0];
        let sum = b.ins().iadd(r1, r2);
        b.ins().return_(&[sum]);
    }
    m.define_function(caller, &f_caller).unwrap();

    let wrap = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let callee = b.import_function(caller, isig.clone());
        let c = b.ins().call(callee, &[p[0], p[1]]);
        let r = b.inst_results(c)[0];
        b.ins().return_(&[r]);
    });
    for (a, x) in [(10, 3), (-5, 7), (100, -100)] {
        let want = (a + x) + (a + (x + 1));
        assert_eq!((a, x, wrap(a, x)), (a, x, want));
    }
}

#[test]
fn parallel_edge_copies_cycles_and_mixed_types() {
    let mut m = Module::new();
    // 3-way int rotation + 2-way f64 swap + dead param on the back edge.
    let rot = jit!(
        &mut m,
        fn(i64, i64, i64, f64, f64) -> i64,
        &[I64, I64, I64, F64, F64],
        &[I64],
        |b, p| {
            let head = b.create_block();
            let a = b.append_block_param(head, I64);
            let b_val = b.append_block_param(head, I64);
            let c = b.append_block_param(head, I64);
            let x = b.append_block_param(head, F64);
            let y = b.append_block_param(head, F64);
            let n = b.append_block_param(head, I64);
            let _dead = b.append_block_param(head, I64);
            let body = b.create_block();
            let done = b.create_block();
            let iters = b.ins().iconst(I64, 5);
            b.ins()
                .jump(head, &[p[0], p[1], p[2], p[3], p[4], iters, p[0]]);

            b.switch_to_block(head);
            let z = b.ins().iconst(I64, 0);
            let cond = b.ins().icmp(IntCC::Sgt, n, z);
            b.ins().brif(cond, body, &[], done, &[]);

            b.switch_to_block(body);
            let next_n = b.ins().iadd_imm(n, -1);
            let next_c = b.ins().iadd(a, c);
            b.ins().jump(head, &[b_val, c, next_c, y, x, next_n, b_val]);

            b.switch_to_block(done);
            let xi = b.ins().fcvt_to_sint(I64, x);
            let yi = b.ins().fcvt_to_sint(I64, y);
            let t1 = b.ins().iadd(a, b_val);
            let t2 = b.ins().iadd(t1, c);
            let t3 = b.ins().iadd(t2, xi);
            let out = b.ins().iadd(t3, yi);
            b.ins().return_(&[out]);
        }
    );
    let (mut a, mut b_v, mut c) = (1i64, 2i64, 3i64);
    let (mut x, mut y) = (10.0f64, 25.0f64);
    for _ in 0..5 {
        let nc = a.wrapping_add(c);
        (a, b_v, c) = (b_v, c, nc);
        (x, y) = (y, x);
    }
    let want = a
        .wrapping_add(b_v)
        .wrapping_add(c)
        .wrapping_add(x as i64)
        .wrapping_add(y as i64);
    assert_eq!(rot(1, 2, 3, 10.0, 25.0), want);
}

#[test]
fn cold_exit_call_and_rejoin_float_liveness() {
    thinjit::system_v! {
        extern "C" fn clobber_xmms(n: i64) -> f64 {
            (n as f64) * 3.5 + 1.25
        }
    }
    let mut m = Module::new();
    let ext = m.declare_extern(
        "clobber_xmms",
        Signature::new(&[I64], &[F64]),
        clobber_xmms as *const u8,
    );
    // Cold exit laid out inside the loop: `acc` is not used after `call`.
    let cold_mid = jit!(&mut m, fn(i64, f64) -> f64, &[I64, F64], &[F64], |b, p| {
        let head = b.create_block();
        let i = b.append_block_param(head, I64);
        let acc = b.append_block_param(head, F64);
        let cold = b.create_block();
        let body = b.create_block();
        let done = b.create_block();
        b.set_cold_block(cold);
        let ext = b.import_function(ext, Signature::new(&[I64], &[F64]));
        let z = b.ins().iconst(I64, 0);
        b.ins().jump(head, &[z, p[1]]);

        b.switch_to_block(head);
        let neg = b.ins().icmp_imm(IntCC::Slt, p[0], 0);
        b.ins().brif(neg, cold, &[], body, &[]);

        b.switch_to_block(cold);
        let c = b.ins().call(ext, &[p[0]]);
        let r = b.inst_results(c)[0];
        let out = b.ins().fadd(r, p[1]);
        b.ins().return_(&[out]);

        b.switch_to_block(body);
        let next_acc = b.ins().fadd(acc, p[1]);
        let next_i = b.ins().iadd_imm(i, 1);
        let cont = b.ins().icmp(IntCC::Slt, next_i, p[0]);
        b.ins().brif(cont, head, &[next_i, next_acc], done, &[]);

        b.switch_to_block(done);
        b.ins().return_(&[next_acc]);
    });
    // Rejoining call inside a loop: `acc` IS live after the call and must survive.
    let rejoin = jit!(&mut m, fn(i64, f64) -> f64, &[I64, F64], &[F64], |b, p| {
        let head = b.create_block();
        let i = b.append_block_param(head, I64);
        let acc = b.append_block_param(head, F64);
        let call_b = b.create_block();
        let merge = b.create_block();
        let m_acc = b.append_block_param(merge, F64);
        let done = b.create_block();
        let ext = b.import_function(ext, Signature::new(&[I64], &[F64]));
        let z = b.ins().iconst(I64, 0);
        b.ins().jump(head, &[z, p[1]]);

        b.switch_to_block(head);
        let at_end = b.ins().icmp(IntCC::Sge, i, p[0]);
        b.ins().brif(at_end, done, &[], call_b, &[]);

        b.switch_to_block(call_b);
        let c = b.ins().call(ext, &[i]);
        let r = b.inst_results(c)[0];
        let bumped = b.ins().fadd(acc, r);
        b.ins().jump(merge, &[bumped]);

        b.switch_to_block(merge);
        let next_i = b.ins().iadd_imm(i, 1);
        b.ins().jump(head, &[next_i, m_acc]);

        b.switch_to_block(done);
        b.ins().return_(&[acc]);
    });
    assert_eq!(cold_mid(10, 1.5).to_bits(), (11.0 * 1.5f64).to_bits());
    assert_eq!(
        cold_mid(-4, 1.5).to_bits(),
        (clobber_xmms(-4) + 1.5).to_bits()
    );
    let mut want = 2.0f64;
    for i in 0..6 {
        want += clobber_xmms(i);
    }
    assert_eq!(rejoin(6, 2.0).to_bits(), want.to_bits());
}

#[test]
fn forwarded_stack_slots_and_join_invalidation() {
    let mut m = Module::new();
    // Forward across a single-predecessor edge, and do NOT forward across a join.
    let f = jit!(&mut m, fn(i64, f64) -> f64, &[I64, F64], &[F64], |b, p| {
        let s_fwd = b.create_stack_slot(8);
        let s_join = b.create_stack_slot(8);
        let next = b.create_block();
        let left = b.create_block();
        let right = b.create_block();
        let join = b.create_block();

        let d = b.ins().fadd(p[1], p[1]);
        b.ins().stack_store(d, s_fwd, 0);
        b.ins().jump(next, &[]);

        b.switch_to_block(next);
        let loaded = b.ins().stack_load(F64, s_fwd, 0);
        let cond = b.ins().icmp_imm(IntCC::Ne, p[0], 0);
        b.ins().brif(cond, left, &[], right, &[]);

        b.switch_to_block(left);
        let one = b.ins().f64const(1.0);
        b.ins().stack_store(one, s_join, 0);
        b.ins().jump(join, &[]);

        b.switch_to_block(right);
        let ten = b.ins().f64const(10.0);
        b.ins().stack_store(ten, s_join, 0);
        b.ins().jump(join, &[]);

        b.switch_to_block(join);
        let j = b.ins().stack_load(F64, s_join, 0);
        let out = b.ins().fadd(loaded, j);
        b.ins().return_(&[out]);
    });
    assert_eq!(f(1, 3.5).to_bits(), (7.0 + 1.0f64).to_bits());
    assert_eq!(f(0, 3.5).to_bits(), (7.0 + 10.0f64).to_bits());
}

/// A pinned parameter that only internal calls in cold code need read back is
/// saved before those, not in the prologue; and a parameter whose last use is
/// a store to a variable goes straight to the variable's register.
#[test]
#[cfg(target_arch = "x86_64")]
fn a_prologue_does_only_what_the_hot_code_needs() {
    let mut m = Module::new();
    let internal = Signature::new(&[I64], &[I64]).with_call_conv(CallConv::Internal);
    // Pins its own parameter, so it clobbers the caller's `rbx`.
    let clobber = m.declare_function("clobber", internal.clone());
    let mut g = Function::new("clobber", internal.clone());
    let mut b = FunctionBuilder::new(&mut g);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.pin_param(0);
    b.switch_to_block(entry);
    let x = b.block_params(entry)[0];
    let r = b.ins().iadd_imm(x, 1);
    b.ins().return_(&[r]);
    b.finalize();
    m.define_function(clobber, &g).unwrap();
    // f(p, n): v = n; p[1] == 0 ? clobber(40) + p[0] + v : p[0] + 4v, with the
    // call in a cold block, or not.
    let mut codes = Vec::new();
    let mut ids = Vec::new();
    for cold in [true, false] {
        let sig = Signature::new(&[I64, I64], &[I64]);
        let id = m.declare_function(if cold { "f" } else { "h" }, sig.clone());
        let mut f = Function::new("f", sig);
        let mut b = FunctionBuilder::new(&mut f);
        let callee = b.import_function(clobber, internal.clone());
        let (entry, call, other) = (b.create_block(), b.create_block(), b.create_block());
        if cold {
            b.set_cold_block(call);
        }
        b.append_block_params_for_function_params(entry);
        b.pin_param(0);
        let v = b.declare_var(I64);
        b.switch_to_block(entry);
        let (p, n) = (b.block_params(entry)[0], b.block_params(entry)[1]);
        b.def_var(v, n);
        let x = b.ins().load(I64, p, 8);
        let zero = b.ins().icmp_imm(IntCC::Eq, x, 0);
        b.ins().brif(zero, call, &[], other, &[]);
        b.switch_to_block(call);
        let forty = b.ins().iconst(I64, 40);
        let inst = b.ins().call(callee, &[forty]);
        let r = b.inst_results(inst)[0];
        let at_p = b.ins().load(I64, p, 0);
        let r = b.ins().iadd(r, at_p);
        let x = b.use_var(v);
        let r = b.ins().iadd(r, x);
        b.ins().return_(&[r]);
        b.switch_to_block(other);
        let mut r = b.ins().load(I64, p, 0);
        for _ in 0..4 {
            let x = b.use_var(v);
            r = b.ins().iadd(r, x);
        }
        b.ins().return_(&[r]);
        b.finalize();
        let compiled = m.define_function(id, &f).unwrap();
        // `mov [rbp + disp8], rbx` in the hot code and in the cold (one in
        // the prologue saves the caller's), and `mov r15, rsi`.
        let (code, cold_start) = (compiled.code(), compiled.cold_start());
        let count = |code: &[u8], bytes: &[u8]| code.windows(3).filter(|w| w == &bytes).count();
        let (hot, late) = code.split_at(cold_start.map_or(code.len(), |at| at as usize));
        codes.push((
            [hot, late].map(|part| count(part, &[0x48, 0x89, 0x5d])),
            count(hot, &[0x4c, 0x8b, 0xfe]),
        ));
        ids.push(id);
    }
    m.finalize().unwrap();
    let (zero, one) = ([1000_i64, 0], [1000_i64, 1]);
    let got: Vec<_> = (ids.iter())
        .map(|&id| {
            // SAFETY: both are `(i64, i64) -> i64`, and `m` outlives the calls.
            let f: thinjit::system_v!(extern "C" fn(*const i64, i64) -> i64) =
                unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
            (f(zero.as_ptr(), 5), f(one.as_ptr(), 5))
        })
        .collect();
    assert_eq!(
        (codes, got),
        (vec![([1, 1], 1), ([2, 0], 1)], vec![(1046, 1020); 2])
    );
}

/// `internal_calls` has each call of an internal function, with a landing pad
/// or without, by where it returns to and its source location, and no other.
#[test]
fn internal_calls_are_listed() {
    let mut m = Module::new();
    let internal = Signature::new(&[I64], &[I64]).with_call_conv(CallConv::Internal);
    let callee = m.declare_function("callee", internal.clone());
    let plain = m.declare_function("plain", Signature::new(&[I64], &[I64]));
    let mut f = Function::new("f", internal.clone());
    let mut b = FunctionBuilder::new(&mut f);
    let (entry, normal, pad) = (b.create_block(), b.create_block(), b.create_block());
    b.append_block_params_for_function_params(entry);
    let got = b.append_block_param(normal, I64);
    let int = b.import_function(callee, internal.clone());
    let other = b.import_function(plain, Signature::new(&[I64], &[I64]));
    let sig = b.import_signature(internal);
    b.switch_to_block(entry);
    let x = b.block_params(entry)[0];
    b.set_srcloc(thinjit::SourceLoc::new(1));
    let call = b.ins().call(int, &[x]);
    let x = b.inst_results(call)[0];
    b.set_srcloc(thinjit::SourceLoc::new(2));
    let call = b.ins().call(other, &[x]);
    let x = b.inst_results(call)[0];
    b.set_srcloc(thinjit::SourceLoc::new(3));
    let call = b.ins().call_indirect(sig, x, &[x]);
    let x = b.inst_results(call)[0];
    b.set_srcloc(thinjit::SourceLoc::new(4));
    b.ins()
        .try_call_indirect(sig, x, &[x], normal, &[], pad, &[]);
    b.switch_to_block(normal);
    b.ins().return_(&[got]);
    b.switch_to_block(pad);
    let zero = b.ins().iconst(I64, 0);
    b.ins().return_(&[zero]);
    b.finalize();
    let compiled = thinjit::Compiler::new().compile(&f).unwrap();
    let calls = compiled.internal_calls();
    let (last, _) = calls[2];
    assert_eq!(
        (
            calls.iter().map(|c| c.1.bits()).collect::<Vec<_>>(),
            calls.is_sorted_by_key(|c| c.0),
            compiled.landing_pads()[0].0
        ),
        (vec![1, 3, 4], true, last)
    );
}

/// What is written to the frame slot lies right under the frame pointer,
/// however much else the frame holds, and stays though the function never
/// reads it: a callee given the frame pointer reads it there.
#[test]
fn a_frame_slot_lies_under_the_frame_pointer() {
    thinjit::system_v! {
        extern "C" fn peek(fp: *const i64) -> i64 {
            // SAFETY: `fp` is the frame pointer of `f` below, which wrote the two
            // words under it.
            unsafe { *fp.sub(1) * 1000 + *fp.sub(2) }
        }
    }
    let mut m = Module::new();
    let word = Signature::new(&[I64], &[I64]);
    let peek = m.declare_extern("peek", word.clone(), peek as *const u8);
    let mut f = Function::new("f", word.clone());
    let mut b = FunctionBuilder::new(&mut f);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let x = b.block_params(entry)[0];
    let other = b.create_stack_slot(24);
    let slot = b.create_frame_slot(16);
    let many: Vec<_> = (0..20).map(|k| b.ins().iadd_imm(x, k)).collect();
    b.ins().stack_store(x, other, 16);
    for (at, v) in [(8, 7), (0, 35)] {
        let v = b.ins().iconst(I64, v);
        let here = b.ins().stack_addr(slot, at);
        b.ins().store(v, here, 0);
    }
    let fp = b.ins().get_frame_pointer();
    let peek = b.import_function(peek, word.clone());
    let call = b.ins().call(peek, &[fp]);
    let mut sum = b.inst_results(call)[0];
    for v in many {
        sum = b.ins().iadd(sum, v);
    }
    let back = b.ins().stack_load(I64, other, 16);
    let sum = b.ins().iadd(sum, back);
    b.ins().return_(&[sum]);
    b.finalize();
    assert!(
        f.to_string()
            .contains("ss1 = stack_slot 16, under the frame pointer")
    );
    let id = m.declare_function("f", word);
    m.define_function(id, &f).unwrap();
    m.finalize().unwrap();
    let code = m.get_function(id).unwrap();
    // SAFETY: `f` was built with this signature.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) = unsafe { std::mem::transmute(code) };
    assert_eq!(f(1), 7035 + 20 + 190 + 1);
}

/// A call's result, in its register still and in the frame too as it is
/// needed after the next call, is the operand of an atomic operation whose
/// address is in the frame only. The more values live around it, the fewer
/// registers are left for the two.
#[test]
fn atomics_on_what_a_call_returned() {
    use thinjit::ir::AtomicRmwOp;
    thinjit::system_v! {
        extern "C" fn triple(x: i64) -> i64 {
            x * 3
        }
    }
    let mut m = Module::new();
    let word = Signature::new(&[I64], &[I64]);
    let h = m.declare_extern("triple", word.clone(), triple as *const u8);
    for (live, cas, result_first) in
        (0..16).flat_map(|n| [(false, false), (false, true), (true, false)].map(|(c, r)| (n, c, r)))
    {
        let f = jit!(
            &mut m,
            fn(*mut i64, i64) -> i64,
            &[I64, I64],
            &[I64],
            |b, p| {
                let triple = b.import_function(h, word.clone());
                let many: Vec<_> = (0..live).map(|k| b.ins().iadd_imm(p[1], k)).collect();
                let at = b.ins().iadd_imm(p[0], 8);
                let c = b.ins().call(triple, &[p[1]]);
                let v = b.inst_results(c)[0];
                let old = if cas {
                    let ten = b.ins().iconst(I64, 10);
                    b.ins().atomic_cas(at, v, ten)
                } else {
                    b.ins().atomic_rmw(AtomicRmwOp::Sub, at, v)
                };
                let c = b.ins().call(triple, &[old]);
                let mut sum = b.inst_results(c)[0];
                // Values for all registers that calls overwrite, so that none
                // of those is left to keep the address in.
                let short: Vec<_> = (0..16).map(|_| b.ins().load(I64, p[0], 16)).collect();
                for &x in many.iter().chain(&short) {
                    sum = b.ins().iadd(sum, x);
                }
                // What is read last has no register, if any has none.
                let now = b.ins().load(I64, at, 0);
                let (x, y) = if result_first { (v, now) } else { (now, v) };
                let t = b.ins().iadd(sum, x);
                let t = b.ins().iadd(t, y);
                let t = b.ins().iadd(t, at);
                let t = b.ins().isub(t, p[0]);
                b.ins().return_(&[t]);
            }
        );
        let mut cells = [1, 21, 3];
        let got = f(cells.as_mut_ptr(), 7);
        let now = if cas { 10 } else { 0 };
        let want = 63 + (0..live).map(|k| 7 + k).sum::<i64>() + 16 * 3 + now + 21 + 8;
        assert_eq!(
            (live, cas, result_first, got, cells),
            (live, cas, result_first, want, [1, now, 3])
        );
    }
}

/// `CallConv::Pinned` keeps the first two parameters in general registers.
#[test]
fn the_pinned_convention_takes_two_integers_first() {
    let mut errors = Vec::new();
    for params in [&[I64][..], &[I64, F64]] {
        let sig = Signature::new(params, &[]).with_call_conv(CallConv::Pinned);
        // As a function's own signature, then as a call's.
        let mut own = Function::new("own", sig.clone());
        let mut b = FunctionBuilder::new(&mut own);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        b.ins().return_(&[]);
        b.finalize();
        let mut calls = Function::new("calls", Signature::new(params, &[]));
        let mut b = FunctionBuilder::new(&mut calls);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let p = b.block_params(entry).to_vec();
        let sig = b.import_signature(sig);
        b.ins().call_indirect(sig, p[0], &p);
        b.ins().return_(&[]);
        b.finalize();
        for f in [own, calls] {
            let error = thinjit::Compiler::new().compile(&f).err();
            errors.push(error.expect("it is refused").to_string());
        }
    }
    let wants = [
        "pinned parameter 1 is out of range (1 parameters)",
        "sig0 takes [I64]: `CallConv::Pinned` starts with two integers",
        "pinned parameter 1 is f64, expected an integer",
        "sig0 takes [I64, F64]: `CallConv::Pinned` starts with two integers",
    ];
    for (error, want) in errors.iter().zip(wants) {
        assert!(error.contains(want), "{error}\n{want}");
    }
}

/// A link is tested and called as what it stands for at that moment, changed
/// also from under code that is running, whether its calls are direct or go
/// through its cell.
#[test]
fn links_stand_for_what_they_were_last_set_to() {
    use std::cell::Cell;
    thread_local! {
        static NEXT: Cell<(*mut Module, Option<FuncId>, Option<FuncId>)> =
            const { Cell::new((std::ptr::null_mut(), None, None)) };
    }
    thinjit::system_v! {
        /// Sets the link of `NEXT`.
        extern "C" fn relink(x: i64) -> i64 {
            let (m, link, to) = NEXT.with(Cell::get);
            if let Some(link) = link {
                // SAFETY: the test's module, which nothing borrows as code runs.
                unsafe { (*m).set_link(link, to).unwrap() };
            }
            x
        }
    }
    let sig = Signature::new(&[I64], &[I64]);
    let anchor = thinjit::Module::new as fn() -> Module as usize as *const u8;
    for (near, mut m) in [
        (false, Module::new()),
        (true, Module::with_code_near(anchor)),
    ] {
        let link = m.declare_link("link", sig.clone());
        let relink = m.declare_extern("relink", sig.clone(), relink as *const u8);
        // plus(k)(x) = x + k
        let plus: Vec<FuncId> = [10, 20]
            .map(|k| {
                let (id, f) = build(&mut m, "plus", &[I64], &[I64], |b, p| {
                    let r = b.ins().iadd_imm(p[0], k);
                    b.ins().return_(&[r]);
                });
                m.define_function(id, &f).unwrap();
                id
            })
            .to_vec();
        // once(x) = link(x) if the link is set, else -1; after relink, twice
        // over: 100 * the first + the second.
        let (f, func) = build(&mut m, "f", &[I64], &[I64], |b, p| {
            let link = b.import_function(link, sig.clone());
            let relink = b.import_function(relink, sig.clone());
            let mut sum = b.ins().iconst(I64, 0);
            for _ in 0..2 {
                let [yes, no, on] = [(); 3].map(|()| b.create_block());
                let got = b.append_block_param(on, I64);
                let set = b.ins().is_linked(link);
                b.ins().brif(set, yes, &[], no, &[]);
                b.switch_to_block(yes);
                let c = b.ins().call(link, &[p[0]]);
                let r = b.inst_results(c)[0];
                b.ins().jump(on, &[r]);
                b.switch_to_block(no);
                let r = b.ins().iconst(I64, -1);
                b.ins().jump(on, &[r]);
                b.switch_to_block(on);
                b.ins().call(relink, &[p[0]]);
                let s = b.ins().imul_imm(sum, 100);
                sum = b.ins().iadd(s, got);
            }
            b.ins().return_(&[sum]);
        });
        let compiled = m.define_function(f, &func).unwrap().clone();
        assert_eq!(compiled.link_tests().len(), 2 * usize::from(near));
        // set(x) = whether the link is set.
        let (set, func) = build(&mut m, "set", &[I64], &[I64], |b, _| {
            let link = b.import_function(link, sig.clone());
            let set = b.ins().is_linked(link);
            let set = b.ins().icmp_imm(IntCC::Ne, set, 0);
            let set = b.ins().uextend(I64, set);
            b.ins().return_(&[set]);
        });
        m.define_function(set, &func).unwrap();
        assert!(func.to_string().contains("is_linked fn0"));
        // Not to a function that is not finalized.
        assert!(m.set_link(link, Some(plus[0])).is_err());
        assert!(m.define_function(link, &func).is_err());
        m.finalize().unwrap();
        // SAFETY: both take and give an `i64`.
        let call = |m: &Module, id: FuncId, x: i64| unsafe {
            let code = m.get_function(id).unwrap();
            std::mem::transmute::<*const u8, thinjit::system_v!(extern "C" fn(i64) -> i64)>(code)(x)
        };
        let mut got = Vec::new();
        for to in [None, Some(plus[0]), Some(plus[1]), Some(plus[1]), None] {
            m.set_link(link, to).unwrap();
            assert_eq!(m.get_function(link).is_some(), to.is_some());
            NEXT.with(|n| n.set((std::ptr::null_mut(), None, None)));
            got.push((call(&m, f, 1), call(&m, set, 0)));
        }
        // Changed between the two calls, then back by the second.
        for (now, next) in [
            (None, Some(plus[0])),
            (Some(plus[0]), Some(plus[1])),
            (Some(plus[1]), None),
        ] {
            m.set_link(link, now).unwrap();
            NEXT.with(|n| n.set((&raw mut m, Some(link), next)));
            got.push((call(&m, f, 1), 0));
        }
        let want = [
            (-101, 0),
            (1111, 1),
            (2121, 1),
            (2121, 1),
            (-101, 0),
            (-89, 0),
            (1121, 0),
            (2099, 0),
        ];
        assert_eq!((near, got), (near, want.to_vec()));
        // A listing has the tests as `nop`s.
        let code = m.relocated(&compiled, m.get_function(f).unwrap() as usize);
        for &(at, id) in compiled.link_tests() {
            let nop = if cfg!(target_arch = "x86_64") {
                0x0f
            } else {
                0x1f
            };
            assert_eq!((code[at as usize], id), (nop, link));
        }
        // Code that tests a link directly goes only where that works.
        let mut other = Module::new();
        other.declare_link("link", sig.clone());
        other.declare_function("relink", sig.clone());
        let g = other.declare_function("f", sig.clone());
        assert_eq!(other.install(g, &compiled).is_err(), near);
    }
}

/// A value two ways into a block give it, one of them laid out last, past
/// calls: the block's parameter needs no register a call keeps, nor a slot.
#[test]
fn a_parameter_written_past_calls() {
    thinjit::system_v! {
        extern "C" fn twice(x: i64) -> i64 {
            2 * x
        }
    }
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let twice = m.declare_extern("twice", sig.clone(), twice as *const u8);
    let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let callee = b.import_function(twice, sig.clone());
        let mut v = p[0];
        let mut cold = Vec::new();
        for k in 0..12 {
            let (usual, rare, on) = (b.create_block(), b.create_block(), b.create_block());
            let r = b.append_block_param(on, I64);
            let odd = b.ins().band_imm(v, 1);
            b.ins().brif(odd, rare, &[], usual, &[]);
            b.switch_to_block(usual);
            let call = b.ins().call(callee, &[v]);
            let w = b.inst_results(call)[0];
            let w = b.ins().iadd_imm(w, k);
            b.ins().jump(on, &[w]);
            cold.push((rare, on, v));
            b.switch_to_block(on);
            v = b.ins().imul_imm(r, 3);
        }
        b.ins().return_(&[v]);
        for (rare, on, v) in cold {
            b.switch_to_block(rare);
            let call = b.ins().call(callee, &[v]);
            let w = b.inst_results(call)[0];
            let w = b.ins().iadd_imm(w, 7);
            b.ins().jump(on, &[w]);
        }
    });
    for x in [0, 1, 2, 5, -3, 1 << 20] {
        let mut v: i64 = x;
        for k in 0..12 {
            v = (2 * v + if v & 1 != 0 { 7 } else { k }).wrapping_mul(3);
        }
        assert_eq!((x, f(x)), (x, v));
    }
}

/// An innermost loop starts at a multiple of 64 bytes, and so does a function
/// that has one, after functions that need not.
#[cfg(target_arch = "x86_64")]
#[test]
fn innermost_loops_are_aligned() {
    use thinjit::{Compiler, SourceLoc};
    let mut m = Module::new();
    // How much code there is before the loops: paddings of many lengths.
    for before in 0..24 {
        let one = jit!(&mut m, fn() -> i64, &[], &[I64], |b, _p| {
            let x = b.ins().iconst(I64, 1);
            b.ins().return_(&[x]);
        });
        let name = format!("f{before}");
        let (id, func) = build(&mut m, &name, &[I64], &[I64], |b, p| {
            let mut n = p[0];
            for k in 0..before {
                n = b.ins().bxor_imm(n, 1 << (k % 7));
            }
            let (outer, inner, next, exit) = (
                b.create_block(),
                b.create_block(),
                b.create_block(),
                b.create_block(),
            );
            let i = b.append_block_param(outer, I64);
            let total = b.append_block_param(outer, I64);
            let j = b.append_block_param(inner, I64);
            let sum = b.append_block_param(inner, I64);
            let zero = b.ins().iconst(I64, 0);
            b.ins().jump(outer, &[zero, zero]);
            b.switch_to_block(outer);
            b.ins().jump(inner, &[zero, total]);
            b.switch_to_block(inner);
            b.set_srcloc(SourceLoc::new(1));
            let sum2 = b.ins().iadd(sum, j);
            let j2 = b.ins().iadd_imm(j, 1);
            let more = b.ins().icmp(IntCC::Slt, j2, n);
            b.ins().brif(more, inner, &[j2, sum2], next, &[]);
            b.switch_to_block(next);
            b.set_srcloc(SourceLoc::new(2));
            let i2 = b.ins().iadd_imm(i, 1);
            let more = b.ins().icmp_imm(IntCC::Slt, i2, 3);
            b.ins().brif(more, outer, &[i2, sum2], exit, &[]);
            b.switch_to_block(exit);
            b.ins().return_(&[sum2]);
        });
        let mut compiler = Compiler::new();
        let code = compiler.compile(&func).unwrap();
        let at = code.srclocs().iter().find(|s| s.loc.bits() == 1).unwrap();
        assert_eq!((before, at.start % 64), (before, 0));
        m.install(id, &code).unwrap();
        m.finalize().unwrap();
        let ptr = m.get_function(id).unwrap();
        assert_eq!((before, ptr as usize % 64), (before, 0));
        let f: thinjit::system_v!(extern "C" fn(i64) -> i64) = unsafe { std::mem::transmute(ptr) };
        let n = (0..before).fold(100, |n: i64, k| n ^ (1 << (k % 7))).max(1);
        assert_eq!((before, f(100)), (before, 3 * n * (n - 1) / 2));
        assert_eq!(one(), 1);
    }
}

/// Values passed on to the next round of a loop, whose parameters are still
/// read after they are computed, or are not, or are swapped.
#[test]
fn values_passed_on_to_the_next_round() {
    let mut m = Module::new();
    let f = jit!(
        &mut m,
        fn(i64, i64, i64) -> i64,
        &[I64, I64, I64],
        &[I64],
        |b, p| {
            let (head, body, exit) = (b.create_block(), b.create_block(), b.create_block());
            let ps: Vec<Value> = (0..4).map(|_| b.append_block_param(head, I64)).collect();
            let zero = b.ins().iconst(I64, 0);
            b.ins().jump(head, &[p[0], p[1], p[2], zero]);
            b.switch_to_block(head);
            let more = b.ins().icmp(IntCC::Sgt, ps[0], zero);
            b.ins().brif(more, body, &[], exit, &[]);
            b.switch_to_block(body);
            // `n` is read after `n - 1` is computed; `x` is not after `x + 3`.
            let n = b.ins().iadd_imm(ps[0], -1);
            let x = b.ins().iadd_imm(ps[1], 3);
            let t = b.ins().imul(ps[0], x);
            let sum = b.ins().iadd(ps[3], t);
            let y = b.ins().bxor(ps[2], sum);
            // `x` and `y` change places.
            b.ins().jump(head, &[n, y, x, sum]);
            b.switch_to_block(exit);
            let r = b.ins().bxor(ps[1], ps[3]);
            let r = b.ins().isub(r, ps[2]);
            b.ins().return_(&[r]);
        }
    );
    let want = |mut n: i64, mut x: i64, mut y: i64| {
        let mut sum = 0i64;
        while n > 0 {
            let x2 = x.wrapping_add(3);
            sum = sum.wrapping_add(n.wrapping_mul(x2));
            (n, x, y) = (n - 1, y ^ sum, x2);
        }
        (x ^ sum).wrapping_sub(y)
    };
    for (n, x, y) in [(0, 5, 6), (1, 5, 6), (2, -7, 9), (9, i64::MAX, i64::MIN)] {
        assert_eq!((n, x, y, f(n, x, y)), (n, x, y, want(n, x, y)));
    }
}

/// Arithmetic checked for overflow whose result is made in the register of an
/// operand, the loop's value of the round before.
#[test]
fn overflow_checked_in_the_register_of_an_operand() {
    use thinjit::ir::OverflowOp::{self, *};
    fn check<T: Copy + PartialEq + std::fmt::Debug>(
        m: &mut Module,
        ty: Type,
        values: &[T],
        op: OverflowOp,
        rust: impl Fn(T, T) -> (T, bool),
    ) {
        for swapped in [false, true] {
            // Rounds of `x = x op y` (or `y op x`) until one overflows, ten at
            // most; gives `x`, and writes the number of rounds.
            let p = compile(m, &[ty, ty, I64], &[ty], |b, p| {
                let (head, out) = (b.create_block(), b.create_block());
                let (x, n) = (
                    b.append_block_param(head, ty),
                    b.append_block_param(head, I64),
                );
                let last = b.append_block_param(out, ty);
                let ten = b.ins().iconst(I64, 10);
                b.ins().jump(head, &[p[0], ten]);
                b.switch_to_block(head);
                let left = b.ins().iadd_imm(n, -1);
                b.ins().store(left, p[2], 0);
                let (l, r) = if swapped { (p[1], x) } else { (x, p[1]) };
                let (made, over) = match op {
                    Sadd => b.ins().sadd_overflow(l, r),
                    Ssub => b.ins().ssub_overflow(l, r),
                    _ => b.ins().smul_overflow(l, r),
                };
                let stop = b.ins().icmp_imm(IntCC::Eq, left, 0);
                let over = b.ins().bor(over, stop);
                b.ins().brif(over, out, &[made], head, &[made, left]);
                b.switch_to_block(out);
                b.ins().return_(&[last]);
            });
            // SAFETY: it was built with this signature.
            let f: thinjit::system_v!(extern "C" fn(T, T, *mut i64) -> T) =
                unsafe { std::mem::transmute(p) };
            for (&x, &y) in values
                .iter()
                .flat_map(|x| values.iter().map(move |y| (x, y)))
            {
                let (mut want, mut left) = (x, 10);
                loop {
                    left -= 1;
                    let (made, over) = if swapped {
                        rust(y, want)
                    } else {
                        rust(want, y)
                    };
                    want = made;
                    if over || left == 0 {
                        break;
                    }
                }
                let mut rest = 0;
                let got = f(x, y, &mut rest);
                assert_eq!(
                    (ty, op, swapped, x, y, got, rest),
                    (ty, op, swapped, x, y, want, left)
                );
            }
        }
    }
    let mut m = Module::new();
    let words = [
        0,
        1,
        -1,
        3,
        -7,
        1 << 31,
        1 << 33,
        3037000500,
        i64::MAX,
        i64::MIN,
    ];
    check(&mut m, I64, &words, Sadd, i64::overflowing_add);
    check(&mut m, I64, &words, Ssub, i64::overflowing_sub);
    check(&mut m, I64, &words, Smul, i64::overflowing_mul);
    let halves = [0, 1, -1, 3, -7, 1 << 15, 46341, 1 << 17, i32::MAX, i32::MIN];
    check(&mut m, I32, &halves, Sadd, i32::overflowing_add);
    check(&mut m, I32, &halves, Ssub, i32::overflowing_sub);
    check(&mut m, I32, &halves, Smul, i32::overflowing_mul);
}

/// Sums and differences with a product, and a remainder next to its quotient.
#[test]
fn products_added_and_remainders_of_quotients() {
    let mut m = Module::new();
    macro_rules! check {
        ($ty:ident, $t:ty, $u:ty, $xs:expr) => {{
            let f = jit!(
                &mut m,
                fn($t, $t, $t) -> $t,
                &[$ty, $ty, $ty],
                &[$ty],
                |b, p| {
                    let t = b.ins().imul(p[0], p[1]);
                    let t = b.ins().iadd(t, p[2]);
                    let u = b.ins().imul(t, p[0]);
                    let t = b.ins().isub(p[1], u);
                    // A product minus something is no `msub`.
                    let u = b.ins().imul(t, p[2]);
                    let t = b.ins().isub(u, p[0]);
                    let d = b.ins().bor_imm(p[1], 2);
                    let q = b.ins().sdiv(t, d);
                    let r = b.ins().srem(t, d);
                    let uq = b.ins().udiv(t, d);
                    let ur = b.ins().urem(t, d);
                    let s = b.ins().bxor(q, r);
                    let s = b.ins().iadd(s, uq);
                    let s = b.ins().bxor(s, ur);
                    b.ins().return_(&[s]);
                }
            );
            for x in $xs {
                for y in $xs {
                    for z in $xs {
                        let t = x.wrapping_mul(y).wrapping_add(z);
                        let t = y.wrapping_sub(t.wrapping_mul(x));
                        let t = t.wrapping_mul(z).wrapping_sub(x);
                        let d = y | 2;
                        if t == <$t>::MIN && d == -1 {
                            continue;
                        }
                        let (ut, ud) = (t as $u, d as $u);
                        let s = ((t / d) ^ (t % d)).wrapping_add((ut / ud) as $t);
                        assert_eq!((x, y, z, f(x, y, z)), (x, y, z, s ^ (ut % ud) as $t));
                    }
                }
            }
        }};
    }
    check!(
        I64,
        i64,
        u64,
        [0i64, 1, -1, 7, -13, 1 << 40, i64::MIN, i64::MAX]
    );
    check!(
        I32,
        i32,
        u32,
        [0i32, 1, -1, 7, -13, 1 << 20, i32::MIN, i32::MAX]
    );
}

/// Branches on one bit, on the sign and on several bits of a value, each also
/// over more code than a bit test reaches.
#[test]
fn branches_on_bits() {
    let mut m = Module::new();
    for filler in [0, 4_500, 12_000] {
        for (mask, sign) in [(1i64, false), (1 << 63, false), (1 << 35, true), (6, true)] {
            let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
                let (yes, no) = (b.create_block(), b.create_block());
                let bits = b.ins().band_imm(p[0], mask);
                let c = match sign {
                    false => bits,
                    true => {
                        let x = b.ins().ishl_imm(p[0], 1);
                        let x = b.ins().iadd(x, bits);
                        b.ins().icmp_imm(IntCC::Slt, x, 0)
                    }
                };
                b.ins().brif(c, yes, &[], no, &[]);
                b.switch_to_block(no);
                let mut t = p[1];
                for k in 0..filler {
                    t = match k % 2 {
                        0 => b.ins().bxor(t, p[0]),
                        _ => b.ins().iadd(t, p[1]),
                    };
                }
                b.ins().return_(&[t]);
                b.switch_to_block(yes);
                let r = b.ins().iconst(I64, -5);
                b.ins().return_(&[r]);
            });
            for x in [0, 1, 2, 4, 1 << 35, 1 << 62, i64::MIN, -1, 1 << 34] {
                let yes = match sign {
                    false => x & mask != 0,
                    true => (x << 1).wrapping_add(x & mask) < 0,
                };
                let mut want = 11i64;
                for k in 0..filler {
                    want = if k % 2 == 0 {
                        want ^ x
                    } else {
                        want.wrapping_add(11)
                    };
                }
                let want = if yes { -5 } else { want };
                assert_eq!((filler, mask, x, f(x, 11)), (filler, mask, x, want));
            }
        }
    }
}

/// A division by zero, and that of the minimum by -1, end the process; their
/// neighbours do not. Each runs in a process of its own: this test again, told
/// by an environment variable what to divide.
#[test]
fn divisions_that_trap() {
    /// `STATUS_INTEGER_DIVIDE_BY_ZERO`, `STATUS_INTEGER_OVERFLOW` and
    /// `STATUS_ILLEGAL_INSTRUCTION`.
    #[cfg(windows)]
    const TRAPS: [u32; 3] = [0xc000_0094, 0xc000_0095, 0xc000_001d];
    /// Whether the processor ended the process, rather than a failed test.
    fn trapped(status: std::process::ExitStatus) -> bool {
        #[cfg(unix)]
        return std::os::unix::process::ExitStatusExt::signal(&status).is_some();
        #[cfg(windows)]
        return status.code().is_some_and(|c| TRAPS.contains(&(c as u32)));
    }
    const VAR: &str = "THINJIT_TEST_DIVIDE";
    let cases = [
        ("sdiv", 5i64, 0i64, true),
        ("sdiv", i64::MIN, -1, true),
        ("sdiv", i64::MIN, 1, false),
        ("sdiv", i64::MIN + 1, -1, false),
        ("sdiv", 1, -1, false),
        ("srem", 5, 0, true),
        ("udiv", 5, 0, true),
        ("udiv", i64::MIN, -1, false),
        ("urem", 5, 0, true),
        ("urem", i64::MIN, -1, false),
    ];
    if let Ok(k) = std::env::var(VAR) {
        let (op, x, y, _) = cases[k.parse::<usize>().unwrap()];
        #[cfg(target_os = "linux")]
        {
            unsafe extern "C" {
                fn prctl(option: i32, arg: u64) -> i32;
            }
            const PR_SET_DUMPABLE: i32 = 4;
            // No core dump, which takes a second.
            // SAFETY: it only clears a flag of this process.
            unsafe { prctl(PR_SET_DUMPABLE, 0) };
        }
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetErrorMode(mode: u32) -> u32;
            }
            const SEM_NOGPFAULTERRORBOX: u32 = 2;
            // No report, which may wait for someone to answer it.
            // SAFETY: it only sets a flag of this process.
            unsafe { SetErrorMode(SEM_NOGPFAULTERRORBOX) };
        }
        let mut m = Module::new();
        let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let r = match op {
                "sdiv" => b.ins().sdiv(p[0], p[1]),
                "srem" => b.ins().srem(p[0], p[1]),
                "udiv" => b.ins().udiv(p[0], p[1]),
                _ => b.ins().urem(p[0], p[1]),
            };
            b.ins().return_(&[r]);
        });
        // First: Rust's own division by zero is a panic.
        let got = f(x, y);
        let want = match op {
            "sdiv" => x / y,
            "srem" => x % y,
            "udiv" => (x as u64 / y as u64) as i64,
            _ => (x as u64 % y as u64) as i64,
        };
        assert_eq!((op, x, y, got), (op, x, y, want));
        return;
    }
    for (k, (op, x, y, traps)) in cases.into_iter().enumerate() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "divisions_that_trap"])
            .env(VAR, k.to_string())
            .output()
            .unwrap();
        let got = (trapped(out.status), out.status.success());
        assert_eq!((op, x, y, got), (op, x, y, (traps, !traps)));
    }
}

/// A loop of one block that swaps its floats for the next round and passes one
/// of this round's on when it ends.
#[test]
fn a_loop_passes_on_a_float_it_also_rotates() {
    thinjit::system_v! {
        extern "C" fn nothing(x: i64) -> i64 {
            x
        }
    }
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let h = m.declare_extern("nothing", sig.clone(), nothing as *const u8);
    let f = jit!(
        &mut m,
        fn(i64, f64, f64, f64) -> f64,
        &[I64, F64, F64, F64],
        &[F64],
        |b, p| {
            let (body, after) = (b.create_block(), b.create_block());
            let count = b.append_block_param(body, I64);
            let [x, y, z] = [(); 3].map(|()| b.append_block_param(body, F64));
            let last = b.append_block_param(after, F64);
            let zero = b.ins().iconst(I64, 0);
            b.ins().jump(body, &[zero, p[1], p[2], p[3]]);
            b.switch_to_block(body);
            let next = b.ins().iadd_imm(count, 1);
            let more = b.ins().icmp(IntCC::Slt, next, p[0]);
            b.ins().brif(more, body, &[next, y, z, x], after, &[y]);
            b.switch_to_block(after);
            let h = b.import_function(h, sig);
            b.ins().call(h, &[count]);
            // last * 100 + x * 10 + y
            let hundred = b.ins().f64const(100.0);
            let ten = b.ins().f64const(10.0);
            let a = b.ins().fmul(last, hundred);
            let c = b.ins().fmul(x, ten);
            let r = b.ins().fadd(a, c);
            let r = b.ins().fadd(r, y);
            b.ins().return_(&[r]);
        }
    );
    for (n, want) in [(1, 212.0), (2, 323.0), (3, 131.0), (4, 212.0)] {
        assert_eq!((n, f(n, 1.0, 2.0, 3.0)), (n, want));
    }
}

/// Branches on every comparison of doubles, with equal, unequal and unordered
/// ones, whichever way the code falls through, right after the comparison and
/// past a jump.
#[test]
fn branches_on_doubles() {
    let values = [0.0, -0.0, 1.5, -1.5, f64::INFINITY, f64::NAN];
    type Holds = fn(f64, f64) -> bool;
    let all: [(FloatCC, Holds); 8] = [
        (FloatCC::Eq, |x, y| x == y),
        (FloatCC::Ne, |x, y| x != y),
        (FloatCC::Lt, |x, y| x < y),
        (FloatCC::Le, |x, y| x <= y),
        (FloatCC::Gt, |x, y| x > y),
        (FloatCC::Ge, |x, y| x >= y),
        (FloatCC::Ordered, |x, y| !x.is_nan() && !y.is_nan()),
        (FloatCC::Unordered, |x, y| x.is_nan() || y.is_nan()),
    ];
    let mut m = Module::new();
    for (cc, holds) in all {
        for shape in 0..8 {
            let (yes_first, past_jump, with_args) =
                (shape & 1 != 0, shape & 2 != 0, shape & 4 != 0);
            let f = jit!(&mut m, fn(f64, f64) -> i64, &[F64, F64], &[I64], |b, p| {
                let c = b.ins().fcmp(cc, p[0], p[1]);
                if past_jump {
                    let on = b.create_block();
                    b.ins().jump(on, &[]);
                    b.switch_to_block(on);
                }
                let (one, two) = (b.ins().iconst(I64, 1), b.ins().iconst(I64, 2));
                let [yes, no, end] = [(); 3].map(|()| b.create_block());
                let r = b.append_block_param(end, I64);
                if with_args {
                    b.ins().brif(c, end, &[one], end, &[two]);
                } else {
                    b.ins().brif(c, yes, &[], no, &[]);
                }
                let mut arms = [(yes, one), (no, two)];
                if !yes_first {
                    arms.reverse();
                }
                for (block, v) in arms {
                    b.switch_to_block(block);
                    b.ins().jump(end, &[v]);
                }
                b.switch_to_block(end);
                b.ins().return_(&[r]);
            });
            for x in values {
                for y in values {
                    let want = if holds(x, y) { 1 } else { 2 };
                    assert_eq!(
                        (cc, shape, x.to_bits(), y.to_bits(), f(x, y)),
                        (cc, shape, x.to_bits(), y.to_bits(), want)
                    );
                }
            }
        }
    }
}

/// Doubles in variables without registers: stored and read back, the
/// register they came from written meanwhile, over a call, and where two ways
/// meet.
#[test]
fn doubles_read_back_from_slots() {
    thinjit::system_v! {
        extern "C" fn nothing(x: i64) -> i64 {
            x
        }
    }
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let h = m.declare_extern("nothing", sig.clone(), nothing as *const u8);
    let f = jit!(
        &mut m,
        fn(i64, f64, f64) -> f64,
        &[I64, F64, F64],
        &[F64],
        |b, p| {
            // Used more, these have the registers.
            let hot = [(); 3].map(|()| b.declare_var(F64));
            let [s, t] = [(); 2].map(|()| b.declare_var(F64));
            for v in hot {
                b.def_var(v, p[1]);
                for _ in 0..12 {
                    let x = b.use_var(v);
                    let y = b.ins().fadd(x, p[2]);
                    b.def_var(v, y);
                }
            }
            let x = b.ins().fmul(p[1], p[2]);
            b.def_var(s, p[1]); // written again at once
            b.def_var(s, x);
            let y = b.use_var(s);
            let y = b.ins().fadd(y, p[2]);
            b.def_var(t, y);
            let z = b.use_var(t);
            let w = b.use_var(s);
            let w = b.ins().fsub(z, w); // y
            b.def_var(s, w);
            let h = b.import_function(h, sig);
            b.ins().call(h, &[p[0]]);
            let [other, end] = [(); 2].map(|()| b.create_block());
            let a = b.use_var(s);
            let c = b.use_var(t);
            b.ins().brif(p[0], other, &[], end, &[]);
            b.switch_to_block(other);
            let d = b.ins().fadd(a, c);
            b.def_var(t, d);
            let d = b.use_var(t);
            let d = b.ins().fmul(d, d);
            b.def_var(s, d);
            b.ins().jump(end, &[]);
            b.switch_to_block(end);
            let (a, c) = (b.use_var(s), b.use_var(t));
            let c = b.ins().fmul(c, p[2]);
            let mut r = b.ins().fadd(a, c);
            for v in hot {
                let x = b.use_var(v);
                r = b.ins().fadd(r, x);
            }
            b.ins().return_(&[r]);
        }
    );
    let (x, y) = (3.0, 5.0);
    let hot = 3.0 * (x + 12.0 * y);
    let (s, t) = (y, x * y + y);
    assert_eq!(f(0, x, y), s + t * y + hot);
    let t = s + t;
    assert_eq!(f(1, x, y), t * t + t * y + hot);
}

/// A register that held a slot's double too is written by what an edge passes,
/// and as a variable's own: the slot is read again after that, not the register.
#[test]
fn slots_outlive_the_registers_that_held_the_same() {
    let mut m = Module::new();
    for shape in 0..3 {
        let f = jit!(
            &mut m,
            fn(i64, f64, f64) -> f64,
            &[I64, F64, F64],
            &[F64],
            |b, p| {
                // Used more, these have the registers.
                let hot = [(); 3].map(|()| b.declare_var(F64));
                for v in hot {
                    b.def_var(v, p[1]);
                    for _ in 0..12 {
                        let x = b.use_var(v);
                        let y = b.ins().fadd(x, p[2]);
                        b.def_var(v, y);
                    }
                }
                let s = b.declare_var(F64);
                let y = b.ins().fsub(p[1], p[2]);
                let x = b.ins().fmul(p[1], p[2]);
                b.def_var(s, x); // the last use of `x`
                let mut r;
                let [on, other] = [(); 2].map(|()| b.create_block());
                if shape < 2 {
                    let params = [(); 8].map(|()| b.append_block_param(on, F64));
                    let args = [p[1], p[2], y, p[1], p[2], y, p[1], p[2]];
                    if shape == 0 {
                        b.ins().jump(on, &args);
                    } else {
                        b.ins().brif(p[0], on, &args, other, &[]);
                    }
                    b.switch_to_block(on);
                    r = b.use_var(s);
                    for x in params {
                        r = b.ins().fsub(x, r);
                    }
                } else {
                    // The slot's double in a variable's register, then another.
                    let x = b.use_var(s);
                    b.def_var(hot[0], x);
                    b.def_var(hot[0], p[1]);
                    // Every other register written.
                    let xs = [1.0, 2.0, 3.0, 4.0, 5.0].map(|k| {
                        let k = b.ins().f64const(k);
                        b.ins().fadd(p[1], k)
                    });
                    r = xs.into_iter().reduce(|x, y| b.ins().fadd(x, y)).unwrap();
                }
                // Enough uses for the slot to be one.
                for _ in 0..4 {
                    let x = b.use_var(s);
                    r = b.ins().fmul(r, x);
                }
                for v in hot {
                    let x = b.use_var(v);
                    r = b.ins().fadd(r, x);
                }
                b.ins().return_(&[r]);
                if shape == 1 {
                    b.switch_to_block(other);
                    b.ins().return_(&[y]);
                }
            }
        );
        let (x, y) = (3.0, 5.0);
        let (s, one) = (x * y, x + 12.0 * y);
        let want = if shape < 2 {
            let z = x - y;
            let r = [x, y, z, x, y, z, x, y].iter().fold(s, |r, p| p - r);
            r * s * s * s * s + 3.0 * one
        } else {
            (5.0 * x + 15.0) * s * s * s * s + x + 2.0 * one
        };
        assert_eq!((shape, f(1, x, y)), (shape, want));
    }
}

/// A bit of a word just loaded, which a load folded into the `and` must leave
/// to the bit test.
#[test]
fn bits_tested_of_loads() {
    let mut m = Module::new();
    for bit in [3, 31, 32, 62, 63] {
        for (swap, select) in [(false, false), (true, false), (false, true)] {
            let f = jit!(&mut m, fn(*const i64) -> i64, &[I64], &[I64], |b, p| {
                let k = b.ins().iconst(I64, 1i64 << bit);
                let x = b.ins().load(I64, p[0], 8);
                let c = if swap {
                    b.ins().band(k, x)
                } else {
                    b.ins().band(x, k)
                };
                let (seven, nine) = (b.ins().iconst(I64, 7), b.ins().iconst(I64, 9));
                if select {
                    let r = b.ins().select(c, seven, nine);
                    b.ins().return_(&[r]);
                } else {
                    let (one, two) = (b.create_block(), b.create_block());
                    b.ins().brif(c, one, &[], two, &[]);
                    for (at, r) in [(one, seven), (two, nine)] {
                        b.switch_to_block(at);
                        b.ins().return_(&[r]);
                    }
                }
            });
            for x in (0..64).map(|k| 1i64 << k).chain([0, -1, !(1 << bit)]) {
                let words = [!x, x];
                let want = if x >> bit & 1 != 0 { 7 } else { 9 };
                assert_eq!(
                    (bit, swap, select, x, f(words.as_ptr())),
                    (bit, swap, select, x, want)
                );
            }
        }
    }
}

/// One bit set, cleared or flipped, with the constant on either side, used
/// again or not, and of a word just loaded or not.
#[test]
fn one_bit_changed() {
    type Make = fn(&mut FunctionBuilder, Value, Value) -> Value;
    type Same = fn(i64, i64) -> i64;
    let ops: [(&str, Make, Same); 3] = [
        ("and", |b, x, y| b.ins().band(x, y), |x, y| x & y),
        ("or", |b, x, y| b.ins().bor(x, y), |x, y| x | y),
        ("xor", |b, x, y| b.ins().bxor(x, y), |x, y| x ^ y),
    ];
    let mut m = Module::new();
    for (name, make, rust) in ops {
        for k in [0, 30, 31, 32, 47, 62, 63]
            .into_iter()
            .flat_map(|b| [1i64 << b, !(1 << b)])
            .chain([0xffff_ffff, 0x9000_0000])
        {
            for (swap, again, load) in (0..8).map(|n| (n & 1 != 0, n & 2 != 0, n & 4 != 0)) {
                let f = jit!(
                    &mut m,
                    fn(*const i64, i64) -> i64,
                    &[I64, I64],
                    &[I64],
                    |b, p| {
                        let c = b.ins().iconst(I64, k);
                        let x = if load {
                            b.ins().load(I64, p[0], 0)
                        } else {
                            p[1]
                        };
                        let r = if swap { make(b, c, x) } else { make(b, x, c) };
                        let r = if again { b.ins().isub(r, c) } else { r };
                        // Also read by a branch, from its register.
                        let (one, two) = (b.create_block(), b.create_block());
                        b.ins().brif(r, one, &[], two, &[]);
                        b.switch_to_block(one);
                        b.ins().return_(&[r]);
                        b.switch_to_block(two);
                        let r = b.ins().iadd_imm(r, 77);
                        b.ins().return_(&[r]);
                    }
                );
                for x in (0..64).map(|k| 1i64 << k).chain([0, -1, k, !k, i64::MAX]) {
                    let r = rust(x, k).wrapping_sub(if again { k } else { 0 });
                    let want = if r == 0 { 77 } else { r };
                    let got = f(&x, x);
                    assert_eq!(
                        (name, k, swap, again, load, x, got),
                        (name, k, swap, again, load, x, want)
                    );
                }
            }
        }
    }
}

/// The masked bits used again after they are compared; and a branch on all bits
/// but one.
#[test]
fn masked_bits_used_again() {
    let mut m = Module::new();
    let again = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let t = b.ins().band_imm(p[0], 7);
        let c = b.ins().icmp_imm(IntCC::Eq, t, 1);
        let r = b.ins().select(c, p[0], t);
        let r = b.ins().iadd(r, t);
        b.ins().return_(&[r]);
    });
    for x in -20..40 {
        let t = x & 7;
        assert_eq!((x, again(x)), (x, if t == 1 { x } else { t } + t));
    }
    for bit in [3, 31, 40, 63] {
        let others = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let k = b.ins().iconst(I64, !(1i64 << bit));
            let x = b.ins().iadd(p[0], p[1]);
            let c = b.ins().band(x, k);
            let r = b.ins().select(c, p[0], p[1]);
            b.ins().return_(&[r]);
        });
        for x in (0..64).map(|n| 1i64 << n).chain([0, -1]) {
            let want = if x & !(1 << bit) != 0 { x } else { 0 };
            assert_eq!((bit, x, others(x, 0)), (bit, x, want));
        }
    }
}

/// Both ways of a branch to one place, through blocks that only jump.
#[test]
fn branch_to_one_place() {
    let mut m = Module::new();
    for (far, float) in [(false, false), (true, false), (false, true), (true, true)] {
        let f = jit!(&mut m, fn(i64, f64) -> i64, &[I64, F64], &[I64], |b, p| {
            let [one, two, other, end] = [(); 4].map(|()| b.create_block());
            let c = match float {
                true => b.ins().fcmp(FloatCC::Eq, p[1], p[1]),
                false => b.ins().icmp_imm(IntCC::Sgt, p[0], 5),
            };
            b.ins().brif(c, one, &[], two, &[]);
            for at in [one, two] {
                b.switch_to_block(at);
                b.ins().jump(end, &[]);
            }
            if far {
                b.switch_to_block(other);
                b.ins().trap();
            }
            b.switch_to_block(end);
            let r = b.ins().iadd_imm(p[0], 1);
            b.ins().return_(&[r]);
            if !far {
                b.switch_to_block(other);
                b.ins().trap();
            }
        });
        for (x, y) in [(1, 1.0), (9, f64::NAN)] {
            assert_eq!((far, float, x, f(x, y)), (far, float, x, x + 1));
        }
    }
}

/// Some bits compared with a tag: for a branch or a value, with `x` used
/// again (so not overwritten) or not.
#[test]
fn masked_bits_compared() {
    let mut m = Module::new();
    for (mask, tag) in [
        (7, 1),
        (7, 7),
        (1, 1),
        (255, 200),
        (1023, 1000),
        (5, 5),
        (5, 1),
        (5, 4),
        (5, 2),
        (6, 4),
        (-8, 8),
        (-8, -8),
        (i32::MIN as i64, i32::MIN as i64),
        (-2, 6),
        (7, 8),
        (7, -1),
        (i32::MAX as i64, 3),
    ] {
        for (cc, again, branch) in (0..8).map(|k| {
            (
                if k & 1 == 0 { IntCC::Eq } else { IntCC::Ne },
                k & 2 != 0,
                k & 4 != 0,
            )
        }) {
            let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
                let x = b.ins().iadd_imm(p[0], 1);
                let t = b.ins().band_imm(x, mask);
                let c = b.ins().icmp_imm(cc, t, tag);
                let x = if again { x } else { p[0] };
                if branch {
                    let (one, two) = (b.create_block(), b.create_block());
                    b.ins().brif(c, one, &[], two, &[]);
                    b.switch_to_block(one);
                    b.ins().return_(&[x]);
                    b.switch_to_block(two);
                    let r = b.ins().bnot(x);
                    b.ins().return_(&[r]);
                } else {
                    let c = b.ins().uextend(I64, c);
                    let r = b.ins().iadd(x, c);
                    b.ins().return_(&[r]);
                }
            });
            for p in (-20..1100).chain([
                i64::MIN,
                i64::MAX,
                1 << 32,
                0xffff_fffe,
                0xffff_fff8,
                0x7fff_ffff,
                -(1 << 32) + 7,
                1 << 31,
                (1 << 31) + 2,
                -(1 << 31),
            ]) {
                let x = p.wrapping_add(1);
                let c = (x & mask == tag) == (cc == IntCC::Eq);
                let y = if again { x } else { p };
                let want = match (branch, c) {
                    (true, true) => y,
                    (true, false) => !y,
                    (false, c) => y.wrapping_add(c as i64),
                };
                assert_eq!(
                    (mask, tag, cc, again, branch, p, f(p)),
                    (mask, tag, cc, again, branch, p, want)
                );
            }
        }
    }
}

/// A bit of a constant, where the other constant is an immediate.
#[test]
fn bits_tested_of_constants() {
    let mut m = Module::new();
    for (x, y) in [
        (5, 1i64 << 40),
        (-1, 1 << 40),
        (1 << 40, 1 << 40),
        (1 << 41, 1 << 40),
    ] {
        for swap in [false, true] {
            let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
                let (kx, ky) = (b.ins().iconst(I64, x), b.ins().iconst(I64, y));
                let c = if swap {
                    b.ins().band(ky, kx)
                } else {
                    b.ins().band(kx, ky)
                };
                let r = b.ins().select(c, p[0], p[1]);
                b.ins().return_(&[r]);
            });
            assert_eq!(
                (x, y, swap, f(3, 4)),
                (x, y, swap, if x & y != 0 { 3 } else { 4 })
            );
        }
    }
}

/// `x & y` read by a branch, a `select` or a comparison with 0: no bool, and a
/// single bit is no constant either, unless it is used again.
#[test]
fn bits_tested_for_the_next_instruction() {
    let mut jm = Module::new();
    for user in 0..6 {
        for (swap, again) in [(false, false), (true, false), (false, true)] {
            for bit in (0..65).map(|k| if k == 64 { None } else { Some(k) }) {
                let f = jit!(&mut jm, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
                    let m = match bit {
                        Some(k) => b.ins().iconst(I64, 1i64 << k),
                        None => p[1],
                    };
                    let c = if swap {
                        b.ins().band(m, p[0])
                    } else {
                        b.ins().band(p[0], m)
                    };
                    let c = match user {
                        0 | 1 => c,
                        2 | 3 => b.ins().icmp_imm(IntCC::Eq, c, 0),
                        _ => b.ins().icmp_imm(IntCC::Ne, c, 0),
                    };
                    let r = if user % 2 == 0 {
                        let (one, two) = (b.create_block(), b.create_block());
                        let end = b.create_block();
                        let r = b.append_block_param(end, I64);
                        b.ins().brif(c, one, &[], two, &[]);
                        for (at, k) in [(one, 7), (two, 9)] {
                            b.switch_to_block(at);
                            let k = b.ins().iconst(I64, k);
                            b.ins().jump(end, &[k]);
                        }
                        b.switch_to_block(end);
                        r
                    } else {
                        let (k7, k9) = (b.ins().iconst(I64, 7), b.ins().iconst(I64, 9));
                        b.ins().select(c, k7, k9)
                    };
                    let r = if again { b.ins().bxor(r, m) } else { r };
                    b.ins().return_(&[r]);
                });
                let mut xs = vec![0, -1, i64::MIN, i64::MAX, 0x5555_5555_5555_5555];
                xs.extend((0..64).map(|k| 1i64 << k));
                for x in xs {
                    for y in [0, 1, -1, 1 << 40] {
                        let m = bit.map_or(y, |k| 1 << k);
                        let set = if (2..4).contains(&user) {
                            x & m == 0
                        } else {
                            x & m != 0
                        };
                        let want = if set { 7 } else { 9 } ^ if again { m } else { 0 };
                        let got = f(x, y);
                        assert_eq!(
                            (user, swap, again, bit, x, y, got),
                            (user, swap, again, bit, x, y, want)
                        );
                    }
                }
            }
        }
    }
}

/// A loop's next values made from its parameters in every operand position, in
/// a loop tested first and one tested last.
#[test]
fn next_values_from_either_operand() {
    type Make = fn(&mut FunctionBuilder, Value, Value) -> Value;
    type Same = fn(i64, i64) -> i64;
    let all: [(&str, Make, Same); 12] = [
        (
            "x - k",
            |b, x, k| b.ins().isub(x, k),
            |x, k| x.wrapping_sub(k),
        ),
        (
            "k - x",
            |b, x, k| b.ins().isub(k, x),
            |x, k| k.wrapping_sub(x),
        ),
        (
            "k + x",
            |b, x, k| b.ins().iadd(k, x),
            |x, k| k.wrapping_add(x),
        ),
        (
            "k * x",
            |b, x, k| b.ins().imul(k, x),
            |x, k| k.wrapping_mul(x),
        ),
        ("x - x", |b, x, _| b.ins().isub(x, x), |_, _| 0),
        (
            "x + x",
            |b, x, _| b.ins().iadd(x, x),
            |x, _| x.wrapping_add(x),
        ),
        (
            "k << x",
            |b, x, k| b.ins().ishl(k, x),
            |x, k| k.wrapping_shl(x as u32),
        ),
        (
            "x << k",
            |b, x, k| b.ins().ishl(x, k),
            |x, k| x.wrapping_shl(k as u32),
        ),
        (
            "x < k ? k : x",
            |b, x, k| {
                let c = b.ins().icmp(IntCC::Slt, x, k);
                b.ins().select(c, k, x)
            },
            |x, k| x.max(k),
        ),
        (
            "x ? k : 5",
            |b, x, k| {
                let five = b.ins().iconst(I64, 5);
                b.ins().select(x, k, five)
            },
            |x, k| if x != 0 { k } else { 5 },
        ),
        (
            "k / (x | 1)",
            |b, x, k| {
                let d = b.ins().bor_imm(x, 1);
                b.ins().udiv(k, d)
            },
            |x, k| (k as u64 / (x | 1) as u64) as i64,
        ),
        (
            "x % 7",
            |b, x, _| {
                let seven = b.ins().iconst(I64, 7);
                b.ins().srem(x, seven)
            },
            |x, _| x % 7,
        ),
    ];
    let mut m = Module::new();
    for (name, make, rust) in all {
        for last in [false, true] {
            let f = jit!(
                &mut m,
                fn(i64, i64, i64) -> i64,
                &[I64, I64, I64],
                &[I64],
                |b, p| {
                    let [head, body, exit] = [(); 3].map(|()| b.create_block());
                    let [i, x] = [(); 2].map(|()| b.append_block_param(head, I64));
                    let r = b.append_block_param(exit, I64);
                    let zero = b.ins().iconst(I64, 0);
                    b.ins().jump(head, &[zero, p[1]]);
                    b.switch_to_block(head);
                    if last {
                        let x2 = make(b, x, p[2]);
                        let i2 = b.ins().iadd_imm(i, 1);
                        let more = b.ins().icmp(IntCC::Slt, i2, p[0]);
                        b.ins().brif(more, head, &[i2, x2], exit, &[x2]);
                        b.switch_to_block(body);
                        b.ins().trap();
                    } else {
                        let more = b.ins().icmp(IntCC::Slt, i, p[0]);
                        b.ins().brif(more, body, &[], exit, &[x]);
                        b.switch_to_block(body);
                        let x2 = make(b, x, p[2]);
                        let i2 = b.ins().iadd_imm(i, 1);
                        b.ins().jump(head, &[i2, x2]);
                    }
                    b.switch_to_block(exit);
                    b.ins().return_(&[r]);
                }
            );
            for n in [0, 1, 2, 5] {
                for x in [0, 1, -3, 1000] {
                    for k in [2, -1, 12345] {
                        let rounds = if last { n.max(1) } else { n };
                        let want = (0..rounds).fold(x, |x, _| rust(x, k));
                        assert_eq!(
                            (name, last, n, x, k, f(n, x, k)),
                            (name, last, n, x, k, want)
                        );
                    }
                }
            }
        }
    }
}

/// A loop's counter read after the next one is made, through an address or a
/// stack slot, and a variable passed on as it is.
#[test]
fn counters_read_after_the_next_is_made() {
    let mut m = Module::new();
    for form in 0..4 {
        for last in [false, true] {
            let f = jit!(
                &mut m,
                fn(*const i64, i64) -> i64,
                &[I64, I64],
                &[I64],
                |b, p| {
                    let [head, body, exit] = [(); 3].map(|()| b.create_block());
                    let [i, sum] = [(); 2].map(|()| b.append_block_param(head, I64));
                    let r = b.append_block_param(exit, I64);
                    let var = b.declare_var(I64);
                    b.def_var(var, p[1]);
                    let zero = b.ins().iconst(I64, 0);
                    b.ins().jump(head, &[zero, zero]);
                    b.switch_to_block(head);
                    if !last {
                        let more = b.ins().icmp(IntCC::Slt, i, p[1]);
                        b.ins().brif(more, body, &[], exit, &[sum]);
                        b.switch_to_block(body);
                    }
                    let slot = b.create_stack_slot(8);
                    let a = match form {
                        0 => {
                            let t = b.ins().ishl_imm(i, 3);
                            b.ins().iadd(p[0], t)
                        }
                        1 => b.ins().iadd(i, p[0]),
                        _ => {
                            b.ins().stack_store(i, slot, 0);
                            p[0]
                        }
                    };
                    let i2 = b.ins().iadd_imm(i, 1);
                    let x = match form {
                        0 => b.ins().load(I64, a, 0),
                        1 => b.ins().uload8(I64, a, 0),
                        2 => b.ins().stack_load(I64, slot, 0),
                        _ => b.use_var(var),
                    };
                    let sum2 = match form {
                        3 => x,
                        _ => b.ins().iadd(sum, x),
                    };
                    if last {
                        let more = b.ins().icmp(IntCC::Slt, i2, p[1]);
                        b.ins().brif(more, head, &[i2, sum2], exit, &[sum2]);
                        b.switch_to_block(body);
                        b.ins().trap();
                    } else {
                        b.ins().jump(head, &[i2, sum2]);
                    }
                    b.switch_to_block(exit);
                    // Enough uses for the variable to have a register.
                    let mut r = r;
                    for _ in 0..4 {
                        let x = b.use_var(var);
                        r = b.ins().iadd(r, x);
                    }
                    b.ins().return_(&[r]);
                }
            );
            let xs: [i64; 4] = [0x0102_0304_0506_0708, -5, 77, 1 << 40];
            for n in 1..=4i64 {
                let each = |i: i64| match form {
                    0 => xs[i as usize],
                    1 => i64::from(xs[0].to_le_bytes()[i as usize]),
                    _ => i,
                };
                let sum = if form == 3 {
                    n
                } else {
                    (0..n).map(each).sum::<i64>()
                };
                assert_eq!(
                    (form, last, n, f(xs.as_ptr(), n)),
                    (form, last, n, sum + 4 * n)
                );
            }
        }
    }
}

/// Bools joined with `band`, `bor` and `bxor`, as front ends write `x == 3 ||
/// y < 5`: the code generators leave the second comparison to the flags of the
/// first, make one of two with constants that differ in a bit, or branch twice.
/// Each value is made along with what it is for every input.
struct Joins<'a, 'b> {
    b: &'a mut FunctionBuilder<'b>,
    rng: u64,
    /// The inputs: two integers and two doubles.
    inputs: &'a [(i64, i64, f64, f64)],
    params: Vec<Value>,
    /// Bools made, with what they are.
    bools: Vec<(Value, Vec<bool>)>,
    /// What the function returns, besides the last bool: of each bool that is
    /// read once more.
    sum: (Value, Vec<i64>),
    /// Blocks that are entered never, to be filled.
    cold: Vec<thinjit::Block>,
    /// The sum of the two integers, made right before the first compare.
    fresh: Option<Value>,
    /// Values that take the registers, read last and often.
    crowd: Vec<Value>,
    /// For each input, whether the function stores a 1 in the third word.
    marks: Vec<bool>,
}

/// The kinds of `Joins::leaf_of`.
const LEAVES: u64 = 15;

impl<'a, 'b> Joins<'a, 'b> {
    fn new(
        b: &'a mut FunctionBuilder<'b>,
        p: &[Value],
        rng: u64,
        inputs: &'a [(i64, i64, f64, f64)],
    ) -> Self {
        let zero = b.ins().iconst(I64, 0);
        Joins {
            b,
            rng: rng.wrapping_mul(0x9e37_79b9_7f4a_7c15),
            inputs,
            params: p.to_vec(),
            bools: Vec::new(),
            sum: (zero, vec![0; inputs.len()]),
            cold: Vec::new(),
            fresh: None,
            crowd: Vec::new(),
            marks: vec![false; inputs.len()],
        }
    }

    fn crowd(&mut self) {
        for k in 0..16 {
            let v = self.b.ins().iadd_imm(self.params[4], 1000 * k + 7);
            self.crowd.push(v);
        }
    }

    /// The end of the function, with the sum of all of `crowd`, five times: so
    /// others are the ones without a register.
    fn finish(&mut self) {
        for (k, v) in std::mem::take(&mut self.crowd).into_iter().enumerate() {
            for _ in 0..5 {
                self.sum.0 = self.b.ins().iadd(self.sum.0, v);
                for s in &mut self.sum.1 {
                    *s = s.wrapping_add(1000 * k as i64 + 8);
                }
            }
        }
        self.b.ins().return_(&[self.sum.0]);
        for at in std::mem::take(&mut self.cold) {
            self.b.switch_to_block(at);
            self.b.ins().return_(&[self.params[4]]);
        }
    }

    /// Two compares of the kinds given with nothing between them, joined for a
    /// branch, and the first one tested again.
    fn two(&mut self, first: u64, second: u64) {
        if self.below(2) == 0 {
            self.crowd();
        }
        self.fresh = Some(self.b.ins().iadd(self.params[0], self.params[1]));
        self.leaf_of(first);
        let (x, is) = self.bools.pop().expect("a bool");
        self.leaf_of(second);
        self.tags(x, &is);
        for (s, &is) in self.sum.1.iter_mut().zip(&is) {
            *s = s.wrapping_add(if is { 1000 } else { 2000 });
        }
        self.finish();
    }
    fn below(&mut self, n: u64) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 8) % n
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u64) as usize]
    }

    fn cc(&mut self) -> IntCC {
        use IntCC::*;
        let ordered = self.pick(&[Slt, Sge, Sgt, Sle, Ult, Uge, Ugt, Ule]);
        self.pick(&[Eq, Eq, Ne, ordered])
    }

    /// Compares one of the integers, in type `ty`, with `k`.
    fn against(&mut self, ty: Type, cc: IntCC, which: usize, k: i64) {
        let x = match ty {
            I64 => self.params[which],
            _ => self.b.ins().ireduce(ty, self.params[which]),
        };
        let k = k << (64 - ty.bits()) >> (64 - ty.bits());
        let y = self.b.ins().iconst(ty, k);
        let flip = self.below(8) == 0;
        let v = if flip {
            self.b.ins().icmp(cc, y, x)
        } else {
            self.b.ins().icmp(cc, x, y)
        };
        let is = (self.inputs.iter())
            .map(|i| {
                let x = [i.0, i.1][which] << (64 - ty.bits()) >> (64 - ty.bits());
                if flip {
                    compare(cc, k, x)
                } else {
                    compare(cc, x, k)
                }
            })
            .collect();
        self.bools.push((v, is));
    }

    /// A bool of its own.
    fn leaf(&mut self) {
        let kind = self.below(LEAVES);
        self.leaf_of(kind);
    }

    fn leaf_of(&mut self, kind: u64) {
        let inputs = self.inputs;
        let which = self.below(2) as usize;
        match kind {
            0 => {
                let k = self.pick(&[0, 3, 11, 31, 32, -1, -32]);
                let cc = self.cc();
                self.against(I64, cc, which, k);
            }
            // Often two with constants that differ in one bit, or by one.
            1..6 => {
                let ty = self.pick(&[I64, I64, I32, I8]);
                let k = self.pick(&[0, 1, 3, 11, 19, 31, 32, 48, -1, -31, -32, 4096, 1 << 40]);
                let cc = self.cc();
                self.against(ty, cc, which, k);
                let more = self.below(3);
                for _ in 0..more {
                    self.filler();
                    let by = self.pick(&[1, 2, 8, 16, 32, -8, 5, 1 << 33, i64::MIN]);
                    let cc = self.pick(&[cc, cc, cc, IntCC::Eq, IntCC::Ult]);
                    let op = self.op();
                    self.against(ty, cc, which, k.wrapping_add(by));
                    self.join(op);
                }
            }
            6 => {
                let cc = self.cc();
                let v = self.b.ins().icmp(cc, self.params[0], self.params[1]);
                let is = inputs.iter().map(|i| compare(cc, i.0, i.1)).collect();
                self.bools.push((v, is));
            }
            7 => {
                // Bits: all of some, or none.
                let m = self.pick(&[1, 7, 8, 255, i64::MIN]);
                let k = self.pick(&[0, 0, 1, m]);
                let cc = self.pick(&[IntCC::Eq, IntCC::Ne]);
                let x = self.b.ins().band_imm(self.params[which], m);
                let v = self.b.ins().icmp_imm(cc, x, k);
                let is = (inputs.iter())
                    .map(|i| compare(cc, [i.0, i.1][which] & m, k))
                    .collect();
                self.bools.push((v, is));
            }
            8 | 9 => {
                use FloatCC::*;
                let cc = self.pick(&[Eq, Ne, Lt, Le, Gt, Ge, Ordered, Unordered]);
                let v = self.b.ins().fcmp(cc, self.params[2], self.params[3]);
                let is = (inputs.iter())
                    .map(|&(.., x, y)| match cc {
                        Eq => x == y,
                        Ne => x != y,
                        Lt => x < y,
                        Le => x <= y,
                        Gt => x > y,
                        Ge => x >= y,
                        Ordered => !x.is_nan() && !y.is_nan(),
                        Unordered => x.is_nan() || y.is_nan(),
                    })
                    .collect();
                self.bools.push((v, is));
            }
            // An integer from memory, read only here.
            10 | 11 => {
                let cc = self.cc();
                let x = (self.b.ins()).load(I64, self.params[5], 8 * which as i32);
                let k = self.pick(&[0, 3, 11, 32, -1]);
                let of = |i: &(i64, i64, f64, f64)| [i.0, i.1][which];
                let (v, is) = if self.below(2) == 0 {
                    let v = self.b.ins().icmp_imm(cc, x, k);
                    (v, inputs.iter().map(|i| compare(cc, of(i), k)).collect())
                } else {
                    let v = self.b.ins().icmp(cc, self.params[1 - which], x);
                    let other = |i: &(i64, i64, f64, f64)| [i.1, i.0][which];
                    let is = (inputs.iter()).map(|i| compare(cc, other(i), of(i)));
                    (v, is.collect())
                };
                self.bools.push((v, is));
            }
            12 if self.fresh.is_some() => {
                let x = self.fresh.expect("a sum");
                let cc = self.cc();
                let k = self.pick(&[0, 3, 11, 32, -1]);
                let v = self.b.ins().icmp_imm(cc, x, k);
                let is = (inputs.iter())
                    .map(|i| compare(cc, i.0.wrapping_add(i.1), k))
                    .collect();
                self.bools.push((v, is));
            }
            13 => {
                let (_, v) = self.b.ins().sadd_overflow(self.params[0], self.params[1]);
                let is = (inputs.iter())
                    .map(|i| i.0.checked_add(i.1).is_none())
                    .collect();
                self.bools.push((v, is));
            }
            _ => {
                let k = self.below(2);
                let v = self.b.ins().iconst(I8, k as i64);
                self.bools.push((v, vec![k == 1; inputs.len()]));
            }
        }
    }

    fn op(&mut self) -> u64 {
        self.pick(&[0, 0, 0, 1, 1, 1, 2])
    }

    /// Joins the last two bools by `op`.
    fn join(&mut self, op: u64) {
        let (y, is_y) = self.bools.pop().expect("a bool");
        let (x, is_x) = self.bools.pop().expect("two bools");
        for (v, is) in [(x, &is_x), (y, &is_y)] {
            if self.below(6) == 0 {
                self.read(v, is);
            }
        }
        let (mut p, q) = if self.below(2) == 0 { (x, y) } else { (y, x) };
        // No bool any more, until joined with one.
        if op == 0 && self.below(6) == 0 {
            let k = self.pick(&[2, 4, 126, -2]);
            let k = self.b.ins().iconst(I8, k);
            p = match self.below(2) {
                0 => self.b.ins().bor(p, k),
                _ => self.b.ins().bxor(k, p),
            };
        }
        let v = match op {
            0 => self.b.ins().band(p, q),
            1 => self.b.ins().bor(p, q),
            _ => self.b.ins().bxor(p, q),
        };
        let is = (is_x.iter().zip(&is_y))
            .map(|(&x, &y)| match op {
                0 => x & y,
                1 => x | y,
                _ => x ^ y,
            })
            .collect();
        self.bools.push((v, is));
    }

    /// Counts `v` in the result.
    fn read(&mut self, v: Value, is: &[bool]) {
        let w = self.b.ins().uextend(I64, v);
        let s = self.b.ins().imul_imm(self.sum.0, 3);
        self.sum.0 = self.b.ins().iadd(s, w);
        for (s, &is) in self.sum.1.iter_mut().zip(is) {
            *s = s.wrapping_mul(3).wrapping_add(i64::from(is));
        }
    }

    /// Something between: the end of a block, or instructions that keep the
    /// flags or do not.
    fn filler(&mut self) {
        match self.below(12) {
            0 | 1 => {
                let next = self.b.create_block();
                if self.below(4) == 0 {
                    self.b.set_cold_block(next);
                }
                self.b.ins().jump(next, &[]);
                self.b.switch_to_block(next);
            }
            2 => {
                self.sum.0 = self.b.ins().iadd(self.sum.0, self.params[0]);
                for (s, i) in self.sum.1.iter_mut().zip(self.inputs) {
                    *s = s.wrapping_add(i.0);
                }
            }
            3 => {
                let c = (self.b.ins()).icmp(IntCC::Slt, self.params[0], self.params[1]);
                let [x, y] = [self.params[0], self.params[1]];
                let v = self.b.ins().select(c, x, y);
                self.sum.0 = self.b.ins().bxor(self.sum.0, v);
                for (s, i) in self.sum.1.iter_mut().zip(self.inputs) {
                    *s ^= i.0.min(i.1);
                }
            }
            4 => {
                // A branch that always goes one way.
                let next = self.b.create_block();
                let never = self.b.create_block();
                let c = self.b.ins().icmp_imm(IntCC::Eq, self.params[4], 0);
                self.b.ins().brif(c, never, &[], next, &[]);
                self.cold.push(never);
                self.b.switch_to_block(next);
            }
            5 => {
                // The last bool, or whether it is false.
                let (v, is) = self.bools.pop().expect("a bool");
                let cc = self.pick(&[IntCC::Eq, IntCC::Ne]);
                let v = self.b.ins().icmp_imm(cc, v, 0);
                let is = is.iter().map(|&is| is == (cc == IntCC::Ne)).collect();
                self.bools.push((v, is));
            }
            _ => {}
        }
    }

    /// `if v == 3 || v == 5 { if v == 3 { … } else { … } } else { … }`, or with
    /// `and` the other way around, where `x` is the first compare; with the
    /// steps that may come between, and one block for two of the ways at times.
    fn tags(&mut self, x: Value, is_x: &[bool]) {
        while self.bools.len() > 1 {
            let op = self.op();
            self.join(op);
        }
        let (y, is_y) = self.bools.pop().expect("a bool");
        let or = self.below(2) == 0;
        let (p, q) = if self.below(2) == 0 { (x, y) } else { (y, x) };
        let c = if or {
            self.b.ins().bor(p, q)
        } else {
            self.b.ins().band(p, q)
        };
        let [side, one, two, three, join, detour] = [(); 6].map(|()| self.b.create_block());
        let r = self.b.append_block_param(join, I64);
        // A second way to the side block, at times: from where the other leads.
        let twice = self.below(6) == 0;
        let away = if twice { detour } else { three };
        let (then, other) = if or { (side, away) } else { (away, side) };
        self.b.ins().brif(c, then, &[], other, &[]);
        let side_first = self.below(4) != 0;
        let same = self.below(4) == 0;
        let again = self.below(8) == 0;
        let second = self.below(4) == 0;
        let fill_side = |j: &mut Self| {
            j.b.switch_to_block(side);
            // Something else there, at times: the mark that the test looks for.
            if again {
                j.b.ins().store(j.params[4], j.params[5], 16);
            }
            // The first compare again, or the second.
            let (t, e) = (one, if same { three } else { two });
            j.b.ins().brif(if second { y } else { x }, t, &[], e, &[]);
        };
        if side_first {
            fill_side(self);
        }
        for (at, k) in [(one, 3000), (two, 4000), (three, 5000)] {
            self.b.switch_to_block(at);
            let v = self.b.ins().iadd_imm(self.sum.0, k);
            self.b.ins().jump(join, &[v]);
        }
        if !side_first {
            fill_side(self);
        }
        self.b.switch_to_block(detour);
        if twice {
            let z = self.b.ins().icmp_imm(IntCC::Slt, self.params[0], 12);
            self.b.ins().brif(z, side, &[], three, &[]);
        } else {
            self.b.ins().return_(&[self.params[4]]);
        }
        self.b.switch_to_block(join);
        self.sum.0 = r;
        for (k, (s, i)) in self.sum.1.iter_mut().zip(self.inputs).enumerate() {
            let (x, y) = (is_x[k], is_y[k]);
            let by_side = if or { x || y } else { !(x && y) } || twice && i.0 < 12;
            self.marks[k] |= by_side && again;
            // (1000 or 2000 for `x` is added below.)
            let k = match (by_side, if second { y } else { x }) {
                (true, true) => 3000,
                (true, false) if !same => 4000,
                _ => 5000,
            };
            *s = s.wrapping_add(k - if x { 1000 } else { 2000 });
        }
    }

    fn function(&mut self) {
        if self.below(4) == 0 {
            self.crowd();
        }
        self.leaf();
        for _ in 0..self.below(5) {
            self.filler();
            self.leaf();
            self.filler();
            // Two left to be joined later, at times.
            while self.bools.len() > 1 && self.below(5) != 0 {
                let op = self.op();
                self.join(op);
                self.filler();
            }
        }
        while self.bools.len() > 1 {
            let op = self.op();
            self.join(op);
        }
        let last = self.below(3) == 0;
        if last {
            self.leaf();
        }
        let (v, is) = self.bools.pop().expect("a bool");
        let end = self.below(6);
        if last && self.below(2) == 0 {
            self.leaf();
            self.tags(v, &is);
        } else if end < 4 {
            // Arms with and without moves.
            let [one, two, join] = [(); 3].map(|()| self.b.create_block());
            let r = self.b.append_block_param(join, I64);
            let [x, y] = [1000, 2000].map(|k| self.b.ins().iadd_imm(self.sum.0, k));
            match end {
                0 => self.b.ins().brif(v, one, &[], two, &[]),
                1 => self.b.ins().brif(v, join, &[x], two, &[]),
                2 => self.b.ins().brif(v, one, &[], join, &[y]),
                _ => self.b.ins().brif(v, join, &[x], join, &[y]),
            };
            if self.below(4) == 0 {
                let cold = self.pick(&[one, two]);
                self.b.set_cold_block(cold);
            }
            for (at, v) in [(one, x), (two, y)] {
                self.b.switch_to_block(at);
                self.b.ins().jump(join, &[v]);
            }
            self.b.switch_to_block(join);
            self.sum.0 = r;
        } else {
            let [x, y] = [1000, 2000].map(|k| self.b.ins().iadd_imm(self.sum.0, k));
            self.sum.0 = self.b.ins().select(v, x, y);
        }
        for (s, &is) in self.sum.1.iter_mut().zip(&is) {
            *s = s.wrapping_add(if is { 1000 } else { 2000 });
        }
        if end == 5 && self.bools.is_empty() {
            self.read(v, &is);
        }
        self.finish();
    }
}

fn compare(cc: IntCC, x: i64, y: i64) -> bool {
    match cc {
        IntCC::Eq => x == y,
        IntCC::Ne => x != y,
        IntCC::Slt => x < y,
        IntCC::Sge => x >= y,
        IntCC::Sgt => x > y,
        IntCC::Sle => x <= y,
        IntCC::Ult => (x as u64) < y as u64,
        IntCC::Uge => x as u64 >= y as u64,
        IntCC::Ugt => x as u64 > y as u64,
        IntCC::Ule => x as u64 <= y as u64,
    }
}

#[test]
fn joined_bools() {
    let some = [
        0,
        1,
        3,
        4,
        11,
        12,
        19,
        27,
        31,
        32,
        48,
        56,
        -1,
        -23,
        -31,
        -32,
        4096,
        4104,
        1 << 40,
        (1 << 40) + 3,
        i64::MIN,
        i64::MIN + 11,
        i64::MAX,
        (1 << 40) + 11,
    ];
    let floats = [(1.0, 2.0), (2.0, 1.0), (1.0, 1.0), (f64::NAN, 1.0)];
    let mut inputs = Vec::new();
    for (k, &x) in some.iter().enumerate() {
        for j in [0, 1, 5, 12] {
            let (f, g) = floats[(k + j) % 4];
            inputs.push((x, some[(k + j) % some.len()], f, g));
        }
    }
    let mut m = Module::new();
    // Every two kinds with nothing between, 12 times; and random ones.
    let two = (0..LEAVES * LEAVES * 12).map(|n| Some((n % LEAVES, n / LEAVES % LEAVES)));
    for (seed, two) in (1u64..).zip(two.chain((0..3000).map(|_| None))) {
        // Many in one module, which maps memory for each.
        if seed % 200 == 0 {
            m = Module::new();
        }
        let params = [I64, I64, F64, F64, I64, I64];
        let mut want = Vec::new();
        let (id, func) = build(&mut m, "f", &params, &[I64], |b, p| {
            let mut j = Joins::new(b, p, seed, &inputs);
            match two {
                Some((first, second)) => j.two(first, second),
                None => j.function(),
            }
            want = j.sum.1.into_iter().zip(j.marks).collect();
        });
        m.define_function(id, &func)
            .unwrap_or_else(|e| panic!("{e}\n{func}"));
        m.finalize().unwrap();
        let p = m.get_function(id).unwrap();
        // SAFETY: the signature is the one it was built with.
        let f: thinjit::system_v!(extern "C" fn(i64, i64, f64, f64, i64, *mut i64) -> i64) =
            unsafe { std::mem::transmute(p) };
        for (&(x, y, p, q), &(want, mark)) in inputs.iter().zip(&want) {
            let mut words = [x, y, 0];
            let got = f(x, y, p, q, 1, words.as_mut_ptr());
            let want = (want, [x, y, i64::from(mark)]);
            assert_eq!(
                (seed, x, y, p.to_bits(), q.to_bits(), (got, words)),
                (seed, x, y, p.to_bits(), q.to_bits(), want),
                "{func}"
            );
        }
    }
}

/// A load after a `try_call` reads memory again: the callee may have written
/// it, though the function stored there just before.
#[test]
fn a_try_call_may_write_memory() {
    thinjit::system_v! {
        extern "C" fn write9(p: i64) -> i64 {
            // SAFETY: `p` is the address of the test's own `i64`.
            unsafe { *(p as *mut i64) = 9 };
            0
        }
    }
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let w = m.declare_extern("write9", sig.clone(), write9 as *const u8);
    let (id, func) = build(&mut m, "f", &[I64], &[I64], |b, p| {
        let callee = b.import_function(w, sig.clone());
        let ok = b.create_block();
        b.append_block_param(ok, I64);
        let pad = b.create_block();
        let five = b.ins().iconst(I64, 5);
        b.ins().store(five, p[0], 0);
        b.ins().try_call(callee, &[p[0]], ok, &[], pad, &[]);
        b.switch_to_block(ok);
        let got = b.ins().load(I64, p[0], 0);
        b.ins().return_(&[got]);
        b.switch_to_block(pad);
        b.ins().return_(&[five]);
    });
    m.define_function(id, &func).unwrap();
    m.finalize().unwrap();
    // SAFETY: `f` is `(i64) -> i64` and `m` outlives the call.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    let mut x = 0i64;
    assert_eq!(f(&raw mut x as i64), 9);
}

/// Six parameters, which may stay in the registers they arrive in: read after
/// a division, which writes `rdx`, and passed to calls in the same places or
/// in others.
#[test]
fn parameters_stay_where_they_arrive() {
    thinjit::system_v! {
        extern "C" fn mix(a: i64, b: i64, c: i64, d: i64, e: i64, f: i64) -> i64 {
            a.wrapping_mul(3)
                ^ b.wrapping_mul(5)
                ^ c.wrapping_mul(7)
                ^ d.wrapping_mul(11)
                ^ e.wrapping_mul(13)
                ^ f.wrapping_mul(17)
        }
    }
    let sig = Signature::new(&[I64; 6], &[I64]);
    for case in 0..4 {
        let mut m = Module::new();
        let h = m.declare_extern("mix", sig.clone(), mix as *const u8);
        let (id, func) = build(&mut m, "f", &[I64; 6], &[I64], |b, p| {
            let h = b.import_function(h, sig.clone());
            let r = match case {
                // In the same places, read again after the call.
                0 => {
                    let c = b.ins().call(h, p);
                    let r = b.inst_results(c)[0];
                    let s = b.ins().iadd(r, p[2]);
                    b.ins().iadd(s, p[5])
                }
                // In others.
                1 => {
                    let c = b.ins().call(h, &[p[5], p[0], p[1], p[2], p[3], p[4]]);
                    b.inst_results(c)[0]
                }
                // After a division, which writes `rdx`.
                2 => {
                    let one = b.ins().iconst(I64, 1);
                    let d = b.ins().bor(p[1], one);
                    let q = b.ins().sdiv(p[0], d);
                    let s = b.ins().iadd(q, p[2]);
                    let s = b.ins().isub(s, p[3]);
                    let s = b.ins().bxor(s, p[4]);
                    b.ins().imul(s, p[5])
                }
                // Each but one passed in its own place, and one twice.
                _ => {
                    let c = b.ins().call(h, &[p[0], p[1], p[2], p[0], p[4], p[5]]);
                    let r = b.inst_results(c)[0];
                    b.ins().isub(r, p[3])
                }
            };
            b.ins().return_(&[r]);
        });
        m.define_function(id, &func).unwrap();
        m.finalize().unwrap();
        type F = thinjit::system_v!(extern "C" fn(i64, i64, i64, i64, i64, i64) -> i64);
        // SAFETY: `f` has six integer parameters and one result.
        let f: F = unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
        for (a, b, c, d, e, g) in [(1, 2, 3, 4, 5, 6), (-7, 100, i64::MIN, 9, -1, 1 << 40)] {
            let want = match case {
                0 => mix(a, b, c, d, e, g).wrapping_add(c).wrapping_add(g),
                1 => mix(g, a, b, c, d, e),
                2 => (a.wrapping_div(b | 1).wrapping_add(c).wrapping_sub(d) ^ e).wrapping_mul(g),
                _ => mix(a, b, c, a, e, g).wrapping_sub(d),
            };
            assert_eq!((case, a, f(a, b, c, d, e, g)), (case, a, want));
        }
    }
}

/// The upper half of a product with a wide constant, as a division by a constant
/// uses it: the constant used once, twice, by both operands, and by something
/// else, with the other operand still needed or not.
#[test]
fn upper_halves_by_constants() {
    let ks = [0xcccc_cccc_cccc_cccdu64 as i64, 1 << 62 | 5, i64::MIN | 3];
    let hi = |x: i64, y: i64| ((x as u64 as u128 * y as u64 as u128) >> 64) as i64;
    let mut m = Module::new();
    for k in ks {
        let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
            let c = b.ins().iconst(I64, k);
            let q = b.ins().umulhi(p[0], c);
            let q = b.ins().ushr_imm(q, 3);
            let whole = b.ins().imul_imm(q, 10);
            let r = b.ins().isub(p[0], whole);
            let again = b.ins().umulhi(p[1], c);
            let first = b.ins().umulhi(c, p[1]);
            let both = b.ins().umulhi(c, c);
            let r = b.ins().bxor(r, again);
            let r = b.ins().iadd(r, first);
            let r = b.ins().iadd(r, both);
            let r = b.ins().iadd(r, c);
            b.ins().return_(&[r]);
        });
        for (x, y) in [
            (0, 0),
            (1, -1),
            (1234567, 89),
            (i64::MAX, i64::MIN),
            (-1, -1),
        ] {
            let r = x.wrapping_sub((hi(x, k) as u64 >> 3).wrapping_mul(10) as i64) ^ hi(y, k);
            let want = (r.wrapping_add(hi(y, k)))
                .wrapping_add(hi(k, k))
                .wrapping_add(k);
            assert_eq!((k, x, y, f(x, y)), (k, x, y, want));
        }
    }
}

/// `place_returned` / `rax_is_free` keeps a loaded value `x` in `rax` up to the
/// instruction whose result is returned. An intervening `bor` or `band` right
/// before that instruction must not be redirected into `rax` by `to_return`,
/// and a spilled `band` feeding the returned instruction must not be treated as
/// staying in the flags.
#[test]
fn returned_load_with_bor_or_band_before_return() {
    for (use_band, spill) in [(false, false), (true, false), (true, true)] {
        let mut m = Module::new();
        let f = jit!(
            &mut m,
            fn(*const i64, i64) -> i64,
            &[I64, I64],
            &[I64],
            |b, p| {
                let mut live = Vec::new();
                if spill {
                    for k in 1..=14 {
                        live.push(b.ins().iadd_imm(p[1], k));
                    }
                }
                let x = b.ins().load(I64, p[0], 0);
                let r = if use_band {
                    b.ins().band(x, p[1])
                } else {
                    b.ins().bor(x, p[1])
                };
                if spill {
                    let c = b.ins().icmp_imm(IntCC::Eq, p[1], -999);
                    let cold = b.create_block();
                    let hot = b.create_block();
                    b.set_cold_block(cold);
                    b.ins().brif(c, cold, &[], hot, &[]);
                    b.switch_to_block(hot);
                    let y = b.ins().iadd(x, r);
                    b.ins().return_(&[y]);
                    b.switch_to_block(cold);
                    let mut acc = b.ins().iconst(I64, 0);
                    for &v in &live {
                        acc = b.ins().iadd(acc, v);
                        acc = b.ins().bxor(acc, v);
                    }
                    b.ins().return_(&[acc]);
                } else {
                    let y = b.ins().iadd(x, r);
                    b.ins().return_(&[y]);
                }
            }
        );
        for (a, b_val) in [(10i64, 5i64), (0x1234_5678, 0x0f0f_0f0f), (-7, 3)] {
            let r = if use_band { a & b_val } else { a | b_val };
            let want = a.wrapping_add(r);
            assert_eq!(
                (use_band, spill, a, b_val, f(&a, b_val)),
                (use_band, spill, a, b_val, want)
            );
        }
    }
}

/// `rax_is_free` may treat a GPR-less `band` as staying in the flags only when
/// `binary()` is guaranteed to emit `test_bits`: not for `band(a, a)` (which
/// skips `test_bits` and computes in `rax`), and not when a dead use left
/// `span[r].last` past the test.
#[test]
fn returned_load_with_spilled_band_checks() {
    for dead_use in [false, true] {
        let mut m = Module::new();
        let f = jit!(
            &mut m,
            fn(*const i64, i64, i64) -> i64,
            &[I64, I64, I64],
            &[I64],
            |b, p| {
                let mut live = Vec::new();
                for k in 1..=14 {
                    live.push(b.ins().iadd_imm(p[1], k * 3));
                }
                let x = b.ins().load(I64, p[0], 0);
                let tag = b.ins().band_imm(x, 1);
                let is_tagged = b.ins().icmp_imm(IntCC::Ne, tag, 0);
                let cold1 = b.create_block();
                let mid = b.create_block();
                let cold2 = b.create_block();
                let hot = b.create_block();
                b.set_cold_block(cold1);
                b.set_cold_block(cold2);
                b.ins().brif(is_tagged, cold1, &[], mid, &[]);
                b.switch_to_block(mid);
                let r = if dead_use {
                    b.ins().band(p[1], p[2])
                } else {
                    b.ins().band(p[1], p[1])
                };
                let zero = b.ins().icmp_imm(IntCC::Eq, r, 0);
                if dead_use {
                    let _dead = b.ins().iadd(r, p[1]);
                }
                b.ins().brif(zero, cold2, &[], hot, &[]);
                b.switch_to_block(hot);
                let y = b.ins().iadd_imm(x, 7);
                b.ins().return_(&[y]);
                b.switch_to_block(cold1);
                let z = b.ins().iconst(I64, -1);
                b.ins().return_(&[z]);
                b.switch_to_block(cold2);
                let mut acc = p[1];
                for &v in &live {
                    acc = b.ins().iadd(acc, v);
                    acc = b.ins().iadd(acc, v);
                }
                b.ins().return_(&[acc]);
            }
        );
        for (x, p1, p2) in [
            (0x1111_2222i64, 0x5555_6666i64, 0x7777_6666i64),
            (100, 7, 3),
        ] {
            let want = x.wrapping_add(7);
            assert_eq!(
                (dead_use, x, p1, p2, f(&x, p1, p2)),
                (dead_use, x, p1, p2, want)
            );
        }
    }
}

/// `(a >> n) & 1` folded into `bt a, n` (`shifted_bit`) reads `a` and `n` at
/// the `band`, not at the elided shift: both `live_after_call` (`reads`) and
/// `drop_joins` must see those reads through the `no_code` shift.
#[test]
fn shifted_bit_across_call_and_loop_join() {
    thinjit::system_v! {
        extern "C" fn clobber() -> i64 {
            0x1234_5678
        }
    }
    // 1. Intervening call between `ushr(a, n)` and `band(shifted, 1)`.
    let mut m = Module::new();
    let h_sig = Signature::new(&[], &[I64]);
    let h = m.declare_extern("clobber", h_sig.clone(), clobber as *const u8);
    let (id, func) = build(&mut m, "across_call", &[I64, I64], &[I64], |b, p| {
        let h = b.import_function(h, h_sig.clone());
        let shifted = b.ins().ushr(p[0], p[1]);
        let _ = b.ins().call(h, &[]);
        let bit = b.ins().band_imm(shifted, 1);
        let one = b.create_block();
        let zero = b.create_block();
        b.ins().brif(bit, one, &[], zero, &[]);
        b.switch_to_block(one);
        let v1 = b.ins().iconst(I64, 1);
        b.ins().return_(&[v1]);
        b.switch_to_block(zero);
        let v0 = b.ins().iconst(I64, 0);
        b.ins().return_(&[v0]);
    });
    m.define_function(id, &func).unwrap();
    m.finalize().unwrap();
    // SAFETY: `across_call` has signature `(i64, i64) -> i64`.
    let across_call: thinjit::system_v!(extern "C" fn(i64, i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    for (a, n) in [(1i64 << 5, 5), (0, 5), (1i64 << 63, 63), (0x5555, 4)] {
        let want = ((a as u64) >> (n as u32 & 63)) & 1;
        assert_eq!((a, n, across_call(a, n)), (a, n, want as i64));
    }

    // 2. Joined loop parameter updated between `ushr(p, n)` and `band(shifted, 1)`.
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let header = b.create_block();
        let body = b.create_block();
        let exit = b.create_block();
        let lp = b.append_block_param(header, I64);
        let acc = b.append_block_param(header, I64);
        let cnt = b.append_block_param(header, I64);
        let z = b.ins().iconst(I64, 0);
        let four = b.ins().iconst(I64, 4);
        b.ins().jump(header, &[p[0], z, four]);

        b.switch_to_block(header);
        let done = b.ins().icmp_imm(IntCC::Eq, cnt, 0);
        b.ins().brif(done, exit, &[], body, &[]);

        b.switch_to_block(body);
        let shifted = b.ins().ushr(lp, p[1]);
        let p_next = b.ins().iadd_imm(lp, 1);
        let mask = b.ins().band_imm(shifted, 1);
        let one = b.ins().iconst(I64, 1);
        let zero = b.ins().iconst(I64, 0);
        let bit = b.ins().select(mask, one, zero);
        let acc_next = b.ins().iadd(acc, bit);
        let cnt_next = b.ins().iadd_imm(cnt, -1);
        b.ins().jump(header, &[p_next, acc_next, cnt_next]);

        b.switch_to_block(exit);
        b.ins().return_(&[acc]);
    });
    for (start, n) in [(0i64, 2i64), (1, 0), (4, 2), (7, 1)] {
        let mut want = 0i64;
        for k in 0..4 {
            want += (((start.wrapping_add(k) as u64) >> (n as u32 & 63)) & 1) as i64;
        }
        assert_eq!((start, n, f(start, n)), (start, n, want));
    }
}

/// `Known::place` must not use `span[addr].first` as the `StackLoad` ordinal
/// when blocks are not laid out in dominance order (`u5_f1`).
#[test]
fn known_place_in_non_dominance_order() {
    let mut m = Module::new();
    let (id, func) = build(&mut m, "f", &[I64, I64], &[I64], |b, p| {
        let slot = b.create_stack_slot(8);
        let b1 = b.create_block();
        let b2 = b.create_block();
        b.ins().stack_store(p[0], slot, 0);
        let p_old = b.ins().stack_load(I64, slot, 0);
        b.ins().stack_store(p[1], slot, 0);
        b.ins().jump(b2, &[]);

        // Laid out BEFORE `b2` (so `dom_order == false`): uses `p_new` before
        // `b2` defines it in layout order.
        b.switch_to_block(b1);
        let p_new = b.append_block_param(b1, I64);
        let forty_two = b.ins().iconst(I64, 42);
        b.ins().store(forty_two, p_new, 0);
        let v = b.ins().load(I64, p_old, 0);
        b.ins().return_(&[v]);

        b.switch_to_block(b2);
        let loaded = b.ins().stack_load(I64, slot, 0);
        b.ins().jump(b1, &[loaded]);
    });
    m.define_function(id, &func).unwrap();
    m.finalize().unwrap();
    type F = thinjit::system_v!(extern "C" fn(*mut i64, *mut i64) -> i64);
    // SAFETY: `f` has signature `(i64, i64) -> i64`.
    let f: F = unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    let (mut a, mut b_val) = (99i64, 0i64);
    let got = f(&mut a, &mut b_val);
    assert_eq!((a, b_val, got), (99, 42, 99));
}

/// Direct `stack_store` writes to `frame_slot` (without `stack_addr`) must stay
/// in memory at `[fp - 8]` whether unread, used < 4 times, or used >= 4 times.
#[test]
fn frame_slot_kept_with_direct_stack_store() {
    for mode in 0..3 {
        let mut m = Module::new();
        let f = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
            let fs = b.create_frame_slot(8);
            match mode {
                // Write-only: no internal `stack_load` or `stack_addr`.
                0 => {
                    b.ins().stack_store(p[0], fs, 0);
                }
                // < 4 uses (`forward_loads` candidate).
                1 => {
                    b.ins().stack_store(p[0], fs, 0);
                    let _ = b.ins().stack_load(I64, fs, 0);
                }
                // >= 4 uses (`choose_vars` candidate on AArch64).
                _ => {
                    b.ins().stack_store(p[0], fs, 0);
                    let v1 = b.ins().stack_load(I64, fs, 0);
                    let v2 = b.ins().iadd_imm(v1, 1);
                    b.ins().stack_store(v2, fs, 0);
                    let _ = b.ins().stack_load(I64, fs, 0);
                }
            }
            let fp = b.ins().get_frame_pointer();
            let got = b.ins().load(I64, fp, -8);
            b.ins().return_(&[got]);
        });
        let want = if mode == 2 { 43 } else { 42 };
        assert_eq!((mode, f(42)), (mode, want));
    }
}

/// Compiling a function with many loads/stores must not leak `Known::oldest`
/// into subsequent functions compiled on the same `Compiler` (`F5-1`).
#[test]
fn known_oldest_does_not_leak_across_compilations() {
    let mut big = Function::new("big", Signature::new(&[I64], &[I64]));
    {
        let mut b = FunctionBuilder::new(&mut big);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.switch_to_block(e);
        let p = b.block_params(e)[0];
        let mut acc = b.ins().iconst(I64, 0);
        for k in 0..11 {
            let v = b.ins().load(I64, p, k * 8);
            acc = b.ins().iadd(acc, v);
        }
        b.ins().return_(&[acc]);
        b.finalize();
    }
    let mut target = Function::new("target", Signature::new(&[I64], &[I64]));
    {
        let mut b = FunctionBuilder::new(&mut target);
        let e = b.create_block();
        b.append_block_params_for_function_params(e);
        b.switch_to_block(e);
        let p = b.block_params(e)[0];
        let mut acc = b.ins().iconst(I64, 0);
        for k in 0..9 {
            let v = b.ins().load(I64, p, k * 8);
            acc = b.ins().iadd(acc, v);
        }
        // Re-load offset 0 (evicted or kept depending on `Known::oldest`).
        let again = b.ins().load(I64, p, 0);
        acc = b.ins().iadd(acc, again);
        b.ins().return_(&[acc]);
        b.finalize();
    }
    let fresh = thinjit::Compiler::new().compile(&target).unwrap();
    let mut reused = thinjit::Compiler::new();
    reused.compile(&big).unwrap();
    let after = reused.compile(&target).unwrap();
    assert_eq!(fresh.code(), after.code());
}

/// `is_linked` must be rejected by `Module::install` when targeting a non-link
/// even if its result is unused (`F2-1`), and when imported with a mismatched
/// signature even if never called (`F2-2`).
#[test]
fn is_linked_validation_even_when_unused_or_mismatched() {
    let sig0 = Signature::new(&[], &[I64]);
    let sig1 = Signature::new(&[I64], &[I64]);
    // 1. Unused `is_linked` on a local function.
    let mut m = Module::new();
    let local = m.declare_function("local", sig0.clone());
    let f = m.declare_function("f", sig0.clone());
    let mut func = Function::new("f", sig0.clone());
    {
        let mut b = FunctionBuilder::new(&mut func);
        let e = b.create_block();
        b.switch_to_block(e);
        let fr = b.import_function(local, sig0.clone());
        let _unused = b.ins().is_linked(fr);
        let z = b.ins().iconst(I64, 0);
        b.ins().return_(&[z]);
        b.finalize();
    }
    assert_eq!(
        ("unused_non_link", m.define_function(f, &func).is_err()),
        ("unused_non_link", true)
    );

    // 2. Mismatched signature on a link used only by `is_linked`.
    let mut m = Module::new();
    let link = m.declare_link("link", sig0.clone());
    let f = m.declare_function("f", sig0.clone());
    let mut func = Function::new("f", sig0);
    {
        let mut b = FunctionBuilder::new(&mut func);
        let e = b.create_block();
        b.switch_to_block(e);
        let fr = b.import_function(link, sig1);
        let r = b.ins().is_linked(fr);
        b.ins().return_(&[r]);
        b.finalize();
    }
    assert_eq!(
        ("mismatched_sig", m.define_function(f, &func).is_err()),
        ("mismatched_sig", true)
    );
}

/// `sdiv(x, iconst(-1))` and narrow `i8`/`i16` bit-test constants with bits
/// above the type's width (mutation gaps M21, M22).
#[test]
fn sdiv_by_const_neg_one_and_narrow_bit_test() {
    let mut m = Module::new();
    let div_neg1 = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let neg1 = b.ins().iconst(I64, -1);
        let q = b.ins().sdiv(p[0], neg1);
        b.ins().return_(&[q]);
    });
    for x in [0i64, 1, -1, 42, -42, i64::MAX] {
        assert_eq!((x, div_neg1(x)), (x, -x));
    }
    let narrow_bit = jit!(&mut m, fn(i64) -> i64, &[I64], &[I64], |b, p| {
        let x8 = b.ins().ireduce(I8, p[0]);
        // 0x100 is 0 mod 256, so `(x8 & 0x100) != 0` must always be false.
        let mask = b.ins().iconst(I8, 0x100);
        let masked = b.ins().band(x8, mask);
        let zero = b.ins().iconst(I8, 0);
        let nz = b.ins().icmp(IntCC::Ne, masked, zero);
        let one = b.ins().iconst(I64, 1);
        let z64 = b.ins().iconst(I64, 0);
        let res = b.ins().select(nz, one, z64);
        b.ins().return_(&[res]);
    });
    for x in [0i64, 0xff, 0x100, 0x1ff, -1] {
        assert_eq!((x, narrow_bit(x)), (x, 0));
    }
}

/// `slot_xmms` must be invalidated across a direct call (mutation gap M16),
/// `compute_into_vars` must not overwrite a variable while an aliased load is
/// still live (M13b / M15), and `var_liveness` must propagate across a
/// conditional `brif` loop back-edge (M23).
#[test]
fn variable_and_xmm_slot_liveness_edge_cases() {
    thinjit::system_v! {
        extern "C" fn clobber_xmms(x: f64) -> f64 {
            x + 1.0
        }
    }
    // 1. Private f64 stack slot read before and after a direct call.
    let mut m = Module::new();
    let h_sig = Signature::new(&[F64], &[F64]);
    let h = m.declare_extern("clobber_xmms", h_sig.clone(), clobber_xmms as *const u8);
    let (id, func) = build(&mut m, "xmm_call", &[F64], &[F64], |b, p| {
        let h = b.import_function(h, h_sig.clone());
        let s = b.create_stack_slot(8);
        b.ins().stack_store(p[0], s, 0);
        let a = b.ins().stack_load(F64, s, 0);
        let c = b.ins().call(h, &[a]);
        let r = b.inst_results(c)[0];
        let again = b.ins().stack_load(F64, s, 0);
        let sum = b.ins().fadd(r, again);
        b.ins().return_(&[sum]);
    });
    m.define_function(id, &func).unwrap();
    m.finalize().unwrap();
    // SAFETY: `xmm_call` has signature `(f64) -> f64`.
    let xmm_call: thinjit::system_v!(extern "C" fn(f64) -> f64) =
        unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    assert_eq!(xmm_call(3.5), 8.0);

    // 2. Promoted variable overwritten while an aliased load of it is still live.
    let mut m = Module::new();
    let f = jit!(&mut m, fn(i64, i64) -> i64, &[I64, I64], &[I64], |b, p| {
        let v = b.declare_var(I64);
        b.def_var(v, p[0]);
        let a = b.use_var(v);
        let b1 = b.use_var(v);
        let next = b.ins().iadd(b1, p[1]);
        b.def_var(v, next);
        let c = b.use_var(v);
        // `a` must still hold `p[0]`, not `next`!
        let r = b.ins().isub(c, a);
        b.ins().return_(&[r]);
    });
    assert_eq!((10, 7, f(10, 7)), (10, 7, 7));

    // 3. Promoted variable live across a conditional `brif` loop back-edge with a call.
    thinjit::system_v! {
        extern "C" fn ping(x: i64) -> i64 {
            x.wrapping_add(1)
        }
    }
    let mut m = Module::new();
    let p_sig = Signature::new(&[I64], &[I64]);
    let ping_id = m.declare_extern("ping", p_sig.clone(), ping as *const u8);
    let (id, func) = build(&mut m, "var_brif_back", &[I64], &[I64], |b, p| {
        let pf = b.import_function(ping_id, p_sig.clone());
        let v = b.declare_var(I64);
        let i = b.declare_var(I64);
        let zero = b.ins().iconst(I64, 0);
        b.def_var(v, p[0]);
        b.def_var(i, zero);
        let head = b.create_block();
        let exit = b.create_block();
        b.ins().jump(head, &[]);
        b.switch_to_block(head);
        let cur = b.use_var(v);
        let _ = b.ins().call(pf, &[cur]);
        let cur2 = b.use_var(v);
        let cur3 = b.ins().iadd_imm(cur2, 2);
        b.def_var(v, cur3);
        let n = b.use_var(i);
        let n1 = b.ins().iadd_imm(n, 1);
        b.def_var(i, n1);
        let more = b.ins().icmp_imm(IntCC::Slt, n1, 4);
        b.ins().brif(more, head, &[], exit, &[]);
        b.switch_to_block(exit);
        let out = b.use_var(v);
        b.ins().return_(&[out]);
    });
    m.define_function(id, &func).unwrap();
    m.finalize().unwrap();
    // SAFETY: `var_brif_back` has signature `(i64) -> i64`.
    let var_brif_back: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    assert_eq!((10, var_brif_back(10)), (10, 18));
}
