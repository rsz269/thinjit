//! Random functions compiled by thinjit and by Cranelift must compute the same
//! results. `THINJIT_DIFF_CASES` sets how many functions (default 400). Each
//! is compiled twice by thinjit: calling its helpers through their addresses,
//! and directly from code placed near them (`Module::with_code_near`).

use thinjit::{Function, Module};
use thinjit_ref::Reference;
use thinjit_ref::generate::{
    Rng, Shape, declare_helpers, declare_reference_helpers, generate, reference_externs, signature,
};

type F = extern "C" fn(i64, i64) -> i64;

#[test]
fn same_results_as_cranelift() {
    let cases: u64 = std::env::var("THINJIT_DIFF_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(400);
    let mut ours = Module::new();
    let mut near = Module::with_code_near(reference_externs()[0].1);
    let mut theirs = Reference::new("speed", &reference_externs());
    let h = declare_helpers(&mut ours);
    declare_helpers(&mut near);
    declare_reference_helpers(&mut theirs);
    let mut funcs = Vec::new();
    let mut rng = Rng::new(1);
    for seed in 0..cases {
        let shape = Shape {
            blocks: 1 + rng.below(8),
            insts_per_block: 1 + rng.below(24),
        };
        let mut func = Function::default();
        let name = format!("f{seed}");
        generate(&mut Rng::new(seed), &name, shape, Some(h), &mut func);
        let id = ours.declare_function(&name, signature());
        near.declare_function(&name, signature());
        theirs.declare_function(&name, &signature());
        ours.define_function(id, &func)
            .unwrap_or_else(|e| panic!("{e}\n{func}"));
        near.define_function(id, &func)
            .unwrap_or_else(|e| panic!("{e}\n{func}"));
        theirs.define(id, &func);
        funcs.push((id, func));
    }
    ours.finalize().unwrap();
    near.finalize().unwrap();
    theirs.finalize();
    let mut inputs = vec![
        (0, 0),
        (1, -1),
        (i64::MAX, 3),
        (i64::MIN, -7),
        (0x1234_5678, 0x7fff_0000_ffff),
    ];
    let mut rng = Rng::new(99);
    inputs.extend((0..5).map(|_| (rng.int(), rng.int())));
    for (id, func) in &funcs {
        let a: F = unsafe { std::mem::transmute(ours.get_function(*id).unwrap()) };
        let n: F = unsafe { std::mem::transmute(near.get_function(*id).unwrap()) };
        let b: F = unsafe { std::mem::transmute(theirs.get(*id)) };
        for &(x, y) in &inputs {
            let (got, got_near, want) = (a(x, y), n(x, y), b(x, y));
            assert_eq!(
                (got, got_near),
                (want, want),
                "{}({x}, {y}): thinjit {got:#x}, with near calls {got_near:#x}, Cranelift {want:#x}\n{func}",
                func.name
            );
        }
    }
}
