//! Random functions compiled by thinjit and by Cranelift must compute the same
//! results. `THINJIT_DIFF_CASES` sets how many functions (default 400). Each
//! is compiled twice by thinjit: calling its helpers through their addresses,
//! and directly from code placed near them (`Module::with_code_near`). A
//! quarter of the direct `try_call`s land at their pads (`declare_raising_helpers`).

use thinjit::{CallConv, Function, Module};
use thinjit_ref::Reference;
use thinjit_ref::generate::{
    Rng, Shape, declare_raising_helpers, declare_raising_reference_helpers, enter_pinned,
    generate_in, pads_reached, raise_in, reference_externs, signature,
};

type F = thinjit::system_v!(extern "C" fn(i64, i64) -> i64);

#[test]
fn same_results_as_cranelift() {
    let cases: u64 = std::env::var("THINJIT_DIFF_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(400);
    let mut ours = Module::new();
    let mut near = Module::with_code_near(reference_externs()[0].1);
    let mut theirs = Reference::new("speed", &reference_externs());
    let h = declare_raising_helpers(&mut ours);
    declare_raising_helpers(&mut near);
    declare_raising_reference_helpers(&mut theirs);
    let mut funcs = Vec::new();
    let mut rng = Rng::new(1);
    for seed in 0..cases {
        let shape = Shape {
            blocks: 1 + rng.below(8),
            insts_per_block: 1 + rng.below(24),
        };
        let mut func = Function::default();
        let name = format!("f{seed}");
        // A third have the pinned convention.
        let conv = match seed % 3 {
            0 => CallConv::Pinned,
            _ => CallConv::SystemV,
        };
        let sig = signature().with_call_conv(conv);
        generate_in(
            &mut Rng::new(seed),
            (&name, conv),
            shape,
            Some(h),
            &mut func,
        );
        let id = ours.declare_function(&name, sig.clone());
        near.declare_function(&name, sig);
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
            let pinned = func.signature.call_conv == CallConv::Pinned;
            // SAFETY: each entry has the signature `F`, in the function's
            // convention, and the offset is where it starts in its code.
            let call = |m: &Module, code: *const u8, at: u32, x, y| unsafe {
                raise_in(Some(m));
                let code = code.add(at as usize);
                match pinned {
                    true => enter_pinned(code, x, y),
                    false => std::mem::transmute::<*const u8, F>(code)(x, y),
                }
            };
            // SAFETY: Cranelift's has the signature `F`.
            let b: F = unsafe { std::mem::transmute(theirs.get(theirs_id)) };
            for &(x, y) in &inputs {
                let (got, got_near, want) = (
                    call(&ours, a, at, x, y),
                    call(&near, n, near_at, x, y),
                    b(x, y),
                );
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
    raise_in(None);
    // Functions with a second entry are among them, and landing pads are
    // reached.
    assert!(cases < 40 || entered > 0 || cfg!(not(target_arch = "x86_64")));
    assert!(cases < 40 || pads_reached() > 0);
    eprintln!("{} landing pads reached", pads_reached());
}
