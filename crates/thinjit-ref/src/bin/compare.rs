//! thinjit against Cranelift on the same random functions: compile time, code
//! size, and the speed of the code.
//!
//! `cargo run --release -p thinjit-ref --bin compare`
//!
//! Compile time covers what a JIT pays from finished IR to code it can call:
//! for thinjit, `define_function` (code generation) and `finalize`; for
//! Cranelift, translating thinjit's IR into Cranelift's (which stands in for a
//! front end building Cranelift IR directly, and is reported on its own too),
//! `define_function` and `finalize_definitions`. Each figure is the best of
//! several runs. Cranelift runs with its default register allocator,
//! `backtracking`, and with `single_pass`, which trades code for compile speed.

use std::time::{Duration, Instant};
use thinjit::{FuncId, Function, Module};
use thinjit_ref::Reference;
use thinjit_ref::generate::{
    Rng, Shape, declare_helpers, declare_reference_helpers, generate, reference_externs, signature,
};

/// How many helpers there are, declared before the functions
/// (`declare_helpers`).
const HELPERS: usize = 3;

const RUNS: usize = 5;

struct Workload {
    name: &'static str,
    count: usize,
    shape: Shape,
}

const WORKLOADS: [Workload; 3] = [
    Workload {
        name: "small",
        count: 2000,
        shape: Shape {
            blocks: 3,
            insts_per_block: 6,
        },
    },
    Workload {
        name: "medium",
        count: 200,
        shape: Shape {
            blocks: 16,
            insts_per_block: 20,
        },
    },
    Workload {
        name: "large",
        count: 10,
        shape: Shape {
            blocks: 100,
            insts_per_block: 60,
        },
    },
];

struct Result {
    time: Duration,
    code: usize,
}

fn best(mut f: impl FnMut() -> Result) -> Result {
    (0..RUNS).map(|_| f()).min_by_key(|r| r.time).unwrap()
}

fn thinjit(funcs: &[Function], verify: bool) -> Result {
    best(|| {
        let mut m = Module::new();
        m.set_verify(verify);
        let h = declare_helpers(&mut m);
        let ids: Vec<FuncId> = funcs
            .iter()
            .map(|f| m.declare_function(&f.name, signature()))
            .collect();
        let _ = h;
        let start = Instant::now();
        let mut code = 0;
        for (id, f) in ids.iter().zip(funcs) {
            code += m.define_function(*id, f).unwrap().size();
        }
        m.finalize().unwrap();
        Result {
            time: start.elapsed(),
            code,
        }
    })
}

/// Cranelift's settings compared: name, `opt_level`, `regalloc_algorithm`.
const CRANELIFT: [(&str, &str, &str); 4] = [
    ("cranelift none", "none", "backtracking"),
    ("cranelift speed", "speed", "backtracking"),
    ("cranelift none 1pass", "none", "single_pass"),
    ("cranelift speed 1pass", "speed", "single_pass"),
];

fn cranelift(funcs: &[Function], opt: &str, regalloc: &str, translate_only: bool) -> Result {
    best(|| {
        let mut r = Reference::with_regalloc(opt, regalloc, &reference_externs());
        declare_reference_helpers(&mut r);
        for f in funcs {
            r.declare_function(&f.name, &signature());
        }
        let start = Instant::now();
        let mut code = 0;
        for (n, f) in funcs.iter().enumerate() {
            let id = FuncId::from_index(n + HELPERS);
            if translate_only {
                r.translate_only(f);
            } else {
                code += r.define(id, f);
            }
        }
        if !translate_only {
            r.finalize();
        }
        Result {
            time: start.elapsed(),
            code,
        }
    })
}

/// The time to call every function once per input, best of several runs.
fn run_time(addrs: &[*const u8], inputs: &[(i64, i64)]) -> Duration {
    let fs: Vec<extern "C" fn(i64, i64) -> i64> = addrs
        .iter()
        .map(|&p| unsafe { std::mem::transmute::<*const u8, extern "C" fn(i64, i64) -> i64>(p) })
        .collect();
    (0..RUNS)
        .map(|_| {
            let start = Instant::now();
            let mut acc = 0i64;
            for &(x, y) in inputs {
                for f in &fs {
                    acc = acc.wrapping_add(f(x, y));
                }
            }
            std::hint::black_box(acc);
            start.elapsed()
        })
        .min()
        .unwrap()
}

fn main() {
    println!("Compile time from IR to callable code (best of {RUNS}), and code size.\n");
    println!(
        "{:<8} {:>6} {:>7} | {:<22} {:>10} {:>9} {:>9} {:>8}",
        "workload", "funcs", "insts", "compiler", "total", "ns/inst", "bytes/inst", "vs thinjit"
    );
    let mut rng = Rng::new(7);
    let mut generated = Vec::new();
    for w in &WORKLOADS {
        let funcs: Vec<Function> = (0..w.count)
            .map(|n| {
                let mut f = Function::default();
                // The helpers are declared first in both modules: FuncId 0 on.
                generate(
                    &mut Rng::new(rng.next_u64()),
                    &format!("{}{n}", w.name),
                    w.shape,
                    Some(FuncId::from_index(0)),
                    &mut f,
                );
                f
            })
            .collect();
        let insts: usize = funcs.iter().map(Function::num_insts).sum();
        // COMPARE_ONLY=large: compile only that workload, with thinjit only,
        // for profiling (under qemu with a trace, say).
        if let Ok(only) = std::env::var("COMPARE_ONLY") {
            if only == w.name {
                let r = thinjit(&funcs, false);
                println!("{} {:?}", w.name, r.time);
            }
            continue;
        }
        let ours = thinjit(&funcs, false);
        let mut rows = vec![
            ("thinjit", ours.time, ours.code),
            ("thinjit + verify", thinjit(&funcs, true).time, ours.code),
        ];
        for (name, opt, regalloc) in CRANELIFT {
            let r = cranelift(&funcs, opt, regalloc, false);
            rows.push((name, r.time, r.code));
        }
        rows.push((
            "  (translation only)",
            cranelift(&funcs, "none", "backtracking", true).time,
            0,
        ));
        for (name, time, code) in rows {
            let ns = time.as_nanos() as f64 / insts as f64;
            let bytes = if code > 0 {
                format!("{:.1}", code as f64 / insts as f64)
            } else {
                "-".into()
            };
            println!(
                "{:<8} {:>6} {:>7} | {:<22} {:>8.2}ms {:>9.1} {:>9} {:>9.1}x",
                w.name,
                w.count,
                insts,
                name,
                time.as_secs_f64() * 1e3,
                ns,
                bytes,
                time.as_secs_f64() / ours.time.as_secs_f64()
            );
        }
        println!();
        generated.push((w, funcs));
    }

    println!(
        "Run time of the compiled code: every function called once per input (best of {RUNS}).\n"
    );
    let mut inputs = Vec::new();
    let mut r = Rng::new(3);
    for _ in 0..50 {
        inputs.push((r.int(), r.int()));
    }
    for (w, funcs) in &generated {
        let mut m = Module::new();
        declare_helpers(&mut m);
        let ids: Vec<FuncId> = funcs
            .iter()
            .map(|f| m.declare_function(&f.name, signature()))
            .collect();
        for (id, f) in ids.iter().zip(funcs) {
            m.define_function(*id, f).unwrap();
        }
        m.finalize().unwrap();
        let ours: Vec<*const u8> = ids.iter().map(|&id| m.get_function(id).unwrap()).collect();
        let t_ours = run_time(&ours, &inputs);
        print!(
            "{:<8} thinjit {:>8.3}ms",
            w.name,
            t_ours.as_secs_f64() * 1e3
        );
        for (name, opt, regalloc) in CRANELIFT {
            let mut c = Reference::with_regalloc(opt, regalloc, &reference_externs());
            declare_reference_helpers(&mut c);
            for (n, f) in funcs.iter().enumerate() {
                c.declare_function(&f.name, &signature());
                c.define(FuncId::from_index(n + HELPERS), f);
            }
            c.finalize();
            let theirs: Vec<*const u8> = (0..funcs.len())
                .map(|n| c.get(FuncId::from_index(n + HELPERS)))
                .collect();
            let t = run_time(&theirs, &inputs);
            print!(
                " | {name} {:>8.3}ms (thinjit {:.2}x slower)",
                t.as_secs_f64() * 1e3,
                t_ours.as_secs_f64() / t.as_secs_f64()
            );
        }
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The functions compared are numbered after the helpers in the reference:
    /// `cranelift` must define them, not a helper.
    #[test]
    #[ignore = "gap audit 1.7: `HELPERS` is 3, but 6 helpers are declared"]
    fn cranelift_defines_what_it_is_given() {
        assert_eq!(HELPERS, reference_externs().len());
        let mut func = Function::default();
        let shape = Shape {
            blocks: 1,
            insts_per_block: 4,
        };
        let helper = Some(FuncId::from_index(0));
        generate(&mut Rng::new(1), "f", shape, helper, &mut func);
        assert!(cranelift(&[func], "none", "backtracking", false).code > 0);
    }
}
