//! Unwinding through compiled code on x86-64 Windows, which goes by what the
//! module told it of each function's prologue.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::cell::RefCell;
use std::panic::{catch_unwind, resume_unwind};
use thinjit::{CallConv, FuncId, Function, FunctionBuilder, Module, Signature, Type::I64};

/// A `CONTEXT`, as 8-byte fields.
#[repr(C, align(16))]
struct Context([u64; 154]);

const RBX: usize = 0x90 / 8;
const RBP: usize = 0xa0 / 8;
const R12: usize = 0xd8 / 8;
const RIP: usize = 0xf8 / 8;
/// What `enter` has in `rbx`, `rbp` and `r12` to `r15` when it calls.
const KEPT: [u64; 6] = [0xb0b, 0xb1b, 0xc0c, 0xd0d, 0xe0e, 0xf0f];

#[link(name = "kernel32")]
unsafe extern "system" {
    fn RtlCaptureContext(context: *mut Context);
    fn RtlLookupFunctionEntry(pc: u64, base: *mut u64, history: *mut u8) -> *const u8;
    fn RtlVirtualUnwind(
        handler: u32,
        base: u64,
        pc: u64,
        function: *const u8,
        context: *mut Context,
        data: *mut *mut u8,
        frame: *mut u64,
        pointers: *mut u8,
    ) -> *const u8;
}

// Calls `code(x)` with `KEPT` in the registers System V has a callee keep.
std::arch::global_asm!(
    ".globl thinjit_test_enter",
    ".globl thinjit_test_entered",
    "thinjit_test_enter:",
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "sub rsp, 8",
    "mov rbx, 0xb0b",
    "mov rbp, 0xb1b",
    "mov r12, 0xc0c",
    "mov r13, 0xd0d",
    "mov r14, 0xe0e",
    "mov r15, 0xf0f",
    "mov rax, rdi",
    "mov rdi, rsi",
    "call rax",
    "thinjit_test_entered:",
    "add rsp, 8",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret",
);

unsafe extern "sysv64" {
    fn thinjit_test_enter(code: *const u8, x: i64) -> i64;
    fn thinjit_test_entered();
}

thread_local! {
    /// The registers `walk` found at `enter`'s call, if it got there.
    static FOUND: RefCell<Option<[u64; 6]>> = const { RefCell::new(None) };
}

/// Unwinds frame by frame from here to `enter`, as an exception would.
extern "sysv64" fn walk(x: i64) -> i64 {
    let mut c = Context([0; 154]);
    // SAFETY: a `CONTEXT` has this size and alignment. Each frame up to
    // `enter` is live and has unwind information, or the walk stops.
    unsafe {
        RtlCaptureContext(&mut c);
        for _ in 0..40 {
            if c.0[RIP] == thinjit_test_entered as *const () as u64 {
                let r12 = [0, 1, 2, 3].map(|k| c.0[R12 + k]);
                let found = [c.0[RBX], c.0[RBP], r12[0], r12[1], r12[2], r12[3]];
                FOUND.with(|f| *f.borrow_mut() = Some(found));
                break;
            }
            let mut base = 0;
            let at = RtlLookupFunctionEntry(c.0[RIP], &mut base, std::ptr::null_mut());
            if at.is_null() {
                break;
            }
            let (mut data, mut frame) = (std::ptr::null_mut(), [0; 2]);
            let pc = c.0[RIP];
            let none = std::ptr::null_mut();
            RtlVirtualUnwind(0, base, pc, at, &mut c, &mut data, &mut frame[0], none);
        }
    }
    x + 1
}

extern "sysv64-unwind" fn panics(x: i64) -> i64 {
    resume_unwind(Box::new(x))
}

/// In `m`: `outer(x)`, which calls `inner(x)`, of convention `conv`, which calls
/// `callee(x)`. Both have `bytes` more in their frames and keep a value in a
/// register over the call.
fn nested(m: &mut Module, conv: CallConv, bytes: u32, callee: *const u8) -> FuncId {
    let sig = Signature::new(&[I64], &[I64]);
    let last = m.declare_extern("callee", sig.clone(), callee);
    let inner = m.declare_function("inner", sig.clone().with_call_conv(conv));
    let outer = m.declare_function("outer", sig.clone());
    let calls = [
        (inner, conv, last, CallConv::SystemV),
        (outer, CallConv::SystemV, inner, conv),
    ];
    for (id, own, callee, to) in calls {
        let mut f = Function::new("f", sig.clone().with_call_conv(own));
        let mut b = FunctionBuilder::new(&mut f);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let x = b.block_params(entry)[0];
        if bytes > 0 {
            let slot = b.create_stack_slot(bytes);
            let at = b.ins().stack_addr(slot, 0);
            b.ins().store(x, at, 0);
        }
        let y = b.ins().imul_imm(x, 10);
        let callee = b.import_function(callee, sig.clone().with_call_conv(to));
        let c = b.ins().call(callee, &[x]);
        let r = b.inst_results(c)[0];
        let r = b.ins().iadd(r, y);
        b.ins().return_(&[r]);
        b.finalize();
        m.define_function(id, &f).unwrap();
    }
    m.finalize().unwrap();
    outer
}

const CONVS: [CallConv; 2] = [CallConv::SystemV, CallConv::Internal];
/// With these, every form that the size of a frame and the places of the saved
/// registers can have.
const BYTES: [u32; 6] = [0, 64, 400, 5000, 100_000, 600_000];

fn modules() -> [Module; 2] {
    [Module::new(), Module::with_code_near(walk as *const u8)]
}

#[test]
fn a_walk_finds_what_the_caller_kept() {
    for conv in CONVS {
        for bytes in BYTES {
            for (near, mut m) in modules().into_iter().enumerate() {
                let id = nested(&mut m, conv, bytes, walk as *const u8);
                let code = m.get_function(id).unwrap();
                FOUND.with(|f| *f.borrow_mut() = None);
                // SAFETY: `code` is a `fn(i64) -> i64` of System V.
                let got = unsafe { thinjit_test_enter(code, 5) };
                let found = FOUND.with(|f| *f.borrow());
                assert_eq!(
                    (conv, bytes, near, got, found),
                    (conv, bytes, near, 106, Some(KEPT))
                );
            }
        }
    }
}

#[test]
fn a_panic_passes_through_compiled_code() {
    for conv in CONVS {
        for bytes in BYTES {
            for (near, mut m) in modules().into_iter().enumerate() {
                let id = nested(&mut m, conv, bytes, panics as *const u8);
                // SAFETY: as above; a function it calls may unwind.
                let f: extern "sysv64-unwind" fn(i64) -> i64 =
                    unsafe { std::mem::transmute(m.get_function(id).unwrap()) };
                let caught = catch_unwind(|| f(7)).map_err(|e| *e.downcast::<i64>().unwrap());
                assert_eq!((conv, bytes, near, caught), (conv, bytes, near, Err(7)));
            }
        }
    }
}

/// Code of several `finalize`s is known while its module is there, and not
/// after: other code may come to be at its address.
#[test]
fn known_as_long_as_the_module() {
    let known = |pc: *const u8| {
        let mut base = 0;
        // SAFETY: it only looks the address up.
        unsafe { !RtlLookupFunctionEntry(pc as u64, &mut base, std::ptr::null_mut()).is_null() }
    };
    for mut m in modules() {
        let ids = [0; 3].map(|_| nested(&mut m, CallConv::Internal, 0, walk as *const u8));
        let code = ids.map(|id| m.get_function(id).unwrap());
        assert_eq!(code.map(known), [true; 3]);
        drop(m);
        assert_eq!(code.map(known), [false; 3]);
    }
}
