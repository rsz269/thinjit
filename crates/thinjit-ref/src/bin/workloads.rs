//! thinjit against Cranelift on the workloads of `thinjit-bench`, functions
//! like those a bytecode VM makes: compile time, code size, and the speed of
//! the code.
//!
//! `cargo run --release -p thinjit-ref --bin workloads [NAME ...]`
//!
//! Compile time is as in `compare`: from finished thinjit IR to code that can
//! be called, for Cranelift with the translation into its own IR. The bodies
//! have thinjit's internal convention, entered through a small wrapper, and
//! Cranelift's default one with Cranelift, called directly. Both are given the
//! same inputs, and must give the same results.

#[allow(dead_code)]
#[path = "../../../thinjit-bench/src/cases.rs"]
mod cases;

use cases::{CASES, Case, Registers, helper_addr, helper_sig, signature};
use std::hint::black_box;
use std::time::Instant;
use thinjit::{CallConv, FuncId, Function, FunctionBuilder, Module, Type::I64};
use thinjit_ref::Reference;

type Entry = thinjit::system_v!(extern "C" fn(*const i64, i64, *mut i64) -> i64);

/// Cranelift's settings compared: name, `opt_level`, `regalloc_algorithm`.
const CRANELIFT: [(&str, &str, &str); 3] = [
    ("speed", "speed", "backtracking"),
    ("none", "none", "backtracking"),
    ("none 1pass", "none", "single_pass"),
];

/// Rounds, in each of which every compiler is timed once, for the best.
const ROUNDS: usize = 9;

/// Code ready to run: how to enter it, and the body's address, which the
/// context holds for the recursive cases. Its module stays alive with it.
struct Code {
    entry: Entry,
    body: i64,
    bytes: usize,
    _module: Box<dyn std::any::Any>,
}

/// Enters a body of the internal convention, whose address is in the context.
fn wrapper() -> Function {
    let sig = signature().with_call_conv(CallConv::SystemV);
    let mut f = Function::new("enter", sig);
    let mut b = FunctionBuilder::new(&mut f);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let args = b.block_params(entry).to_vec();
    let body = b.ins().load(I64, args[0], 8);
    let sig = b.import_signature(signature());
    let c = b.ins().call_indirect(sig, body, &args);
    let r = b.inst_results(c)[0];
    b.ins().return_(&[r]);
    b.finalize();
    f
}

/// The case compiled `copies` times with thinjit: the seconds it took for each,
/// and the first.
fn thinjit(case: Case, name: &str, copies: usize) -> (f64, Code) {
    let mut m = Module::with_code_near(helper_addr());
    m.set_verify(false);
    let helper = m.declare_extern("mix", helper_sig(), helper_addr());
    let f = case.build(name, helper);
    let ids: Vec<FuncId> = (0..copies)
        .map(|_| m.declare_function(name, signature()))
        .collect();
    let start = Instant::now();
    let mut bytes = 0;
    for &id in &ids {
        bytes = m.define_function(id, &f).unwrap().size();
    }
    m.finalize().unwrap();
    let time = start.elapsed().as_secs_f64() / copies as f64;
    let w = wrapper();
    let enter = m.declare_function("enter", w.signature.clone());
    m.define_function(enter, &w).unwrap();
    m.finalize().unwrap();
    let entry = m.get_function(enter).unwrap();
    let body = m.get_function(ids[0]).unwrap() as i64;
    // SAFETY: the wrapper has this signature and the C convention; the module
    // is kept as long as the pointer.
    let entry = unsafe { std::mem::transmute::<*const u8, Entry>(entry) };
    let code = Code {
        entry,
        body,
        bytes,
        _module: Box::new(m),
    };
    (time, code)
}

/// As `thinjit`, with Cranelift.
fn cranelift(case: Case, name: &str, copies: usize, opt: &str, regalloc: &str) -> (f64, Code) {
    let mut r = Reference::with_regalloc(opt, regalloc, &[("mix", helper_addr())]);
    // `resume` and `recursive` call their own body through its address.
    r.indirect_calls_as_given();
    r.declare_extern("mix", &helper_sig());
    let f = case.build(name, FuncId::from_index(0));
    let ids: Vec<FuncId> = (0..copies)
        .map(|k| r.declare_function(&format!("{name}{k}"), &signature()))
        .collect();
    let start = Instant::now();
    let mut bytes = 0;
    for &id in &ids {
        bytes = r.define(id, &f);
    }
    r.finalize();
    let time = start.elapsed().as_secs_f64() / copies as f64;
    let body = r.get(ids[0]);
    // SAFETY: the body has this signature and Cranelift's default convention,
    // the C one; the module is kept as long as the pointer.
    let entry = unsafe { std::mem::transmute::<*const u8, Entry>(body) };
    let code = Code {
        entry,
        body: body as i64,
        bytes,
        _module: Box::new(r),
    };
    (time, code)
}

/// What a call gives: its result and the registers after it.
fn call(code: &Code, case: Case, n: i64) -> (i64, Registers) {
    let mut regs = case.input();
    let poll = 0u8;
    let ctx = [std::ptr::from_ref(&poll) as i64, code.body, 128];
    let r = (code.entry)(ctx.as_ptr(), n, regs.as_mut_ptr());
    (r, regs)
}

/// The seconds one call takes, in a batch of `calls`.
fn time_calls(code: &Code, case: Case, calls: u32) -> f64 {
    let mut regs = case.input();
    let poll = 0u8;
    let ctx = [std::ptr::from_ref(&poll) as i64, code.body, 128];
    let n = case.count();
    let start = Instant::now();
    for _ in 0..calls {
        black_box((code.entry)(ctx.as_ptr(), n, regs.as_mut_ptr()));
    }
    start.elapsed().as_secs_f64() / f64::from(calls)
}

fn geomean(xs: impl ExactSizeIterator<Item = f64>) -> f64 {
    let n = xs.len() as f64;
    (xs.map(f64::ln).sum::<f64>() / n).exp()
}

fn main() {
    let names: Vec<String> = std::env::args().skip(1).collect();
    let cases: Vec<_> = (CASES.iter())
        .filter(|(_, name, _)| names.is_empty() || names.iter().any(|n| n == name))
        .collect();
    assert!(!cases.is_empty(), "no such workload");
    println!("Compile: µs a function. Code: bytes. Run: µs a call. Then Cranelift ÷ thinjit.");
    print!(
        "{:13} {:>8} {:>6} {:>8}",
        "thinjit", "compile", "code", "run"
    );
    for (name, ..) in CRANELIFT {
        print!(" | {name:>10}: compile   code    run");
    }
    println!();
    let mut ratios = vec![Vec::new(); CRANELIFT.len()];
    for &&(case, name, _) in &cases {
        let insts = case.build(name, FuncId::from_index(0)).num_insts();
        let copies = (4000 / insts).clamp(2, 64);
        // For each compiler: the best compile and run times, and the size.
        let mut best = [(f64::MAX, f64::MAX, 0); 1 + CRANELIFT.len()];
        let mut calls = 0;
        for _ in 0..ROUNDS {
            let mut made = vec![thinjit(case, name, copies)];
            for (_, opt, regalloc) in CRANELIFT {
                made.push(cranelift(case, name, copies, opt, regalloc));
            }
            for n in [0, 1, 7, case.count()] {
                let want = call(&made[0].1, case, n);
                for (k, (_, code)) in made.iter().enumerate() {
                    assert_eq!((name, n, k, call(code, case, n)), (name, n, k, want));
                }
            }
            if calls == 0 {
                let one = time_calls(&made[0].1, case, 20);
                calls = ((2e-3 / one) as u32).max(20);
            }
            for (b, (compile, code)) in best.iter_mut().zip(&made) {
                b.0 = b.0.min(*compile);
                b.1 = b.1.min(time_calls(code, case, calls));
                b.2 = code.bytes;
            }
        }
        let t = best[0];
        print!("{name:13} {:8.2} {:6} {:8.3}", t.0 * 1e6, t.2, t.1 * 1e6);
        for (r, c) in ratios.iter_mut().zip(&best[1..]) {
            let x = [c.0 / t.0, c.2 as f64 / t.2 as f64, c.1 / t.1];
            print!(" | {:19.2} {:6.2} {:6.2}", x[0], x[1], x[2]);
            r.push(x);
        }
        println!();
    }
    print!("{:37}", "geometric mean");
    for r in &ratios {
        let [c, b, t] = [0, 1, 2].map(|k| geomean(r.iter().map(|x| x[k])));
        print!(" | {c:19.2} {b:6.2} {t:6.2}");
    }
    println!();
}
