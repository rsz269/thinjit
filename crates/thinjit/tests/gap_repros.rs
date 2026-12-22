//! Tests that reproduce the open findings of docs/gap-audit-2026-12-22.md. Each
//! asserts the correct behaviour, so it fails until its bug is fixed, and is
//! ignored until then: `cargo test -p thinjit --test gap_repros -- --ignored`.

use Type::*;
use thinjit::ir::JumpTable;
use thinjit::{Block, Compiler, Error, FuncId, Function, FunctionBuilder, Module, Signature, Type};

/// The C function the tests declare as an external one, and the anchor of their
/// near code.
extern "C" fn forty_two() -> i64 {
    42
}

fn returns_i64() -> Signature {
    Signature::new(&[], &[I64])
}

/// A function of `returns_i64` that gives 7.
fn seven() -> Function {
    let mut func = Function::new("seven", returns_i64());
    let mut b = FunctionBuilder::new(&mut func);
    let e = b.create_block();
    b.switch_to_block(e);
    let r = b.ins().iconst(I64, 7);
    b.ins().return_(&[r]);
    b.finalize();
    func
}

// =========================================================================
// 1. The module
// =========================================================================

/// `set_link(f, None)` of a function that is no link must fail, as
/// `set_link(f, Some(..))` does, and leave the function callable.
#[test]
#[ignore = "gap audit 1.2: `set_link(f, None)` clears any function's address"]
fn set_link_none_rejects_what_is_no_link() {
    let mut m = Module::new();
    let external = m.declare_extern("external", returns_i64(), forty_two as *const u8);
    let local = m.declare_function("local", returns_i64());
    m.define_function(local, &seven()).unwrap();
    m.finalize().unwrap();
    for (what, id) in [("external", external), ("local", local)] {
        let before = m.get_function(id);
        assert!(before.is_some());
        let refused = m.set_link(id, None).is_err();
        assert_eq!((what, refused, m.get_function(id)), (what, true, before));
    }
}

/// `set_link` of ids the module never gave must be an error, not a panic.
#[test]
#[ignore = "gap audit 1.2: `set_link` panics on an id that was not declared"]
fn set_link_rejects_undeclared_ids() {
    let mut m = Module::new();
    let link = m.declare_link("link", returns_i64());
    let unknown = FuncId::from_index(99);
    for (link, target) in [
        (unknown, None),
        (link, Some(unknown)),
        (unknown, Some(link)),
    ] {
        let mut m = std::panic::AssertUnwindSafe(&mut m);
        let got = std::panic::catch_unwind(move || m.set_link(link, target).is_err());
        assert_eq!((link, target, got.ok()), (link, target, Some(true)));
    }
}

/// `is_linked` is for links. Of any other function it must be refused when it
/// is installed: compiled as it is, it reads the function's code, or says that
/// a function not yet defined may be called.
#[test]
#[ignore = "gap audit 1.3: `is_linked` of a function that is no link is accepted"]
fn is_linked_rejects_what_is_no_link() {
    let mut accepted = Vec::new();
    for near in [false, true] {
        for fused in [false, true] {
            for what in ["external", "local"] {
                let mut m = match near {
                    true => Module::with_code_near(forty_two as *const u8),
                    false => Module::new(),
                };
                let callee = match what {
                    "external" => m.declare_extern(what, returns_i64(), forty_two as *const u8),
                    _ => m.declare_function(what, returns_i64()),
                };
                let id = m.declare_function("f", returns_i64());
                let mut func = Function::new("f", returns_i64());
                let mut b = FunctionBuilder::new(&mut func);
                let e = b.create_block();
                b.switch_to_block(e);
                let callee = b.import_function(callee, returns_i64());
                let linked = b.ins().is_linked(callee);
                if fused {
                    let (yes, no) = (b.create_block(), b.create_block());
                    b.ins().brif(linked, yes, &[], no, &[]);
                    for (blk, n) in [(yes, 1), (no, 0)] {
                        b.switch_to_block(blk);
                        let r = b.ins().iconst(I64, n);
                        b.ins().return_(&[r]);
                    }
                } else {
                    b.ins().return_(&[linked]);
                }
                b.finalize();
                if !matches!(m.define_function(id, &func), Err(Error::Define(_))) {
                    accepted.push((near, fused, what));
                }
            }
        }
    }
    assert_eq!(accepted, []);
}

// =========================================================================
// 4. The IR
// =========================================================================

/// Whether what `body` builds is refused as invalid. The one block is cold, so
/// that `finalize` goes through the branches (`cold_last`).
fn refused(body: impl FnOnce(&mut FunctionBuilder)) -> bool {
    let mut func = Function::new("f", Signature::new(&[], &[]));
    let mut b = FunctionBuilder::new(&mut func);
    let entry = b.create_block();
    b.set_cold_block(entry);
    b.switch_to_block(entry);
    body(&mut b);
    b.finalize();
    matches!(Compiler::new().compile(&func), Err(Error::Verify(_)))
}

#[test]
#[ignore = "gap audit 4.1: `finalize` panics on a missing block when a block is cold"]
fn finalize_leaves_a_branch_to_a_missing_block_to_verify() {
    let got = refused(|b| {
        b.ins().jump(Block::from_index(9), &[]);
    });
    assert_eq!(("jump block9", got), ("jump block9", true));
}

#[test]
#[ignore = "gap audit 4.1: `finalize` panics on a missing jump table when a block is cold"]
fn finalize_leaves_a_missing_jump_table_to_verify() {
    let got = refused(|b| {
        let x = b.ins().iconst(I64, 0);
        b.ins().br_table(x, JumpTable::from_index(4));
    });
    assert_eq!(("br_table jt4", got), ("br_table jt4", true));
}

#[test]
#[ignore = "gap audit 4.1: `finalize` panics on a missing entry when a block is cold"]
fn finalize_leaves_a_missing_entry_to_verify() {
    let got = refused(|b| {
        b.ins().return_(&[]);
        b.func
            .add_entry(Block::from_index(7), Signature::new(&[], &[]));
    });
    assert_eq!(("entry block7", got), ("entry block7", true));
}

/// A block added after `finalize` laid out the cold blocks has code too, or
/// the function is refused. (On x86-64 a release build jumps to a wrong address
/// today, which ends the test process.)
#[test]
#[ignore = "gap audit 4.2: a block added after `finalize` gets no code"]
fn block_added_after_finalize_is_compiled() {
    let mut m = Module::new();
    let sig = Signature::new(&[I64], &[I64]);
    let id = m.declare_function("f", sig.clone());
    let mut func = Function::new("f", sig);
    let mut b = FunctionBuilder::new(&mut func);
    let (entry, cold, late) = (b.create_block(), b.create_block(), b.create_block());
    b.append_block_params_for_function_params(entry);
    b.set_cold_block(cold);
    b.switch_to_block(entry);
    let x = b.block_params(entry)[0];
    b.ins().brif(x, cold, &[], late, &[]);
    b.switch_to_block(cold);
    b.ins().return_(&[x]);
    b.finalize();
    let mut b = FunctionBuilder::new(&mut func);
    b.switch_to_block(late);
    let r = b.ins().iconst(I64, 42);
    b.ins().return_(&[r]);
    let Ok(_) = m.define_function(id, &func) else {
        return;
    };
    m.finalize().unwrap();
    // SAFETY: a finalized function of this signature.
    let f: extern "C" fn(i64) -> i64 = unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    assert_eq!((0, f(0)), (0, 42));
}

// =========================================================================
// 2. The x86-64 backend
// =========================================================================

#[cfg(target_arch = "x86_64")]
mod x64 {
    use Type::*;
    use thinjit::{CallConv, Function, FunctionBuilder, IntCC, Module, Signature, Type, Value};

    fn build(
        m: &mut Module,
        sig: Signature,
        body: impl FnOnce(&mut FunctionBuilder, &[Value]),
    ) -> (*const u8, Vec<u32>) {
        let id = m.declare_function("f", sig.clone());
        let mut func = Function::new("f", sig);
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let ps = b.block_params(entry).to_vec();
        body(&mut b, &ps);
        b.finalize();
        let entries = m
            .define_function(id, &func)
            .unwrap_or_else(|e| panic!("{e}\n{func}"))
            .entries()
            .to_vec();
        m.finalize().unwrap();
        (m.get_function(id).unwrap(), entries)
    }

    /// Gives back `x`, after overwriting the registers System V lets it.
    #[unsafe(naked)]
    extern "C" fn clobber_c(_x: i64) -> i64 {
        std::arch::naked_asm!(
            "mov rax, rdi",
            "mov r10, 0x1010",
            "mov r11, 0x1111",
            "mov rcx, 0x0c0c",
            "mov rdx, 0x0d0d",
            "mov rsi, 0x0e0e",
            "mov rdi, 0x0f0f",
            "mov r8, 0x0808",
            "mov r9, 0x0909",
            "movq xmm8, r8",
            "movq xmm9, r9",
            "ret",
        );
    }

    /// The same with `CallConv::Internal`, which keeps no register.
    #[unsafe(naked)]
    extern "C" fn clobber_internal(_x: i64) -> i64 {
        std::arch::naked_asm!(
            "mov rax, rdi",
            "mov r10, 0x1010",
            "mov r11, 0x1111",
            "mov rbx, 0x1b1b",
            "mov r12, 0x1212",
            "mov r13, 0x1313",
            "mov r14, 0x1414",
            "mov r15, 0x1515",
            "ret",
        );
    }

    /// A constant between the `band` and what tests it.
    #[test]
    #[ignore = "gap audit 2.3: a dropped clear-bit constant is read"]
    fn clear_bit_const_with_dropped_const_before_the_test() {
        let mut m = Module::new();
        let (p, _) = build(&mut m, Signature::new(&[I64, I64], &[I64]), |b, p| {
            let mask = b.ins().iconst(I64, !(1i64 << 40));
            let r = b.ins().band(p[0], mask);
            let bit = b.ins().iconst(I64, 1i64 << 41);
            let s = b.ins().select(r, p[0], p[1]);
            let t = b.ins().bor(s, bit);
            b.ins().return_(&[t]);
        });
        // SAFETY: a function of that signature.
        let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(p) };
        for x in [0i64, 1, 1 << 40, -1, 1 << 62, (1 << 40) | 2] {
            let want = if x & !(1 << 40) != 0 { x } else { 7 } | 1 << 41;
            assert_eq!((x, f(x, 7)), (x, want));
        }
    }

    /// A load of a variable in a register between them.
    #[test]
    #[ignore = "gap audit 2.3: a dropped clear-bit constant is read"]
    fn clear_bit_const_with_aliased_load_before_the_test() {
        let mut m = Module::new();
        let (p, _) = build(&mut m, Signature::new(&[I64, I64], &[I64]), |b, p| {
            let var = b.declare_var(I64);
            b.def_var(var, p[1]);
            let l1 = b.use_var(var);
            let l2 = b.use_var(var);
            let sum = b.ins().imul(l1, l2);
            let mask = b.ins().iconst(I64, !(1i64 << 40));
            let r = b.ins().band(p[0], mask);
            let l3 = b.use_var(var);
            let s = b.ins().select(r, sum, l3);
            b.ins().return_(&[s]);
        });
        // SAFETY: a function of that signature.
        let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(p) };
        for x in [0i64, 1, 1 << 40, -1, 1 << 62, (1 << 40) | 2] {
            let want = if x & !(1 << 40) != 0 { 49 } else { 7 };
            assert_eq!((x, f(x, 7)), (x, want));
        }
    }

    /// `k` read at the head of a loop whose way back is a `try_call`.
    #[test]
    #[ignore = "gap audit 2.1: a value live around a `try_call` back edge is kept in a clobbered register"]
    fn value_live_around_a_try_call_back_edge() {
        let mut m = Module::new();
        let hs = Signature::new(&[I64], &[I64]);
        let h = m.declare_extern("h", hs.clone(), clobber_c as *const () as *const u8);
        let (p, _) = build(&mut m, Signature::new(&[I64, I64], &[I64]), |b, p| {
            let k = b.ins().imul(p[0], p[1]);
            let head = b.create_block();
            let body = b.create_block();
            let exit = b.create_block();
            let pad = b.create_block();
            let i = b.append_block_param(head, I64);
            b.ins().jump(head, &[p[0]]);
            b.switch_to_block(head);
            let sum = b.ins().iadd(i, k);
            let done = b.ins().icmp_imm(IntCC::Sgt, sum, 100);
            b.ins().brif(done, exit, &[], body, &[]);
            b.switch_to_block(exit);
            b.ins().return_(&[sum]);
            b.switch_to_block(pad);
            let z = b.ins().iconst(I64, -1);
            b.ins().return_(&[z]);
            b.switch_to_block(body);
            let h = b.import_function(h, hs);
            b.ins().try_call(h, &[sum], head, &[], pad, &[]);
        });
        // SAFETY: a function of that signature.
        let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(p) };
        let want = |x: i64, y: i64| {
            let mut i = x;
            while i + x * y <= 100 {
                i += x * y;
            }
            i + x * y
        };
        assert_eq!((3, 4, f(3, 4)), (3, 4, want(3, 4)));
    }

    /// A pinned parameter passed on the normal edge of an internal `try_call`.
    #[test]
    #[ignore = "gap audit 2.2: a pinned parameter is not read back after an internal `try_call`"]
    fn pinned_param_as_normal_arg_of_internal_try_call() {
        let mut m = Module::new();
        let hs = Signature::new(&[I64], &[I64]).with_call_conv(CallConv::Internal);
        let h = m.declare_extern("h", hs.clone(), clobber_internal as *const () as *const u8);
        let (p, _) = build(&mut m, Signature::new(&[I64, I64], &[I64]), |b, p| {
            b.pin_param(0);
            let normal = b.create_block();
            let pad = b.create_block();
            let r = b.append_block_param(normal, I64);
            let x = b.append_block_param(normal, I64);
            let h = b.import_function(h, hs);
            b.ins().try_call(h, &[p[1]], normal, &[p[0]], pad, &[]);
            b.switch_to_block(normal);
            let s = b.ins().isub(r, x);
            b.ins().return_(&[s]);
            b.switch_to_block(pad);
            let z = b.ins().iconst(I64, -1);
            b.ins().return_(&[z]);
        });
        // SAFETY: a function of that signature.
        let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(p) };
        assert_eq!((5, 30, f(5, 30)), (5, 30, 25));
    }

    /// A pinned parameter read at the head of a loop closed by the call.
    #[test]
    #[ignore = "gap audit 2.2: a pinned parameter is not read back after an internal `try_call`"]
    fn pinned_param_around_an_internal_try_call_back_edge() {
        let mut m = Module::new();
        let hs = Signature::new(&[I64], &[I64]).with_call_conv(CallConv::Internal);
        let h = m.declare_extern("h", hs.clone(), clobber_internal as *const () as *const u8);
        let (p, _) = build(&mut m, Signature::new(&[I64, I64], &[I64]), |b, p| {
            b.pin_param(0);
            let head = b.create_block();
            let body = b.create_block();
            let exit = b.create_block();
            let pad = b.create_block();
            let i = b.append_block_param(head, I64);
            b.ins().jump(head, &[p[1]]);
            b.switch_to_block(head);
            let sum = b.ins().iadd(i, p[0]);
            let done = b.ins().icmp_imm(IntCC::Sgt, sum, 100);
            b.ins().brif(done, exit, &[], body, &[]);
            b.switch_to_block(exit);
            b.ins().return_(&[sum]);
            b.switch_to_block(pad);
            let z = b.ins().iconst(I64, -1);
            b.ins().return_(&[z]);
            b.switch_to_block(body);
            let h = b.import_function(h, hs);
            b.ins().try_call(h, &[sum], head, &[], pad, &[]);
        });
        // SAFETY: a function of that signature.
        let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(p) };
        assert_eq!((7, 3, f(7, 3)), (7, 3, 101));
    }

    /// A second entry's parameter, stored to a variable in a register, read in
    /// a block laid out before the entry after the variable is set again.
    #[test]
    #[ignore = "gap audit 2.4: an entry's parameter shares the register of a variable that is overwritten"]
    fn entry_param_computed_into_a_variable_set_in_an_earlier_block() {
        let mut m = Module::new();
        let sig = Signature::new(&[I64], &[I64]);
        let (p, entries) = build(&mut m, sig.clone(), |b, p| {
            let var = b.declare_var(I64);
            let entry2 = b.create_entry_block(sig);
            let q = b.block_params(entry2)[0];
            let use_ = b.create_block();
            b.def_var(var, p[0]);
            let x = b.use_var(var);
            b.ins().return_(&[x]);
            b.switch_to_block(use_);
            let c = b.ins().iconst(I64, 1000);
            b.def_var(var, c);
            let y = b.use_var(var);
            let s = b.ins().iadd(y, q);
            b.ins().return_(&[s]);
            b.switch_to_block(entry2);
            b.def_var(var, q);
            b.ins().jump(use_, &[]);
        });
        // SAFETY: the second entry has that signature.
        let f: extern "C" fn(i64) -> i64 =
            unsafe { std::mem::transmute(p.add(entries[0] as usize)) };
        assert_eq!((5, f(5)), (5, 1005));
    }

    #[inline(never)]
    extern "C" fn take_i8(x: i8) -> i64 {
        std::hint::black_box(());
        x as i64
    }
    #[inline(never)]
    extern "C" fn take_u16(x: u16) -> i64 {
        x as i64
    }

    /// Narrow arguments to C functions: their upper bits.
    #[test]
    #[ignore = "gap audit 2.5: narrow arguments to C functions are not extended (seen in release builds)"]
    fn narrow_arguments_to_c() {
        let mut m = Module::new();
        let s8 = Signature::new(&[I8], &[I64]);
        let s16 = Signature::new(&[I16], &[I64]);
        let h8 = m.declare_extern("h8", s8.clone(), take_i8 as *const () as *const u8);
        let h16 = m.declare_extern("h16", s16.clone(), take_u16 as *const () as *const u8);
        let (p, _) = build(&mut m, Signature::new(&[I64], &[I64]), |b, p| {
            let x = b.ins().ireduce(I8, p[0]);
            let y = b.ins().ireduce(I16, p[0]);
            let h8 = b.import_function(h8, s8);
            let h16 = b.import_function(h16, s16);
            let c = b.ins().call(h8, &[x]);
            let r = b.inst_results(c)[0];
            let c = b.ins().call(h16, &[y]);
            let q = b.inst_results(c)[0];
            let q = b.ins().imul_imm(q, 1000);
            let s = b.ins().iadd(r, q);
            b.ins().return_(&[s]);
        });
        // SAFETY: a function of that signature.
        let f: extern "C" fn(i64) -> i64 = unsafe { std::mem::transmute(p) };
        let x = 0x12345i64;
        assert_eq!((x, f(x)), (x, x as i8 as i64 + (x as u16 as i64) * 1000));
    }
}

// =========================================================================
// 3. The AArch64 backend
// =========================================================================

#[cfg(target_arch = "aarch64")]
mod a64 {
    use Type::*;
    use thinjit::{CallConv, Function, FunctionBuilder, Module, Signature, Type, Value};

    use std::cell::Cell;
    thread_local! {
        static MOD: Cell<*const Module> = const { Cell::new(std::ptr::null()) };
    }
    /// Goes on at `pc` in the frame `fp`, all other registers overwritten.
    #[unsafe(naked)]
    extern "C" fn resume(_fp: usize, _pc: usize) -> ! {
        std::arch::naked_asm!(
            "mov x19, #0x777",
            "mov x20, #0x777",
            "mov x21, #0x777",
            "mov x22, #0x777",
            "mov x23, #0x777",
            "mov x24, #0x777",
            "mov x25, #0x777",
            "mov x26, #0x777",
            "mov x27, #0x777",
            "mov x28, #0x777",
            "mov x29, x0",
            "mov sp, x0",
            "br x1",
        );
    }
    extern "C" fn raise_impl(fp: usize, ret_addr: usize) {
        // SAFETY: `MOD` points to the live module for the duration of the test.
        let module = unsafe { &*MOD.with(|m| m.get()) };
        resume(fp, module.landing_pad(ret_addr).expect("landing pad"))
    }
    #[unsafe(naked)]
    extern "C" fn raise(_fp: usize) {
        std::arch::naked_asm!("mov x1, x30", "b {f}", f = sym raise_impl);
    }

    fn build_and_finalize(
        m: &mut Module,
        sig: Signature,
        body: impl FnOnce(&mut FunctionBuilder, &[Value]),
    ) -> *const u8 {
        let id = m.declare_function("f", sig.clone());
        let mut func = Function::new("f", sig);
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let ps = b.block_params(entry).to_vec();
        body(&mut b, &ps);
        b.finalize();
        m.define_function(id, &func)
            .unwrap_or_else(|e| panic!("{e}\n{func}"));
        m.finalize().unwrap();
        m.get_function(id).unwrap()
    }

    /// After a `br_table`, the block laid out next, a target without arguments,
    /// starts with the `kept_regs` of the default edge's moves, though the table
    /// goes to it past them.
    fn br_table_next_block(num_targets: usize) {
        #[unsafe(naked)]
        extern "C" fn noop_internal() {
            std::arch::naked_asm!("ret");
        }
        let mut m = Module::new();
        let isig = Signature::new(&[], &[]).with_call_conv(CallConv::Internal);
        let h = m.declare_extern(
            "noop_internal",
            isig.clone(),
            noop_internal as *const () as *const u8,
        );
        let ptr = build_and_finalize(&mut m, Signature::new(&[I64, I64], &[I64]), |b, p| {
            let (idx, val) = (p[0], p[1]);
            let head = b.create_block();
            let hp = b.append_block_param(head, I64);
            let exit = b.create_block();
            let other = b.create_block();
            let next = b.ins().iadd_imm(val, 1);
            b.ins().jump(head, &[val]);

            b.switch_to_block(head);
            // The internal call puts `idx`, `hp` and `next` in the frame.
            let fref = b.import_function(h, isig);
            b.ins().call(fref, &[]);
            let mut targets: Vec<(thinjit::Block, &[Value])> = vec![(exit, &[])];
            targets.resize(num_targets, (other, &[]));
            // The default writes `next` over `hp`, through a spare register.
            let back = [next];
            let jt = b.create_jump_table((head, &back), &targets);
            b.ins().br_table(idx, jt);

            b.switch_to_block(exit);
            b.ins().return_(&[hp]);
            b.switch_to_block(other);
            b.ins().return_(&[val]);
        });
        // SAFETY: a finalized function of this signature.
        let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(ptr) };
        assert_eq!(
            (num_targets, 0i64, 1234i64, f(0, 1234)),
            (num_targets, 0i64, 1234i64, 1234)
        );
    }

    /// Dispatched by compares.
    #[test]
    #[ignore = "gap audit 3.1: the block after a `br_table` believes the default edge ran"]
    fn br_table_next_block_does_not_inherit_default_edge_kept_regs() {
        br_table_next_block(1);
    }

    /// Dispatched through a table.
    #[test]
    #[ignore = "gap audit 3.1: the block after a `br_table` believes the default edge ran"]
    fn large_br_table_next_block_does_not_inherit_default_edge_kept_regs() {
        br_table_next_block(6);
    }

    /// A landing pad's block laid out right after its `try_call` of a C function
    /// starts with the `kept_regs` of the normal return, though the unwinder has
    /// overwritten all registers on the way to it.
    #[test]
    #[ignore = "gap audit 3.2: a landing pad right after its `try_call` believes the call returned"]
    fn pad_laid_out_after_try_call_does_not_inherit_kept_regs() {
        const N: usize = 12;
        let mut m = Module::new();
        let hsig = Signature::new(&[I64], &[]);
        let h = m.declare_extern("raise", hsig.clone(), raise as *const () as *const u8);
        let ptr = build_and_finalize(&mut m, Signature::new(&[I64], &[I64]), |b, p| {
            let fp = b.ins().get_frame_pointer();
            let fref = b.import_function(h, hsig);
            let ok = b.create_block();
            let pad = b.create_block();
            // Read after the pad, so in the frame; also still in spare registers.
            let vs: Vec<Value> = (0..N)
                .map(|k| b.ins().load(I64, p[0], 8 * k as i32))
                .collect();
            b.ins().try_call(fref, &[fp], ok, &[], pad, &[]);

            b.switch_to_block(pad);
            let mut sum = vs[0];
            for &v in &vs[1..] {
                sum = b.ins().iadd(sum, v);
            }
            b.ins().return_(&[sum]);

            b.switch_to_block(ok);
            let zero = b.ins().iconst(I64, 0);
            b.ins().return_(&[zero]);
        });
        MOD.with(|c| c.set(&m as *const Module));
        // SAFETY: a finalized function of this signature.
        let f: extern "C" fn(*const i64) -> i64 = unsafe { std::mem::transmute(ptr) };
        let data: [i64; N] = std::array::from_fn(|k| 1 << k);
        let got = f(data.as_ptr());
        MOD.with(|c| c.set(std::ptr::null()));
        assert_eq!((data, got), (data, (1 << N) - 1));
    }

    /// The same with an internal callee: what the pad's block inherits are the
    /// moves of the normal edge, which has not been taken.
    #[test]
    #[ignore = "gap audit 3.2: a landing pad right after its `try_call` believes the call returned"]
    fn pad_laid_out_after_internal_try_call_does_not_inherit_kept_regs() {
        let mut m = Module::new();
        let hsig = Signature::new(&[I64], &[]).with_call_conv(CallConv::Internal);
        let h = m.declare_extern("raise", hsig.clone(), raise as *const () as *const u8);
        let ptr = build_and_finalize(&mut m, Signature::new(&[I64], &[I64]), |b, p| {
            let fp = b.ins().get_frame_pointer();
            let fref = b.import_function(h, hsig);
            let head = b.create_block();
            let hp = b.append_block_param(head, I64);
            let pad = b.create_block();
            let next = b.ins().iadd_imm(p[0], 1);
            b.ins().jump(head, &[p[0]]);

            b.switch_to_block(head);
            b.ins().try_call(fref, &[fp], head, &[next], pad, &[]);
            b.switch_to_block(pad);
            b.ins().return_(&[hp]);
        });
        MOD.with(|c| c.set(&m as *const Module));
        // SAFETY: a finalized function of this signature.
        let f: extern "C" fn(i64) -> i64 = unsafe { std::mem::transmute(ptr) };
        let got = f(1234);
        MOD.with(|c| c.set(std::ptr::null()));
        assert_eq!((1234i64, got), (1234i64, 1234));
    }
}
