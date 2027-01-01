//! Reproducing unit tests for bugs found during repository review.

use Type::*;
#[cfg(target_arch = "x86_64")]
use thinjit::FloatCC;
use thinjit::{
    CallConv, Compiler, Error, Function, FunctionBuilder, IntCC, Module, Signature, Type, Value,
};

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

// =========================================================================
// Generic / cross-platform bugs
// =========================================================================

/// `Function::frame_slot_size()` wraps in `u32`/`i32` for large frame slots
/// (e.g. `0x8000_0000` -> `-2147483648`), bypassing `layout_frame`'s max-frame
/// check instead of returning `Error::Unsupported`.
#[test]
fn oversized_frame_slot_returns_unsupported() {
    let sig = Signature::new(&[], &[I64]);
    let mut func = Function::new("f", sig);
    let mut b = FunctionBuilder::new(&mut func);
    let entry = b.create_block();
    b.switch_to_block(entry);
    let _slot = b.create_frame_slot(0x8000_0000);
    let z = b.ins().iconst(I64, 0);
    b.ins().return_(&[z]);
    b.finalize();
    let got = Compiler::new().compile(&func);
    assert_eq!(
        (0x8000_0000u32, matches!(got, Err(Error::Unsupported(_)))),
        (0x8000_0000u32, true)
    );
}

/// `ir.rs` and `docs/design.md` specify that `fcvt_to_sint` gives `i32::MIN` /
/// `i64::MIN` (x86's behaviour) for NaN and out-of-range floats, but AArch64
/// emits bare `fcvtzs` (giving `0` for NaN and `MAX` for `+inf`).
#[test]
fn fcvt_to_sint_nan_and_overflow_match_ir_spec() {
    let mut m = Module::new();
    let f64_to_i64_ptr = build_and_finalize(&mut m, Signature::new(&[F64], &[I64]), |b, p| {
        let r = b.ins().fcvt_to_sint(I64, p[0]);
        b.ins().return_(&[r]);
    });
    let f64_to_i32_ptr = build_and_finalize(&mut m, Signature::new(&[F64], &[I32]), |b, p| {
        let r = b.ins().fcvt_to_sint(I32, p[0]);
        b.ins().return_(&[r]);
    });
    // SAFETY: finalized functions with matching C signatures.
    let (to_i64, to_i32) = unsafe {
        (
            std::mem::transmute::<*const u8, thinjit::system_v!(extern "C" fn(f64) -> i64)>(
                f64_to_i64_ptr,
            ),
            std::mem::transmute::<*const u8, thinjit::system_v!(extern "C" fn(f64) -> i32)>(
                f64_to_i32_ptr,
            ),
        )
    };
    for x in [f64::NAN, f64::INFINITY, 1e30] {
        assert_eq!((x.to_bits(), to_i64(x)), (x.to_bits(), i64::MIN));
        assert_eq!((x.to_bits(), to_i32(x)), (x.to_bits(), i32::MIN));
    }
}

// =========================================================================
// x86-64 bugs
// =========================================================================

/// `GetStackPointer` is pinned to `RSP` (`x64/mod.rs:2092`). Using it as the
/// second operand of 3-operand `iadd` or as the operand of `imul` by 2/3/5/9
/// emits `lea_sib(..., index = RSP)`, which panics in debug and silently drops
/// the index register in release.
#[cfg(target_arch = "x86_64")]
#[test]
fn x64_get_stack_pointer_in_iadd_and_imul() {
    let mut m = Module::new();
    let ptr = build_and_finalize(&mut m, Signature::new(&[I64], &[I64]), |b, p| {
        let x = p[0];
        let sp = b.ins().get_stack_pointer();
        // `iadd(x, sp)` with `x` and `sp` both still live -> `lea_sib(d, x, RSP, 0, 0)`
        let sum = b.ins().iadd(x, sp);
        // `imul(sp, 3)` -> `lea_sib(d, RSP, RSP, 1, 0)`
        let triple = b.ins().imul_imm(sp, 3);
        let diff = b.ins().isub(triple, sum);
        // `triple - (x + sp) = 2 * sp - x`; subtract `sp` twice to cancel `sp`.
        let r1 = b.ins().isub(diff, sp);
        let r2 = b.ins().isub(r1, sp);
        let out = b.ins().iadd(r2, x);
        b.ins().return_(&[out]);
    });
    // SAFETY: finalized function with signature `extern "C" fn(i64) -> i64`.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) = unsafe { std::mem::transmute(ptr) };
    let got = f(12345);
    assert_eq!((12345i64, got), (12345i64, 0));
}

/// `GetStackPointer` folded as a SIB index into `Load` emits `movzx_sib` with
/// `index = RSP`, panicking in debug and silently dropping `+ sp` in release.
#[cfg(target_arch = "x86_64")]
#[test]
fn x64_get_stack_pointer_in_sib_load() {
    let mut m = Module::new();
    let ptr = build_and_finalize(&mut m, Signature::new(&[I64], &[I64]), |b, p| {
        let sp = b.ins().get_stack_pointer();
        // `base = p[0] - sp`, then `addr = base + sp` folds to SIB `[base + RSP]`.
        let base = b.ins().isub(p[0], sp);
        let addr = b.ins().iadd(base, sp);
        let val = b.ins().load(I64, addr, 0);
        b.ins().return_(&[val]);
    });
    // SAFETY: finalized function reading one `i64` from the provided pointer.
    let f: thinjit::system_v!(extern "C" fn(*const i64) -> i64) =
        unsafe { std::mem::transmute(ptr) };
    let data = 0x1234_5678_9abc_def0i64;
    let got = f(&data);
    assert_eq!((data, got), (data, data));
}

/// `live_after_call` / `reads()` inspects direct IR operands and does not see
/// `base` folded into a `Load` by `fold_addrs`. When a call sits between
/// `addr = iadd base, 8` and `load addr + 0`, `base` is wrongly assigned a
/// caller-saved register and clobbered by the call.
#[cfg(target_arch = "x86_64")]
#[test]
fn x64_folded_addr_base_live_across_call() {
    // Clobbers all caller-saved GPRs (`r10`, `r11`, `rsi`, `rdx`, `r8`, `r9`)
    // with `wrong_ptr` (`rdi`) so miscompiled code reads from `wrong_ptr`
    // instead of segfaulting.
    thinjit::system_v! {
        #[unsafe(naked)]
        extern "C" fn clobber_caller_saved(_wrong_ptr: *const i64) -> i64 {
            std::arch::naked_asm!(
                "mov r10, rdi",
                "mov r11, rdi",
                "mov rsi, rdi",
                "mov rdx, rdi",
                "mov r8, rdi",
                "mov r9, rdi",
                "xor eax, eax",
                "ret",
            );
        }
    }

    let mut m = Module::new();
    let helper_sig = Signature::new(&[I64], &[I64]);
    let helper = m.declare_extern(
        "clobber_caller_saved",
        helper_sig.clone(),
        clobber_caller_saved as *const () as *const u8,
    );
    let ptr = build_and_finalize(&mut m, Signature::new(&[I64, I64], &[I64]), |b, p| {
        let base = p[0];
        let wrong = p[1];
        // Jump to a second block so `base.home == SHARED` and `live_after_call` runs.
        let b1 = b.create_block();
        let _first = b.ins().load(I64, base, 0);
        b.ins().jump(b1, &[]);
        b.switch_to_block(b1);
        let addr = b.ins().iadd_imm(base, 8);
        let h = b.import_function(helper, helper_sig);
        let _ = b.ins().call(h, &[wrong]);
        let val = b.ins().load(I64, addr, 0);
        b.ins().return_(&[val]);
    });
    // SAFETY: finalized function reading from valid `[i64; 2]` slices.
    let f: thinjit::system_v!(extern "C" fn(*const i64, *const i64) -> i64) =
        unsafe { std::mem::transmute(ptr) };
    let right = [11i64, 42i64];
    let wrong = [999i64, 999i64];
    let got = f(right.as_ptr(), wrong.as_ptr());
    assert_eq!((right[1], got), (right[1], 42));
}

/// `fold_bit_tests` drops a `high_bit` constant (`1 << 40`) whenever
/// `span[r].uses == 1` and the next instruction tests `r`, even when a later
/// dead instruction left `span[r].last` stale so `binary()`'s `unread()`
/// rejects `test_bits` and tries to emit normal `and` with the dropped constant.
#[cfg(target_arch = "x86_64")]
#[test]
fn x64_fold_bit_test_with_dead_use_keeps_constant() {
    let mut m = Module::new();
    let ptr = build_and_finalize(&mut m, Signature::new(&[I64], &[I8]), |b, p| {
        let x = p[0];
        let bit = b.ins().iconst(I64, 1i64 << 40);
        let r = b.ins().band(x, bit);
        let z = b.ins().iconst(I64, 0);
        let eq = b.ins().icmp(IntCC::Eq, r, z);
        // Dead pure instruction: dropped by `drop_unused_values`, leaving
        // `r.uses == 1` while `r.last` still points here.
        let _dead = b.ins().iadd(r, x);
        b.ins().return_(&[eq]);
    });
    // SAFETY: finalized function with signature `extern "C" fn(i64) -> i8`.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i8) = unsafe { std::mem::transmute(ptr) };
    for x in [0i64, 1, 1i64 << 40, !(1i64 << 40)] {
        let want = i8::from((x & (1i64 << 40)) == 0);
        assert_eq!((x, f(x)), (x, want));
    }
}

/// `small_head` duplicates a loop header inline after `block_args` without
/// clearing `slot_xmms`. When `body` caches a private `f64` stack slot in an
/// XMM register that `block_args` then overwrites with the next loop parameter,
/// the inlined header reads the overwritten parameter instead of the slot.
#[cfg(target_arch = "x86_64")]
#[test]
fn x64_small_head_invalidates_slot_xmms_after_block_args() {
    let mut m = Module::new();
    let ptr = build_and_finalize(&mut m, Signature::new(&[F64], &[I64]), |b, p| {
        // Private `f64` slot with 3 accesses (< 4, so not promoted to `var_xreg`).
        let ss = b.create_stack_slot(8);
        let zero_f = b.ins().f64const(0.0);
        let one_f = b.ins().f64const(1.0);
        let zero_i = b.ins().iconst(I64, 0);
        b.ins().stack_store(zero_f, ss, 0);

        let head = b.create_block();
        let body = b.create_block();
        let next_step = b.create_block();
        let exit_from_head = b.create_block();
        let exit_from_body = b.create_block();
        let hi = b.append_block_param(head, I64);
        let hp = b.append_block_param(head, F64);
        b.ins().jump(head, &[zero_i, p[0]]);

        // Small header (3 instructions -> duplicated by `small_head`):
        // compares `prev = ss0` against `hp`; stays in loop while `prev < hp`.
        b.switch_to_block(head);
        let prev = b.ins().stack_load(F64, ss, 0);
        let ok = b.ins().fcmp(FloatCC::Lt, prev, hp);
        b.ins().brif(ok, body, &[], exit_from_head, &[]);

        b.switch_to_block(body);
        let done = b.ins().icmp_imm(IntCC::Ne, hi, 0);
        b.ins().brif(done, exit_from_body, &[], next_step, &[]);

        b.switch_to_block(next_step);
        // Compute `hp_next = hp + 1.0` BEFORE `stack_store(hp, ss, 0)` so `hp`
        // stays live in its own XMM register (`XMM8`) while `hp_next` takes
        // `XMM9`. Then `stack_store(hp, ss, 0)` records `slot_xmms[XMM8] = ss`,
        // and `jump head(hi_next, hp_next)` overwrites `XMM8` with `hp_next`
        // without clearing `slot_xmms` before inlining `head`.
        let hp_next = b.ins().fadd(hp, one_f);
        let hi_next = b.ins().iadd_imm(hi, 1);
        b.ins().stack_store(hp, ss, 0);
        b.ins().jump(head, &[hi_next, hp_next]);

        b.switch_to_block(exit_from_head);
        let bad = b.ins().iconst(I64, 0);
        b.ins().return_(&[bad]);

        b.switch_to_block(exit_from_body);
        let good = b.ins().iconst(I64, 1);
        b.ins().return_(&[good]);
    });
    // SAFETY: finalized function with signature `extern "C" fn(f64) -> i64`.
    let f: thinjit::system_v!(extern "C" fn(f64) -> i64) = unsafe { std::mem::transmute(ptr) };
    // Round 0: ss=0.0 < hp=1.0 -> body (hi=0) -> ss=1.0, jump head(1, 2.0).
    // Round 1: ss=1.0 < hp=2.0 -> body (hi=1) -> exit_from_body returning 1.
    assert_eq!((1.0f64, f(1.0)), (1.0f64, 1));
}

/// In an `Internal` function (`no_rbp == true`), `stack_addr_fold` folds a
/// `Load` offset near `i32::MAX` onto `stack_addr`, causing `frame_at!`
/// (`self.frame + disp`) to overflow `i32` (panicking in debug, wrapping by
/// 4 GiB in release).
#[cfg(target_arch = "x86_64")]
#[test]
fn x64_internal_stack_addr_fold_large_offset_no_overflow() {
    let sig = Signature::new(&[], &[I64]).with_call_conv(CallConv::Internal);
    let mut func = Function::new("f", sig);
    let mut b = FunctionBuilder::new(&mut func);
    let entry = b.create_block();
    b.switch_to_block(entry);
    let ss = b.create_stack_slot(8);
    let p = b.ins().stack_addr(ss, 0);
    // `slot_disp` is `-8`, `frame` is `24`, so `frame + (slot_disp + off)` overflows `i32`.
    let v = b.ins().load(I64, p, i32::MAX - 4);
    b.ins().return_(&[v]);
    b.finalize();
    let compiled = Compiler::new().compile(&func).unwrap();
    // In release, the wrapped displacement becomes negative (`-2147483636` = `0x8000_000c`).
    // Check the code did not wrap a positive offset into a negative `disp32`.
    let code = compiled.code();
    let bad = (24i32.wrapping_add((-8i32).wrapping_add(i32::MAX - 4))).to_le_bytes();
    assert_eq!(
        (i32::MAX - 4, code.windows(4).any(|w| w == bad)),
        (i32::MAX - 4, false)
    );
}

/// `pin_in_rax` computes `-[0, step][k]` in `i32` (`x64/mod.rs:3321`). When a
/// `CallConv::Pinned` indirect call uses `p1` as `callee` and passes
/// `p1 + i32::MIN` as `args[1]`, `-i32::MIN` panics in debug and wraps to
/// `-2147483648` (off by 4 GiB) in release.
#[cfg(target_arch = "x86_64")]
#[test]
fn x64_pinned_indirect_call_step_i32_min() {
    let sig = Signature::new(&[I64, I64], &[I64]).with_call_conv(CallConv::Pinned);
    let mut func = Function::new("f", sig.clone());
    let mut b = FunctionBuilder::new(&mut func);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let [p0, p1] = *b.block_params(entry) else {
        unreachable!()
    };
    let sref = b.import_signature(sig);
    let step = b.ins().iconst(I64, i64::from(i32::MIN));
    let next_p1 = b.ins().iadd(p1, step);
    let c = b.ins().call_indirect(sref, p1, &[p0, next_p1]);
    let r = b.inst_results(c)[0];
    b.ins().return_(&[r]);
    b.finalize();
    // Must not panic in debug; in release must not emit `lea rax, [r15 - 2147483648]`
    // (`49 8d 87 00 00 00 80`) which subtracts 2^31 a second time instead of adding 2^31.
    let compiled = Compiler::new().compile(&func).unwrap();
    let bad_lea = [0x49u8, 0x8d, 0x87, 0x00, 0x00, 0x00, 0x80];
    assert_eq!(
        (
            i32::MIN,
            compiled.code().windows(bad_lea.len()).any(|w| w == bad_lea)
        ),
        (i32::MIN, false)
    );
}

/// `ir.rs:312-313` documents that `sdiv` (not `srem`) of `INT_MIN` by `-1`
/// traps, and `divide_by_const` returns `0` for `srem(i64::MIN, -1)`. Dynamic
/// `srem(i64::MIN, -1)` on x86-64 emits unguarded `idiv` and traps with `SIGFPE`.
#[cfg(target_arch = "x86_64")]
#[test]
fn x64_dynamic_srem_min_by_neg_one_returns_zero() {
    const VAR: &str = "THINJIT_TEST_SREM_MIN";
    if std::env::var_os(VAR).is_some() {
        let mut m = Module::new();
        let ptr = build_and_finalize(&mut m, Signature::new(&[I64, I64], &[I64]), |b, p| {
            let r = b.ins().srem(p[0], p[1]);
            b.ins().return_(&[r]);
        });
        // SAFETY: finalized function with signature `extern "C" fn(i64, i64) -> i64`.
        let f: thinjit::system_v!(extern "C" fn(i64, i64) -> i64) =
            unsafe { std::mem::transmute(ptr) };
        let got = f(i64::MIN, -1);
        assert_eq!((i64::MIN, -1i64, got), (i64::MIN, -1i64, 0));
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "x64_dynamic_srem_min_by_neg_one_returns_zero"])
        .env(VAR, "1")
        .output()
        .unwrap();
    assert_eq!(
        (i64::MIN, -1i64, out.status.code(), out.status.success()),
        (i64::MIN, -1i64, Some(0), true)
    );
}

// =========================================================================
// AArch64 bugs
// =========================================================================

/// In an `Internal` AArch64 function (`no_fp == true`), folding `stack_addr`
/// with a large `Load` offset `>= 16 MiB` into `Fold::Slot` causes `add_offset`
/// to emit `add_reg(..., SP, ...)` = `add x17, xzr, x17` (dropping `SP`!).
/// A large negative offset (`i32::MIN`) also overflows `slot_disp + o` in `i32`.
#[cfg(target_arch = "aarch64")]
#[test]
fn aarch64_internal_fold_slot_large_offset() {
    // 1. Offset >= 16 MiB in Internal function: emits `add x17, xzr, x17` (`0x8b11_03f1`).
    let sig = Signature::new(&[], &[I64]).with_call_conv(CallConv::Internal);
    let mut func = Function::new("f_big", sig.clone());
    let mut b = FunctionBuilder::new(&mut func);
    let entry = b.create_block();
    b.switch_to_block(entry);
    let ss = b.create_stack_slot(8);
    let p = b.ins().stack_addr(ss, 0);
    let v = b.ins().load(I64, p, 20_000_000);
    b.ins().return_(&[v]);
    b.finalize();
    let compiled = Compiler::new().compile(&func).unwrap();
    let words: Vec<u32> = compiled
        .code()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();
    // `0x8b11_03f1` is `add x17, xzr, x17` (dropped `SP`).
    assert_eq!(
        (20_000_000i32, words.contains(&0x8b11_03f1)),
        (20_000_000i32, false)
    );

    // 2. Offset `i32::MIN` overflows `self.slot_disp[ss] + o` in `mem_addr`.
    let mut func2 = Function::new("f_min", sig);
    let mut b2 = FunctionBuilder::new(&mut func2);
    let e2 = b2.create_block();
    b2.switch_to_block(e2);
    let ss2 = b2.create_stack_slot(8);
    let p2 = b2.ins().stack_addr(ss2, 0);
    let v2 = b2.ins().load(I64, p2, i32::MIN);
    b2.ins().return_(&[v2]);
    b2.finalize();
    let _ = Compiler::new().compile(&func2).unwrap();
}

/// On AArch64, `InstData::Store` for `F64` computes `base` into `SCRATCH0` via
/// `mem_addr` and then calls `load_fpr(value, FSCRATCH0)`, which calls
/// `fldr_off(FSCRATCH0, FP, disp, SCRATCH0)`. When `addr` is spilled, `value`
/// is spilled at `disp < -256` (outside `ldur`), and no spare GPR is free,
/// `fldr_off` overwrites `SCRATCH0` (destroying `addr`) and stores to the stack
/// instead of `[addr]`.
#[cfg(target_arch = "aarch64")]
#[test]
fn aarch64_float_store_spilled_value_and_addr_large_frame() {
    let mut m = Module::new();
    let ptr = build_and_finalize(&mut m, Signature::new(&[I64, F64], &[I64]), |b, p| {
        // Push spilled values below `FP - 256` so `fldr_off` needs `SCRATCH0`.
        let _pad = b.create_stack_slot(512);
        let addr = p[0];
        let seed_f = p[1];

        // Create 30 live GPRs and 34 live FPRs whose intervals span the store,
        // and use `addr` and `val_to_store` LAST so linear scan (which evicts
        // the interval ending last) spills BOTH `addr` and `val_to_store` at
        // `disp < -256` while leaving 0 spare GPRs.
        let mut gprs = Vec::new();
        for k in 0..30i64 {
            let c = b.ins().iconst(I64, k + 1);
            gprs.push(b.ins().iadd(addr, c));
        }
        let one_f = b.ins().f64const(1.0);
        let val_to_store = b.ins().fadd(seed_f, one_f);
        let mut fprs = Vec::new();
        let mut cur = seed_f;
        for _ in 0..34 {
            cur = b.ins().fadd(cur, one_f);
            fprs.push(cur);
        }

        b.ins().store(val_to_store, addr, 0);

        let mut acc = b.ins().iconst(I64, 0);
        for g in gprs {
            acc = b.ins().bxor(acc, g);
        }
        let mut facc = b.ins().f64const(0.0);
        for f in fprs {
            facc = b.ins().fadd(facc, f);
        }
        // Use `addr` and `val_to_store` strictly AFTER all other GPRs/FPRs so
        // they have the largest `hi` and are chosen for eviction.
        let fbits = b.ins().bitcast(I64, facc);
        let acc = b.ins().bxor(acc, fbits);
        let vbits = b.ins().bitcast(I64, val_to_store);
        let out = b.ins().bxor(acc, vbits);
        let out = b.ins().bxor(out, addr);
        b.ins().return_(&[out]);
    });
    // SAFETY: finalized function writing one `f64` to `out_buf`.
    let f: thinjit::system_v!(extern "C" fn(*mut f64, f64) -> i64) =
        unsafe { std::mem::transmute(ptr) };
    let mut out_buf = 0.0f64;
    let _ = f(&mut out_buf, 41.5);
    assert_eq!((41.5f64, out_buf), (41.5f64, 42.5));
}

/// In `emit_parallel_move` (`aarch64/mod.rs:5807-5845`), `kept_regs` is cleared
/// for register destinations before the move loop, not as moves execute. When a
/// move writes a spilled parameter `p1` from an argument register (`X0`),
/// `spill_gpr` records `kept_regs |= 1 << 0`; a subsequent move writing a
/// register parameter `p2` assigned to `X0` overwrites `X0` without clearing
/// `kept_regs`, so the sole-predecessor target block reads `p2` for `p1`.
#[cfg(target_arch = "aarch64")]
#[test]
fn aarch64_parallel_move_does_not_leave_stale_kept_arg_reg() {
    thinjit::system_v! {
        #[unsafe(naked)]
        extern "C" fn noop_internal() {
            std::arch::naked_asm!("ret");
        }
    }
    let mut m = Module::new();
    let isig = Signature::new(&[], &[]).with_call_conv(CallConv::Internal);
    let h_int = m.declare_extern(
        "noop_internal",
        isig.clone(),
        noop_internal as *const () as *const u8,
    );
    let ptr = build_and_finalize(&mut m, Signature::new(&[I64], &[I64]), |b, p| {
        let seed = p[0];
        let c0 = b.ins().iconst(I64, 0);
        let c222 = b.ins().iconst(I64, 222);

        // Occupy the 7 caller-saved non-arg GPRs (`x9..x15`) across the loop
        // so `p_in_x0` is allocated an argument register (`x0..x7`, in `ARG_MASK`).
        let mut fill = Vec::new();
        for k in 0..7i64 {
            fill.push(b.ins().iadd_imm(seed, k + 1));
        }

        let head = b.create_block();
        let body = b.create_block();
        let next_round = b.create_block();
        let exit_ok = b.create_block();
        let exit_bad = b.create_block();

        let p_spilled = b.append_block_param(head, I64);
        let p_in_x0 = b.append_block_param(head, I64);
        let hi = b.append_block_param(head, I64);

        b.ins().jump(head, &[seed, seed, c0]);

        // Small header (2 instructions -> duplicated inline by `small_head`).
        b.switch_to_block(head);
        let ok = b.ins().icmp_imm(IntCC::Eq, p_spilled, 111);
        b.ins().brif(ok, body, &[], exit_bad, &[]);

        b.switch_to_block(body);
        let done = b.ins().icmp_imm(IntCC::Ne, hi, 0);
        b.ins().brif(done, exit_ok, &[], next_round, &[]);

        b.switch_to_block(next_round);
        let hi_next = b.ins().iadd_imm(hi, 1);
        // Move 0 (`p_spilled <- p_in_x0`) stores arg-reg `p_in_x0` (111) to
        // `p_spilled`'s spill slot and sets `kept_regs` for that arg reg.
        // Move 1 (`p_in_x0 <- 222`) overwrites that arg reg with 222 without
        // clearing `kept_regs`. The inlined `small_head` then reads 222 for
        // `p_spilled` and exits via `exit_bad` (0) instead of `exit_ok` (111).
        b.ins().jump(head, &[p_in_x0, c222, hi_next]);

        b.switch_to_block(exit_ok);
        // Use `fill` before the internal call so `fill` does not cross it and
        // stays in `x9..x15`.
        let mut mask = b.ins().iconst(I64, 0);
        for v in fill {
            mask = b.ins().bxor(mask, v);
        }
        let zero_from_fill = b.ins().bxor(mask, mask);
        // Internal call forces `p_spilled` to spill.
        let iref = b.import_function(h_int, isig);
        let _ = b.ins().call(iref, &[]);
        let out = b.ins().iadd(p_spilled, zero_from_fill);
        b.ins().return_(&[out]);

        b.switch_to_block(exit_bad);
        let bad = b.ins().iconst(I64, 0);
        b.ins().return_(&[bad]);
    });
    // SAFETY: finalized function with signature `extern "C" fn(i64) -> i64`.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) = unsafe { std::mem::transmute(ptr) };
    let got = f(111);
    assert_eq!((111i64, got), (111i64, 111));
}

/// `emit_pads` (`aarch64/mod.rs:5744-5764`) does not clear `self.kept_regs`
/// between independent landing pads. When pad 0 loads a spilled value into a
/// spare register, pad 1 wrongly assumes that spare register already holds the
/// value even though the unwinder clobbered all registers except `FP`.
#[cfg(target_arch = "aarch64")]
#[test]
fn aarch64_second_landing_pad_reloads_spilled_arg() {
    use std::cell::Cell;
    thread_local! {
        static MOD: Cell<*const Module> = const { Cell::new(std::ptr::null()) };
    }
    unsafe fn resume_clobber_all(fp: usize, pc: usize) -> ! {
        // SAFETY: `pc` is a landing pad of live frame `fp`; every non-FP GPR is
        // clobbered as an unwinder does.
        unsafe {
            std::arch::asm!(
                "mov x9, #0x777",
                "mov x10, #0x777",
                "mov x11, #0x777",
                "mov x12, #0x777",
                "mov x13, #0x777",
                "mov x14, #0x777",
                "mov x15, #0x777",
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
                in("x0") fp,
                in("x1") pc,
                options(noreturn)
            );
        }
    }
    thinjit::system_v! {
        extern "C" fn maybe_raise_impl(fp: usize, should_raise: i64, ret_addr: usize) -> i64 {
            if should_raise == 0 {
                return 1;
            }
            // SAFETY: `MOD` points to the live module for the duration of this test.
            let module = unsafe { &*MOD.with(|m| m.get()) };
            let pad = module.landing_pad(ret_addr).expect("landing pad");
            // SAFETY: `pad` belongs to the live caller frame at `fp`.
            unsafe { resume_clobber_all(fp, pad) }
        }
    }
    thinjit::system_v! {
        #[unsafe(naked)]
        extern "C" fn maybe_raise(_fp: usize, _should_raise: i64) -> i64 {
            std::arch::naked_asm!(
                "mov x2, x30",
                "b {impl_fn}",
                impl_fn = sym maybe_raise_impl,
            );
        }
    }

    thinjit::system_v! {
        #[unsafe(naked)]
        extern "C" fn noop_internal() {
            std::arch::naked_asm!("ret");
        }
    }
    let mut m = Module::new();
    let hsig = Signature::new(&[I64, I64], &[I64]);
    let h = m.declare_extern(
        "maybe_raise",
        hsig.clone(),
        maybe_raise as *const () as *const u8,
    );
    let isig = Signature::new(&[], &[]).with_call_conv(CallConv::Internal);
    let h_int = m.declare_extern(
        "noop_internal",
        isig.clone(),
        noop_internal as *const () as *const u8,
    );
    let ptr = build_and_finalize(&mut m, Signature::new(&[I64, I64], &[I64]), |b, p| {
        let val = p[0];
        let which = p[1];
        let fp = b.ins().get_frame_pointer();
        let fref = b.import_function(h, hsig);
        let iref = b.import_function(h_int, isig);
        let ok1 = b.create_block();
        let _r1 = b.append_block_param(ok1, I64);
        let ok2 = b.create_block();
        let _r2 = b.append_block_param(ok2, I64);
        let pad1 = b.create_block();
        let pv1 = b.append_block_param(pad1, I64);
        let pad2 = b.create_block();
        let pv2 = b.append_block_param(pad2, I64);

        // First `try_call`: pad 0 moves spilled `val` into spilled `pv1`
        // (via a spare reg `r`), setting `kept_at[r] = disp[pv1]`.
        let raise1 = b.ins().icmp_imm(IntCC::Eq, which, 0);
        let raise1_i64 = b.ins().uextend(I64, raise1);
        b.ins()
            .try_call(fref, &[fp, raise1_i64], ok1, &[], pad1, &[val]);

        // Lay out `pad1` BEFORE `ok1` so `pv1`'s interval ends before `val2`
        // starts, causing `layout_frame` to reuse `disp[pv1]` for `val2`!
        b.switch_to_block(pad1);
        let _ = b.ins().call(iref, &[]);
        b.ins().return_(&[pv1]);

        b.switch_to_block(ok1);
        let val2 = b.ins().iadd_imm(val, 100);
        // Second `try_call`: raises when `which == 1`; `val2` shares `disp[pv1]`
        // and pad 1 hits stale `kept_regs` from pad 0!
        let raise2 = b.ins().icmp_imm(IntCC::Eq, which, 1);
        let raise2_i64 = b.ins().uextend(I64, raise2);
        b.ins()
            .try_call(fref, &[fp, raise2_i64], ok2, &[], pad2, &[val2]);

        b.switch_to_block(ok2);
        let zero = b.ins().iconst(I64, 0);
        b.ins().return_(&[zero]);

        b.switch_to_block(pad2);
        b.ins().return_(&[pv2]);
    });
    MOD.with(|c| c.set(&m as *const Module));
    // SAFETY: finalized function with signature `extern "C" fn(i64, i64) -> i64`.
    let f: thinjit::system_v!(extern "C" fn(i64, i64) -> i64) = unsafe { std::mem::transmute(ptr) };
    let got = f(42, 1);
    MOD.with(|c| c.set(std::ptr::null()));
    assert_eq!((42i64, 1i64, got), (42i64, 1i64, 142));
}

/// `BrTable` (`aarch64/mod.rs:4421, 4465-4473, 4510-4517`) clears `kept_regs`
/// once before the table instead of before each target stub and `def_stub`.
/// Stub 0 populates `kept_regs` with a spare register for a spilled value; stub
/// 1 / `def_stub` then skips reloading it and reads garbage from that register.
#[cfg(target_arch = "aarch64")]
#[test]
fn aarch64_br_table_stubs_do_not_share_kept_regs() {
    // Internal helper that clobbers every non-FP/SP/LR GPR to `0xdead` so
    // spare registers hold garbage when `br_table` enters stub 1 / `def_stub`.
    thinjit::system_v! {
        #[unsafe(naked)]
        extern "C" fn clobber_all_gprs() {
            std::arch::naked_asm!(
                "mov x9, #0xdead",
                "mov x10, #0xdead",
                "mov x11, #0xdead",
                "mov x12, #0xdead",
                "mov x13, #0xdead",
                "mov x14, #0xdead",
                "mov x15, #0xdead",
                "mov x19, #0xdead",
                "mov x20, #0xdead",
                "mov x21, #0xdead",
                "mov x22, #0xdead",
                "mov x23, #0xdead",
                "mov x24, #0xdead",
                "mov x25, #0xdead",
                "mov x26, #0xdead",
                "mov x27, #0xdead",
                "mov x28, #0xdead",
                "ret",
            );
        }
    }
    let mut m = Module::new();
    let internal_sig = Signature::new(&[], &[]).with_call_conv(CallConv::Internal);
    let h_int = m.declare_extern(
        "clobber_all_gprs",
        internal_sig.clone(),
        clobber_all_gprs as *const () as *const u8,
    );

    // Test both `len <= 4` (2 targets) and `len > 4` (5 targets).
    for num_targets in [2usize, 5usize] {
        let id = m.declare_function(
            &format!("bt_{num_targets}"),
            Signature::new(&[I64, I64], &[I64]),
        );
        let mut func = Function::new(
            &format!("bt_{num_targets}"),
            Signature::new(&[I64, I64], &[I64]),
        );
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        let head = b.create_block();
        let hp = b.append_block_param(head, I64);
        let join = b.create_block();
        let jp = b.append_block_param(join, I64);

        b.switch_to_block(entry);
        let [idx, val] = *b.block_params(entry) else {
            unreachable!()
        };
        let next_val = b.ins().iadd_imm(val, 1);
        b.ins().jump(head, &[val]);

        b.switch_to_block(head);
        // Internal call forces `hp`, `idx`, `next_val` to spill while leaving
        // spare GPRs, and clobbers all spare GPRs to `0xdead`.
        let fref = b.import_function(h_int, internal_sig.clone());
        let _ = b.ins().call(fref, &[]);

        // Target 0 loops back to `head(next_val)` -> stub 0 writes `disp[hp]`
        // via a spare reg `r`, setting `kept_at[r] = disp[hp]`.
        // Target 1..N and default jump to `join(hp)` -> their stubs read `hp`
        // via stale `kept_regs` (`r`, which holds `0xdead` from `clobber_all_gprs`)!
        let back_slice = [next_val];
        let exit_slice = [hp];
        let mut targets = Vec::with_capacity(num_targets);
        targets.push((head, &back_slice[..]));
        for _ in 1..num_targets {
            targets.push((join, &exit_slice[..]));
        }
        let jt = b.create_jump_table((join, &exit_slice), &targets);
        b.ins().br_table(idx, jt);

        b.switch_to_block(join);
        b.ins().return_(&[jp]);
        b.finalize();
        m.define_function(id, &func).unwrap();
        m.finalize().unwrap();
        // SAFETY: finalized function with signature `extern "C" fn(i64, i64) -> i64`.
        let f: thinjit::system_v!(extern "C" fn(i64, i64) -> i64) =
            unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
        // Dispatch to target 1 and default (both exit with `hp == 0x1234_5678`).
        for i in [1i64, num_targets as i64] {
            let got = f(i, 0x1234_5678);
            assert_eq!((num_targets, i, got), (num_targets, i, 0x1234_5678));
        }
    }
}

/// On AArch64, fusing `IsLinked` with an immediately following `Brif` marks
/// `brif` as `no_code` and emits branches directly without calling
/// `restore_pins`. If a preceding internal call left `pins_stale`, the branch
/// targets execute with the pinned parameter register (`X19`) still clobbered.
#[cfg(target_arch = "aarch64")]
#[test]
fn aarch64_is_linked_brif_restores_stale_pinned_param() {
    thinjit::system_v! {
        #[unsafe(naked)]
        extern "C" fn clobber_x19() {
            std::arch::naked_asm!("mov x19, #0xbad", "ret",);
        }
    }

    let mut m = Module::with_code_near(clobber_x19 as *const () as *const u8);
    let clobber_sig = Signature::new(&[], &[]).with_call_conv(CallConv::Internal);
    let clobber = m.declare_extern(
        "clobber_x19",
        clobber_sig.clone(),
        clobber_x19 as *const () as *const u8,
    );
    let link_sig = Signature::new(&[], &[I64]);
    let link = m.declare_link("link", link_sig.clone());

    let f_sig = Signature::new(&[I64], &[I64]);
    let id = m.declare_function("f", f_sig.clone());
    let mut func = Function::new("f", f_sig);
    let mut b = FunctionBuilder::new(&mut func);
    b.pin_param(0);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let pinned = b.block_params(entry)[0];
    let clobber_ref = b.import_function(clobber, clobber_sig);
    let link_ref = b.import_function(link, link_sig);

    let then_blk = b.create_block();
    let else_blk = b.create_block();
    // Internal call clobbers `x19` and marks `pins_stale[0] = true`.
    let _ = b.ins().call(clobber_ref, &[]);
    // Immediately test `is_linked` + `brif` (fused for near links).
    let linked = b.ins().is_linked(link_ref);
    b.ins().brif(linked, then_blk, &[], else_blk, &[]);

    b.switch_to_block(then_blk);
    b.ins().return_(&[pinned]);

    b.switch_to_block(else_blk);
    b.ins().return_(&[pinned]);
    b.finalize();

    m.define_function(id, &func).unwrap();
    m.finalize().unwrap();
    // SAFETY: finalized function with signature `extern "C" fn(i64) -> i64`.
    let f: thinjit::system_v!(extern "C" fn(i64) -> i64) =
        unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
    let got = f(42);
    assert_eq!((42i64, got), (42i64, 42));
}
