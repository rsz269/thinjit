//! Modules, compilers and compiled code across threads.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use thinjit::{
    CompiledFunction, Compiler, FuncId, Function, FunctionBuilder, Module, Signature, Type::*,
};

#[test]
fn what_may_cross_threads() {
    fn send_sync<T: Send + Sync>() {}
    fn send<T: Send>() {}
    send_sync::<Module>();
    send_sync::<Function>();
    send_sync::<CompiledFunction>();
    send::<Compiler>();
}

/// `name(x) = callee(x) * k + x`, or `x * k` with no callee.
fn scaled(name: &str, k: i64, callee: Option<FuncId>) -> Function {
    let sig = Signature::new(&[I64], &[I64]);
    let mut func = Function::new(name, sig.clone());
    let mut b = FunctionBuilder::new(&mut func);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let x = b.block_params(entry)[0];
    let r = match callee {
        Some(id) => {
            let f = b.import_function(id, sig);
            let c = b.ins().call(f, &[x]);
            let y = b.inst_results(c)[0];
            let y = b.ins().imul_imm(y, k);
            b.ins().iadd(y, x)
        }
        None => b.ins().imul_imm(x, k),
    };
    b.ins().return_(&[r]);
    func
}

thinjit::system_v! {
    extern "C" fn plus_one(x: i64) -> i64 {
        x + 1
    }
}

#[test]
fn compile_on_other_threads_and_call_from_many() {
    // A chain f0 → f1 → … → f7 → plus_one, each f_i(x) = f_{i+1}(x) * 2 + x.
    // The IR is built here, compiled on four worker threads, installed here,
    // then called from eight threads at once.
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let ext = m.declare_extern("plus_one", sig.clone(), plus_one as *const u8);
    let ids: Vec<FuncId> = (0..8)
        .map(|n| m.declare_function(&format!("f{n}"), sig.clone()))
        .collect();
    let funcs: Vec<(usize, Function)> = (0..8)
        .map(|n| {
            let callee = if n == 7 { ext } else { ids[n + 1] };
            (n, scaled(&format!("f{n}"), 2, Some(callee)))
        })
        .collect();
    let (jobs, compiled) = (
        std::sync::Mutex::new(funcs),
        mpsc::channel::<(usize, CompiledFunction)>(),
    );
    std::thread::scope(|s| {
        for _ in 0..4 {
            let tx = compiled.0.clone();
            let jobs = &jobs;
            s.spawn(move || {
                let mut compiler = Compiler::new();
                while let Some((n, f)) = jobs.lock().unwrap().pop() {
                    tx.send((n, compiler.compile(&f).unwrap())).unwrap();
                }
            });
        }
    });
    drop(compiled.0);
    for (n, code) in compiled.1 {
        m.install(ids[n], &code).unwrap();
    }
    m.finalize().unwrap();

    let reference = |x: i64| (0..8).fold(x + 1, |y, _| y * 2 + x);
    let (m, first) = (&m, ids[0]); // shared from here on
    std::thread::scope(|s| {
        for t in 0..8i64 {
            s.spawn(move || {
                // SAFETY: the function was finalized with this signature, and `m` outlives the calls.
                let f0: thinjit::system_v!(extern "C" fn(i64) -> i64) =
                    unsafe { std::mem::transmute(m.get_function(first).unwrap()) };
                for x in 0..10_000 {
                    let x = x * 8 + t;
                    assert_eq!((x, f0(x)), (x, reference(x)));
                }
            });
        }
    });
}

#[test]
fn a_module_moves_to_another_thread() {
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let id = m.declare_function("triple", sig);
    let m = std::thread::spawn(move || {
        m.define_function(id, &scaled("triple", 3, None)).unwrap();
        m.finalize().unwrap();
        m
    })
    .join()
    .unwrap();
    // SAFETY: the function was finalized with this signature, and `m` outlives the calls.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    assert_eq!(f(14), 42);
}

#[test]
fn redefinition_while_other_threads_call() {
    // `caller(x) = callee(x) * 1 + x` calls `callee(x) = x * k` through its cell.
    // Four threads call it in a loop while this one defines `callee` again with
    // k = 1, 2, …, 200. Each call must see one whole definition, and since
    // definitions only grow, each thread must see k never go back. The definer
    // starts once every reader has called, and after each definition waits for
    // a call, so the calls overlap the definitions even on a machine with fewer
    // cores than threads.
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let callee = m.declare_function("callee", sig.clone());
    let caller = m.declare_function("caller", sig);
    m.define_function(callee, &scaled("callee", 1, None))
        .unwrap();
    m.define_function(caller, &scaled("caller", 1, Some(callee)))
        .unwrap();
    m.finalize().unwrap();
    // SAFETY: the function was finalized with this signature, and `m` outlives the calls.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(caller).unwrap()) };
    let done = AtomicBool::new(false);
    let (started, total) = (AtomicU64::new(0), AtomicU64::new(0));
    let wait_for = |n: u64| {
        while total.load(Ordering::Relaxed) < n {
            std::thread::yield_now();
        }
    };
    std::thread::scope(|s| {
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (started, total, done) = (&started, &total, &done);
                s.spawn(move || {
                    let (mut last, mut calls) = (1, 0u64);
                    while !done.load(Ordering::Relaxed) {
                        // f(1000) = 1000 * k + 1000
                        let r = f(1000);
                        let k = (r - 1000) / 1000;
                        assert!((r - 1000) % 1000 == 0 && (1..=200).contains(&k), "{r}");
                        assert!(k >= last, "k went back from {last} to {k}");
                        last = k;
                        if calls == 0 {
                            started.fetch_add(1, Ordering::Relaxed);
                        }
                        calls += 1;
                        total.fetch_add(1, Ordering::Relaxed);
                    }
                    (last, calls)
                })
            })
            .collect();
        while started.load(Ordering::Relaxed) < 4 {
            std::thread::yield_now();
        }
        for k in 2..=200 {
            m.define_function(callee, &scaled("callee", k, None))
                .unwrap();
            m.finalize().unwrap();
            wait_for(total.load(Ordering::Relaxed) + 1);
        }
        done.store(true, Ordering::Relaxed);
        for r in readers {
            let (last, calls) = r.join().unwrap();
            assert!(calls > 0);
            assert!(last <= 200);
        }
    });
    assert_eq!(f(1000), 1000 * 200 + 1000);
}

#[test]
fn install_checks_what_it_is_given() {
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let a = m.declare_function("a", sig.clone());
    let b = m.declare_function("b", Signature::new(&[], &[I64]));
    let code = Compiler::new().compile(&scaled("a", 2, None)).unwrap();
    let err = m.install(b, &code).unwrap_err().to_string();
    assert!(err.contains("%a's signature"), "{err}");
    // Code that calls a function this module never declared.
    let other = Compiler::new()
        .compile(&scaled("a", 2, Some(FuncId::from_index(9))))
        .unwrap();
    let err = m.install(a, &other).unwrap_err().to_string();
    assert!(
        err.contains("calls func9, which was not declared in this module"),
        "{err}"
    );
    // An empty (default) CompiledFunction is rejected.
    let empty = m.declare_function("empty", Signature::default());
    let err = m
        .install(empty, &CompiledFunction::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("has no code"), "{err}");
    // Code that calls a declared function with the wrong signature is rejected.
    let wrong_callee = Compiler::new().compile(&scaled("a", 2, Some(b))).unwrap();
    let err = m.install(a, &wrong_callee).unwrap_err().to_string();
    assert!(err.contains("calls b with signature"), "{err}");
}

/// Each signature a function is called with is checked, not just the first, and
/// nothing is left of a function compiled into the same `CompiledFunction`
/// before.
#[test]
fn install_checks_every_signature_called() {
    let mut m = Module::new();
    let unary = Signature::new(&[I64], &[I64]);
    let a = m.declare_function("a", unary.clone());
    let b = m.declare_function("b", unary.clone());
    // `a`, with a call of `b` for each signature given.
    let calls = |sigs: &[&Signature]| {
        let mut f = Function::new("a", unary.clone());
        let mut fb = FunctionBuilder::new(&mut f);
        let e = fb.create_block();
        fb.append_block_params_for_function_params(e);
        fb.switch_to_block(e);
        let x = fb.block_params(e)[0];
        for &sig in sigs {
            let fr = fb.import_function(b, sig.clone());
            fb.ins().call(fr, &vec![x; sig.params.len()]);
        }
        fb.ins().return_(&[x]);
        f
    };
    let wrong = Signature::new(&[I64, I64], &[I64]);
    let (mut compiler, mut out) = (Compiler::new(), CompiledFunction::default());
    for (sigs, right) in [
        (&[&unary][..], true),
        (&[&unary, &wrong], false),
        (&[&unary, &unary], true),
        (&[&wrong, &unary], false),
        (&[&unary, &wrong, &unary], false),
        (&[], true),
    ] {
        compiler.compile_into(&calls(sigs), &mut out).unwrap();
        let got = m.install(a, &out).map_err(|e| e.to_string());
        assert_eq!((sigs, got.is_ok()), (sigs, right), "{got:?}");
        assert!(right || got.unwrap_err().contains("calls b with signature"));
    }
}
