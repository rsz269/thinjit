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
        let theirs_id = theirs.declare_function(&name, &signature());
        let entries = (ours.define_function(id, &func))
            .unwrap_or_else(|e| panic!("{e}\n{func}"))
            .entries()
            .to_vec();
        let near_entries = (near.define_function(id, &func))
            .unwrap_or_else(|e| panic!("{e}\n{func}"))
            .entries()
            .to_vec();
        theirs.define(theirs_id, &func);
        // Each entry besides the first: Cranelift's is a function of its own.
        let mut others = Vec::new();
        for n in 0..entries.len() {
            let other = theirs.declare_function(&format!("{name}_{n}"), &signature());
            theirs.define_entry(other, &func, Some(n));
            others.push((entries[n], near_entries[n], other));
        }
        funcs.push((id, theirs_id, func, others));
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
    let mut entered = 0;
    for (id, theirs_id, func, others) in &funcs {
        let (a, n) = (
            ours.get_function(*id).unwrap(),
            near.get_function(*id).unwrap(),
        );
        let first = (0, 0, *theirs_id);
        for (e, &(at, near_at, theirs_id)) in std::iter::once(&first).chain(others).enumerate() {
            // SAFETY: each entry has the signature `F`, and `at` is where it
            // starts in the function's code.
            let a: F = unsafe { std::mem::transmute(a.add(at as usize)) };
            let n: F = unsafe { std::mem::transmute(n.add(near_at as usize)) };
            let b: F = unsafe { std::mem::transmute(theirs.get(theirs_id)) };
            for &(x, y) in &inputs {
                let (got, got_near, want) = (a(x, y), n(x, y), b(x, y));
                assert_eq!(
                    (got, got_near),
                    (want, want),
                    "{}({x}, {y}) by entry {e}: thinjit {got:#x}, with near calls {got_near:#x}, Cranelift {want:#x}\n{func}",
                    func.name
                );
            }
            entered += usize::from(e > 0);
        }
    }
    // Functions with a second entry are among them.
    assert!(cases < 40 || entered > 0);
}
