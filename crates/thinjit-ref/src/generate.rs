//! Random valid functions `(i64, i64) -> i64`, for differential tests and
//! benchmarks.
//!
//! Blocks branch to later blocks, and some back to an earlier one, making a
//! loop; each such branch is taken at most twice per call (a counter of its own
//! says), so every function terminates. A block uses its own values, its
//! parameters, and the entry block's values (the entry dominates every block);
//! other values reach it as block arguments.
//!
//! The functions avoid what the two compilers may legitimately do differently:
//! division traps (divisors are made non-zero and positive), out-of-range
//! float-to-int conversions (only halves of `i32`s are converted back), and NaN
//! bit patterns (NaNs are replaced by one constant before their bits are read).
//! Everything else must give identical results.

use std::cell::Cell;
use thinjit::ir::BinaryOp;
use thinjit::{
    CallConv, FloatCC, FuncId, Function, FunctionBuilder, IntCC, Module, Signature, StackSlot,
    Type, Value, Variable,
};

use crate::Reference;

/// A small, fast, deterministic random number generator (xorshift64*).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// A number in `0..n`.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    pub fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len())]
    }

    /// An interesting 64-bit integer: small, a power of two near a boundary, a
    /// mask (all bits but one, or the high bits), or anything.
    pub fn int(&mut self) -> i64 {
        match self.below(5) {
            0 => self.below(17) as i64 - 8,
            1 => (1i64 << self.below(64)).wrapping_add(self.below(3) as i64 - 1),
            2 if self.below(2) == 0 => !(1i64 << self.below(64)),
            2 => (1i64 << self.below(64)).wrapping_neg(),
            _ => self.next_u64() as i64,
        }
    }
}

/// The shape of the functions to make.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub blocks: usize,
    pub insts_per_block: usize,
}

/// The signature of every generated function.
pub fn signature() -> Signature {
    Signature::new(&[Type::I64, Type::I64], &[Type::I64])
}

/// The signature of the helper generated functions may call.
pub fn helper_signature() -> Signature {
    Signature::new(&[Type::I64, Type::I64], &[Type::I64])
}

/// The helper: something a compiler cannot see through.
/// The address calls reach it at (`clobbering_helper`), for indirect calls.
///
/// (With the internal and pinned conventions, and Windows', it is another function's.)
fn helper_address(conv: CallConv) -> i64 {
    let at = match conv {
        CallConv::Internal => thinjit_ref_internal_helper as *const u8,
        CallConv::Pinned => thinjit_ref_pinned_helper as *const u8,
        #[cfg(target_arch = "x86_64")]
        CallConv::Win64 => thinjit_ref_win64_helper as *const u8,
        _ => thinjit_ref_clobbering_helper as *const u8,
    };
    at as i64
}

/// What to add to the helper's address for `conv` to have the one Cranelift
/// calls.
pub(crate) fn to_reference_helper(conv: CallConv) -> i64 {
    helper_address(CallConv::SystemV) - helper_address(conv)
}

thinjit::system_v! {
    pub extern "C" fn helper(a: i64, b: i64) -> i64 {
        a.wrapping_mul(31) ^ b.rotate_left(7)
    }
}

/// The helper with the internal convention, which keeps no register.
pub fn helper_internal_signature() -> Signature {
    helper_signature().with_call_conv(CallConv::Internal)
}

/// The helper with the pinned convention, which keeps its arguments'.
pub fn helper_pinned_signature() -> Signature {
    helper_signature().with_call_conv(CallConv::Pinned)
}

// Generated functions call `helper` through `clobbering_helper`, which calls
// it and then overwrites every register the platform's convention lets a
// callee overwrite, so that values a compiler wrongly kept in them are lost.
// `helper_internal` is `internal_helper` for thinjit: that also overwrites
// the registers the convention keeps, as a callee with the internal
// convention may. `helper_pinned` is `pinned_helper`, which takes its
// arguments where `CallConv::Pinned` has them, gives those registers back, and
// overwrites the rest. Cranelift, which knows no such conventions, calls
// `clobbering_helper` for all. `enter_pinned` calls a function with the pinned
// convention from Rust, and stops the program if it does not give the two
// registers back. `raising_helper`, `raising_internal_helper` and
// `raising_pinned_helper` call the three, and if the result is a multiple of
// 4, unwind to the landing pad of the `try_call` that called them
// (`unwind_to_pad`) instead of returning. They are named through `sym` operands,
// which give them the leading underscore Mach-O names have on macOS.
#[cfg(target_arch = "aarch64")]
std::arch::global_asm!(
    ".globl {c}",
    "{c}:",
    "stp x29, x30, [sp, #-16]!",
    "mov x29, sp",
    "bl {h}",
    "mov x1, #0x0101",
    "mov x2, #0x0202",
    "mov x3, #0x0303",
    "mov x4, #0x0404",
    "mov x5, #0x0505",
    "mov x6, #0x0606",
    "mov x7, #0x0707",
    "mov x8, #0x0808",
    "mov x9, #0x0909",
    "mov x10, #0x1010",
    "mov x11, #0x1111",
    "mov x12, #0x1212",
    "mov x13, #0x1313",
    "mov x14, #0x1414",
    "mov x15, #0x1515",
    "mov x16, #0x1616",
    "mov x17, #0x1717",
    "fmov d0, x1",
    "fmov d1, x2",
    "fmov d2, x3",
    "fmov d3, x4",
    "fmov d4, x5",
    "fmov d5, x6",
    "fmov d6, x7",
    "fmov d7, x8",
    "fmov d16, x9",
    "fmov d17, x10",
    "fmov d18, x11",
    "fmov d19, x12",
    "fmov d20, x13",
    "fmov d21, x14",
    "fmov d22, x15",
    "fmov d23, x16",
    "fmov d24, x17",
    "fmov d25, x1",
    "fmov d26, x2",
    "fmov d27, x3",
    "fmov d28, x4",
    "fmov d29, x5",
    "fmov d30, x6",
    "fmov d31, x7",
    "ldp x29, x30, [sp], #16",
    "ret",
    ".globl {i}",
    "{i}:",
    "stp x29, x30, [sp, #-16]!",
    "mov x29, sp",
    "bl {c}",
    "mov x19, #0x1919",
    "mov x20, #0x2020",
    "mov x21, #0x2121",
    "mov x22, #0x2222",
    "mov x23, #0x2323",
    "mov x24, #0x2424",
    "mov x25, #0x2525",
    "mov x26, #0x2626",
    "mov x27, #0x2727",
    "mov x28, #0x2828",
    "fmov d8, x19",
    "fmov d9, x20",
    "fmov d10, x21",
    "fmov d11, x22",
    "fmov d12, x23",
    "fmov d13, x24",
    "fmov d14, x25",
    "fmov d15, x26",
    "ldp x29, x30, [sp], #16",
    // As a callee with the internal convention may return with its own.
    "mov x29, #0x2929",
    "ret",
    ".globl {p}",
    "{p}:",
    "stp x29, x30, [sp, #-32]!",
    "mov x29, sp",
    "stp x19, x20, [sp, #16]",
    "mov x0, x19",
    "mov x1, x20",
    "bl {i}",
    "ldp x19, x20, [sp, #16]",
    "ldp x29, x30, [sp], #32",
    "mov x29, #0x2929",
    "ret",
    ".globl {e}",
    "{e}:",
    "stp x29, x30, [sp, #-176]!",
    "mov x29, sp",
    "stp x19, x20, [sp, #16]",
    "stp x21, x22, [sp, #32]",
    "stp x23, x24, [sp, #48]",
    "stp x25, x26, [sp, #64]",
    "stp x27, x28, [sp, #80]",
    "stp d8, d9, [sp, #96]",
    "stp d10, d11, [sp, #112]",
    "stp d12, d13, [sp, #128]",
    "stp d14, d15, [sp, #144]",
    "stp x1, x2, [sp, #160]",
    "mov x19, x1",
    "mov x20, x2",
    "blr x0",
    "ldp x1, x2, [sp, #160]",
    "cmp x19, x1",
    "b.ne 2f",
    "cmp x20, x2",
    "b.ne 2f",
    "ldp x19, x20, [sp, #16]",
    "ldp x21, x22, [sp, #32]",
    "ldp x23, x24, [sp, #48]",
    "ldp x25, x26, [sp, #64]",
    "ldp x27, x28, [sp, #80]",
    "ldp d8, d9, [sp, #96]",
    "ldp d10, d11, [sp, #112]",
    "ldp d12, d13, [sp, #128]",
    "ldp d14, d15, [sp, #144]",
    "ldp x29, x30, [sp], #176",
    "ret",
    "2:",
    "brk #1",
    ".globl {rc}",
    "{rc}:",
    "stp x29, x30, [sp, #-16]!",
    "mov x29, sp",
    "bl {c}",
    "tst x0, #3",
    "b.eq 4f",
    "ldp x29, x30, [sp], #16",
    "ret",
    ".globl {ri}",
    "{ri}:",
    "stp x29, x30, [sp, #-16]!",
    "mov x29, sp",
    "bl {i}",
    "b 3f",
    ".globl {rp}",
    "{rp}:",
    "stp x29, x30, [sp, #-16]!",
    "mov x29, sp",
    "bl {p}",
    "3:",
    "tst x0, #3",
    "b.eq 4f",
    "ldp x29, x30, [sp], #16",
    "mov x29, #0x2929",
    "ret",
    "4:",
    "mov x0, sp",
    "bl {u}",
    "brk #1",
    h = sym helper,
    c = sym thinjit_ref_clobbering_helper,
    i = sym thinjit_ref_internal_helper,
    p = sym thinjit_ref_pinned_helper,
    e = sym thinjit_ref_enter_pinned,
    rc = sym thinjit_ref_raising_helper,
    ri = sym thinjit_ref_raising_internal_helper,
    rp = sym thinjit_ref_raising_pinned_helper,
    u = sym unwind_to_pad,
);
#[cfg(target_arch = "x86_64")]
std::arch::global_asm!(
    ".globl {c}",
    "{c}:",
    "push rbp",
    "mov rbp, rsp",
    "call {h}",
    "mov rcx, 0x0c0c",
    "mov rdx, 0x0d0d",
    "mov rsi, 0x0e0e",
    "mov rdi, 0x0f0f",
    "mov r8, 0x0808",
    "mov r9, 0x0909",
    "mov r10, 0x1010",
    "mov r11, 0x1111",
    "movq xmm0, rcx",
    "movq xmm1, rdx",
    "movq xmm2, rsi",
    "movq xmm3, rdi",
    "movq xmm4, r8",
    "movq xmm5, r9",
    "movq xmm6, r10",
    "movq xmm7, r11",
    "movq xmm8, rcx",
    "movq xmm9, rdx",
    "movq xmm10, rsi",
    "movq xmm11, rdi",
    "movq xmm12, r8",
    "movq xmm13, r9",
    "movq xmm14, r10",
    "movq xmm15, r11",
    "pop rbp",
    "ret",
    ".globl {i}",
    "{i}:",
    "push rbp",
    "mov rbp, rsp",
    "call {c}",
    "mov rbx, 0x1b1b",
    "mov r12, 0x1212",
    "mov r13, 0x1313",
    "mov r14, 0x1414",
    "mov r15, 0x1515",
    "pop rbp",
    // As a callee with the internal convention may return with its own.
    "mov rbp, 0x0b0b",
    "ret",
    ".globl {p}",
    "{p}:",
    "push rbp",
    "push rbx",
    "push r15",
    "mov rdi, rbx",
    "mov rsi, r15",
    "call {i}",
    "pop r15",
    "pop rbx",
    "add rsp, 8",
    "ret",
    ".globl {e}",
    "{e}:",
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "push rsi",
    "push rdx",
    "sub rsp, 8",
    "mov rbx, rsi",
    "mov r15, rdx",
    "call rdi",
    "add rsp, 8",
    "pop rdx",
    "pop rsi",
    "cmp rbx, rsi",
    "jne 2f",
    "cmp r15, rdx",
    "jne 2f",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret",
    "2:",
    "ud2",
    ".globl {rc}",
    "{rc}:",
    "sub rsp, 8",
    "call {c}",
    "jmp 3f",
    ".globl {ri}",
    "{ri}:",
    "sub rsp, 8",
    "call {i}",
    "jmp 3f",
    ".globl {rp}",
    "{rp}:",
    "sub rsp, 8",
    "call {p}",
    "3:",
    "test al, 3",
    "jz 4f",
    "add rsp, 8",
    "ret",
    "4:",
    "mov rdi, rsp",
    "call {u}",
    "ud2",
    h = sym helper,
    c = sym thinjit_ref_clobbering_helper,
    i = sym thinjit_ref_internal_helper,
    p = sym thinjit_ref_pinned_helper,
    e = sym thinjit_ref_enter_pinned,
    rc = sym thinjit_ref_raising_helper,
    ri = sym thinjit_ref_raising_internal_helper,
    rp = sym thinjit_ref_raising_pinned_helper,
    u = sym unwind_to_pad,
);

// The helper with Windows' convention: it writes the room its caller leaves it
// above the return address, and keeps `rdi` and `rsi` (but no `xmm` register,
// though Windows has it keep ten: thinjit counts on none).
#[cfg(target_arch = "x86_64")]
std::arch::global_asm!(
    ".globl {w}",
    "{w}:",
    "mov qword ptr [rsp + 8], -1",
    "mov qword ptr [rsp + 16], -2",
    "mov qword ptr [rsp + 24], -3",
    "mov qword ptr [rsp + 32], -4",
    "push rdi",
    "push rsi",
    "sub rsp, 8",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "call {c}",
    "add rsp, 8",
    "pop rsi",
    "pop rdi",
    "ret",
    w = sym thinjit_ref_win64_helper,
    c = sym thinjit_ref_clobbering_helper,
);

#[cfg(target_arch = "x86_64")]
unsafe extern "win64" {
    fn thinjit_ref_win64_helper(a: i64, b: i64) -> i64;
}

thinjit::system_v!(
    unsafe extern "C" {
        fn thinjit_ref_clobbering_helper(a: i64, b: i64) -> i64;
        fn thinjit_ref_internal_helper(a: i64, b: i64) -> i64;
        fn thinjit_ref_pinned_helper(a: i64, b: i64) -> i64;
        fn thinjit_ref_enter_pinned(code: *const u8, a: i64, b: i64) -> i64;
        fn thinjit_ref_raising_helper(a: i64, b: i64) -> i64;
        fn thinjit_ref_raising_internal_helper(a: i64, b: i64) -> i64;
        fn thinjit_ref_raising_pinned_helper(a: i64, b: i64) -> i64;
    }
);

thread_local! {
    /// The module whose code the raising helpers unwind to (`raise_in`).
    static RAISE_IN: Cell<*const Module> = const { Cell::new(std::ptr::null()) };
    /// How many times they have, on this thread.
    static RAISED: Cell<usize> = const { Cell::new(0) };
}

/// How many times the raising helpers have gone to a landing pad on this
/// thread.
pub fn pads_reached() -> usize {
    RAISED.with(|r| r.get())
}

/// Lets the raising helpers (`declare_raising_helpers`) unwind to a landing pad
/// in `module`'s code, which is what this thread runs until it is called
/// again. `None` before `module` goes away.
pub fn raise_in(module: Option<&Module>) {
    RAISE_IN.with(|m| m.set(module.map_or(std::ptr::null(), |m| m as *const Module)));
}

thinjit::system_v! {
    /// What a runtime's unwinder does, from a raising helper whose frame record is
    /// at `fp` (its return address 8 bytes above): goes on at the landing pad of
    /// the `try_call` that called it, in its caller's frame.
    extern "C" fn unwind_to_pad(fp: usize) -> ! {
        let module = RAISE_IN.with(|m| m.get());
        assert!(!module.is_null(), "raise_in was not called");
        RAISED.with(|r| r.set(r.get() + 1));
        // SAFETY: `raise_in` was given the module, which is still there.
        let module = unsafe { &*module };
        let at = fp + 8;
        // SAFETY: the helper's frame record, with its return address.
        let ret = unsafe { *(at as *const usize) };
        let frame = module.frame_at(ret).expect("called by compiled code");
        let pad = module.landing_pad(ret).expect("called by a try_call");
        // SAFETY: the pad belongs to the frame of the caller, which is live.
        unsafe { resume(at + frame.size as usize - frame.return_at as usize, pad) }
    }
}

/// Jumps to `pc` with the frame pointer set to `fp`; the pad sets the stack
/// pointer itself. The registers a callee keeps are clobbered, as frames
/// abandoned on the way might have left them, and so are `r10` and `r11`.
#[cfg(target_arch = "x86_64")]
unsafe fn resume(fp: usize, pc: usize) -> ! {
    // SAFETY: the caller's: `pc` is a landing pad of the live frame `fp`.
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
    // SAFETY: the caller's: `pc` is a landing pad of the live frame `fp`.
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
            "fmov d8, x19",
            "fmov d9, x20",
            "fmov d10, x21",
            "fmov d11, x22",
            "fmov d12, x23",
            "fmov d13, x24",
            "fmov d14, x25",
            "fmov d15, x26",
            "mov x29, x0",
            "mov sp, x0",
            "br x1",
            in("x0") fp,
            in("x1") pc,
            options(noreturn)
        )
    }
}

/// Calls `code` with `a` and `b`. Stops the program if `code` does not give
/// back the registers they are in.
///
/// # Safety
///
/// `code` is an entry of a finalized function with `signature()` in
/// `CallConv::Pinned`, and its module is still there.
pub unsafe fn enter_pinned(code: *const u8, a: i64, b: i64) -> i64 {
    // SAFETY: the caller's.
    unsafe { thinjit_ref_enter_pinned(code, a, b) }
}

/// The externs generated functions call, by name: `helper` and the same with
/// the internal and the pinned convention; then those that `try_call`s call.
const HELPERS: [&str; 6] = [
    "helper",
    "helper_internal",
    "helper_pinned",
    "raising",
    "raising_internal",
    "raising_pinned",
];

/// Declares the externs generated functions call in a thinjit module, first
/// in it: `helper` (whose id is returned, for `generate`) and right after it
/// the others of `HELPERS`. The ones `try_call`s call return as the others do.
pub fn declare_helpers(m: &mut Module) -> FuncId {
    declare_helpers_raising(m, false)
}

/// `declare_helpers`, with `try_call`s that land at their pads when the result
/// is a multiple of 4: `raise_in` must have been given the module. Use with
/// `declare_raising_reference_helpers`.
pub fn declare_raising_helpers(m: &mut Module) -> FuncId {
    declare_helpers_raising(m, true)
}

fn declare_helpers_raising(m: &mut Module, raising: bool) -> FuncId {
    let code: [thinjit::system_v!(unsafe extern "C" fn(i64, i64) -> i64); 6] = [
        thinjit_ref_clobbering_helper,
        thinjit_ref_internal_helper,
        thinjit_ref_pinned_helper,
        thinjit_ref_raising_helper,
        thinjit_ref_raising_internal_helper,
        thinjit_ref_raising_pinned_helper,
    ];
    let sigs = [
        helper_signature(),
        helper_internal_signature(),
        helper_pinned_signature(),
    ];
    let ids = (0..6).map(|n| {
        let at = if raising || n < 3 { n } else { n - 3 };
        m.declare_extern(HELPERS[n], sigs[n % 3].clone(), code[at] as *const u8)
    });
    ids.collect::<Vec<_>>()[0]
}

/// The externs for `Reference::new`: all are `clobbering_helper` there.
pub fn reference_externs() -> [(&'static str, *const u8); 6] {
    HELPERS.map(|n| (n, thinjit_ref_clobbering_helper as *const u8))
}

/// Declares the externs in a reference module, as `declare_helpers` does.
pub fn declare_reference_helpers(r: &mut Reference) {
    for n in HELPERS {
        r.declare_extern(n, &helper_signature());
    }
}

/// Declares the externs in a reference module, as `declare_raising_helpers`
/// does: a `try_call` of one of the last three goes to its pad when the result
/// is a multiple of 4.
pub fn declare_raising_reference_helpers(r: &mut Reference) {
    for (k, n) in HELPERS.into_iter().enumerate() {
        match k {
            0..3 => r.declare_extern(n, &helper_signature()),
            _ => r.declare_raising_extern(n, &helper_signature()),
        }
    }
}

const INTS: [Type; 4] = [Type::I8, Type::I16, Type::I32, Type::I64];
const BLOCK_PARAM_TYPES: [Type; 6] = [
    Type::I8,
    Type::I16,
    Type::I32,
    Type::I64,
    Type::I64,
    Type::F64,
];

/// Builds a random function of roughly `shape` into `func`. `helper` is the
/// helper's id in the module, if calls to it are wanted; the others
/// must come right after it (`declare_helpers`).
pub fn generate(
    rng: &mut Rng,
    name: &str,
    shape: Shape,
    helper: Option<FuncId>,
    func: &mut Function,
) {
    generate_in(rng, (name, CallConv::SystemV), shape, helper, func);
}

/// `generate`, with the calling convention `conv`.
pub fn generate_in(
    rng: &mut Rng,
    (name, conv): (&str, CallConv),
    shape: Shape,
    helper: Option<FuncId>,
    func: &mut Function,
) {
    let signature = || signature().with_call_conv(conv);
    func.clear(name, signature());
    let mut b = FunctionBuilder::new(func);
    let n = shape.blocks.max(1);
    let blocks: Vec<_> = (0..n).map(|_| b.create_block()).collect();
    // A quarter have a second entry (`add_entry`): the first entry block then
    // only jumps to the first of `blocks` with its parameters, and so does
    // the second, laid out before or after the rest. Only x86-64 has them.
    let second = cfg!(target_arch = "x86_64") && rng.below(4) == 0;
    let first = second.then(|| b.create_block());
    match first {
        Some(first) => {
            b.append_block_params_for_function_params(first);
            for &t in &signature().params {
                b.append_block_param(blocks[0], t);
            }
        }
        None => b.append_block_params_for_function_params(blocks[0]),
    }
    // Half keep a parameter in a register throughout (`pin_param`).
    // (`CallConv::Pinned` keeps both.)
    if conv != CallConv::Pinned && rng.below(2) == 0 {
        b.pin_param(rng.below(2));
    }
    let second = first.map(|first| {
        b.switch_to_block(first);
        let params = b.block_params(first).to_vec();
        b.ins().jump(blocks[0], &params);
        let second = b.create_entry_block(signature());
        let early = rng.below(2) == 0;
        if early {
            second_entry(&mut b, rng, second, blocks[0]);
        }
        (second, early)
    });
    for &blk in &blocks[1..] {
        for _ in 0..rng.below(4) {
            b.append_block_param(blk, rng.pick(&BLOCK_PARAM_TYPES));
        }
    }
    let others = helper.map(|id| {
        [
            (1, helper_internal_signature()),
            (2, helper_pinned_signature()),
        ]
        .map(|(n, sig)| b.import_function(FuncId::from_index(id.index() + n), sig))
    });
    let helper = helper.map(|id| b.import_function(id, helper_signature()));
    let slot = b.create_stack_slot(64);
    let mut vars = VAR_TYPES.map(|t| (b.declare_var(t), t)).to_vec();
    // In a third of the functions more doubles than there are registers for
    // variables.
    if rng.below(3) == 0 {
        vars.extend((0..6).map(|_| (b.declare_var(Type::F64), Type::F64)));
    }
    let mut g = Gen {
        rng: &mut *rng,
        slot,
        helper,
        others,
        vars,
        pool: Vec::new(),
        pin_read: false,
    };
    let mut entry_values = Vec::new();
    // Variables set at the end of a block and read in a later one, as front
    // ends pass values between blocks: the variable and the index of the
    // block that reads it.
    let mut temps = Vec::new();
    // Half the functions have dominators first in their layout.
    let detours = g.rng.below(2) == 0;
    for (i, &blk) in blocks.iter().enumerate() {
        // Sometimes a detour: a block only this one jumps to, which goes on
        // as this one would, laid out before it. It reads this block's values,
        // defined after it in the layout, so it does not put dominators first.
        let detour = (detours && i > 0 && i < n - 1 && g.rng.below(6) == 0).then(|| {
            let x = b.create_block();
            // Sometimes an unreachable block laid out before the detour,
            // jumping to it, to exercise dominance-order checks.
            if g.rng.below(4) == 0 {
                let dead = b.create_block();
                b.switch_to_block(dead);
                b.ins().jump(x, &[]);
            }
            b.switch_to_block(x);
            x
        });
        b.switch_to_block(blk);
        g.pool.clear();
        g.pool.extend_from_slice(&entry_values);
        g.pool.extend_from_slice(b.block_params(blk));
        // Read here; where another predecessor did not set it, it holds what
        // it held before (0 at first). Sometimes read again in a later block.
        let mut k = 0;
        while k < temps.len() {
            let (tv, at) = temps[k];
            if at != i {
                k += 1;
                continue;
            }
            let r = b.use_var(tv);
            g.push(r);
            if i + 2 < n && g.rng.below(3) == 0 {
                temps[k].1 = i + 1 + g.rng.below(n - i - 1);
                k += 1;
            } else {
                temps.swap_remove(k);
            }
        }
        if i == 0 {
            // Zero the stack slot, so every load reads something defined.
            let base = b.ins().stack_addr(slot, 0);
            let zero = b.ins().iconst(Type::I64, 0);
            for k in 0..8 {
                b.ins().store(zero, base, 8 * k);
            }
        }
        for _ in 0..shape.insts_per_block {
            g.inst(&mut b);
        }
        if i == 0 {
            entry_values = g.pool.clone();
        }
        if i == n - 1 {
            // Return every value the block can see, mixed so that each counts:
            // acc * 31 ^ v is one-to-one in acc, so no value's effect is lost.
            // Narrower integers are widened; floats count by their bits, with
            // NaNs made one. A quarter of the entry block's values are left
            // out, counting only through their other uses: so some values
            // made before a loop are last used inside it, and must live
            // around it.
            let seen = g.pool.clone();
            let mut acc = g.value(&mut b, Type::I64);
            for v in seen {
                if entry_values.contains(&v) && g.rng.below(4) == 0 {
                    continue;
                }
                let w = match b.value_type(v) {
                    Type::I64 => v,
                    Type::F64 => {
                        let nan = b.ins().fcmp(FloatCC::Unordered, v, v);
                        let canonical = b.ins().f64const(f64::NAN);
                        let x = b.ins().select(nan, canonical, v);
                        b.ins().bitcast(Type::I64, x)
                    }
                    _ => b.ins().uextend(Type::I64, v),
                };
                let r = b.ins().imul_imm(acc, 31);
                acc = b.ins().bxor(r, w);
            }
            b.ins().return_(&[acc]);
        } else {
            if let Some(x) = detour {
                // A variable set here and read first thing in the detour,
                // which is laid out after another block: what that block
                // stored must not reach the detour.
                let (var, t) = g.rng.pick(&g.vars);
                let v = g.value(&mut b, t);
                b.def_var(var, v);
                b.ins().jump(x, &[]);
                b.switch_to_block(x);
                let r = b.use_var(var);
                g.push(r);
                for _ in 0..1 + g.rng.below(4) {
                    g.inst(&mut b);
                }
            }
            if g.rng.below(3) == 0 {
                let t = g.rng.pick(&VAR_TYPES);
                let tv = b.declare_var(t);
                let v = g.value(&mut b, t);
                b.def_var(tv, v);
                temps.push((tv, i + 1));
            }
            let next = blocks[i + 1];
            let other = blocks[i + 1 + g.rng.below(n - i - 1)];
            let next_types: Vec<Type> = b
                .block_params(next)
                .iter()
                .map(|&p| b.value_type(p))
                .collect();
            if i > 0 && g.rng.below(6) == 0 {
                // A loop: back to an earlier block, not the entry (which nothing
                // branches to), with values of this one. Sometimes back to
                // this block, with its parameters rotated within each type:
                // the branch's moves then form cycles.
                let to_self = g.rng.below(3) == 0;
                let head = if to_self {
                    blk
                } else {
                    blocks[1 + g.rng.below(i)]
                };
                let counter = b.declare_var(Type::I64);
                let c = b.use_var(counter);
                let c = b.ins().iadd_imm(c, 1);
                b.def_var(counter, c);
                // Sometimes by a block of its own, whose jump goes back: it
                // writes the head's parameters where they may have ended, and
                // other values have their places.
                let via = (g.rng.below(2) == 0).then(|| b.create_block());
                if let Some(via) = via {
                    // Sometimes the branch of a jump table that is taken past
                    // its table: a target laid out next, with no arguments,
                    // reads what the default's moves would have written.
                    if g.rng.below(3) == 0 {
                        let head = if g.rng.below(2) == 0 { blk } else { head };
                        // Often after a call that keeps no register, so that
                        // the moves are from places in the frame to others.
                        if let Some([internal, _]) = g.others
                            && g.rng.below(3) > 0
                        {
                            let (x, y) = g.call_args(&mut b);
                            b.ins().call(internal, &[x, y]);
                        }
                        let limit = 1 + g.rng.below(3) as i64;
                        let more = b.ins().icmp_imm(IntCC::Ult, c, limit);
                        let past = b.ins().iconst(Type::I32, 1000);
                        let count = g.rng.pick(&[1, 6]);
                        let k = g.rng.below(count) as i64;
                        let within = b.ins().iconst(Type::I32, k);
                        let index = b.ins().select(more, past, within);
                        let back_args = if head == blk && g.rng.below(2) == 0 {
                            g.rotated(&mut b, blk)
                        } else {
                            g.args(&mut b, head)
                        };
                        // One edge to `via`, the others to a block of their own.
                        let elsewhere = b.create_block();
                        let to: Vec<(thinjit::Block, &[Value])> = (0..count)
                            .map(|n| match n as i64 == k {
                                true => (via, &[][..]),
                                false => (elsewhere, &[][..]),
                            })
                            .collect();
                        let jt = b.create_jump_table((head, &back_args), &to);
                        b.ins().br_table(index, jt);
                        b.switch_to_block(via);
                        // (First what the moves would have written, before
                        // the registers are used for others.)
                        let written = b.block_params(blk).to_vec();
                        g.read_all(&mut b, &written);
                        let args = g.args(&mut b, next);
                        b.ins().jump(next, &args);
                        b.switch_to_block(elsewhere);
                        b.ins().trap();
                        continue;
                    }
                    let next_args = g.args(&mut b, next);
                    let limit = 1 + g.rng.below(3) as i64;
                    let more = b.ins().icmp_imm(IntCC::Ult, c, limit);
                    b.ins().brif(more, via, &[], next, &next_args);
                    b.switch_to_block(via);
                    for _ in 0..g.rng.below(4) {
                        g.inst(&mut b);
                    }
                    let back_args = g.args(&mut b, head);
                    // Sometimes a `try_call` goes back, with its result as the
                    // head's first parameter; its pad may be the head too.
                    let first = b.block_params(head).first().copied();
                    if g.rng.below(2) == 0
                        && first.is_some_and(|p| b.value_type(p) == Type::I64)
                        && let Some(h) = g.helper
                    {
                        let (x, y) = g.call_args(&mut b);
                        let h = g.one_of(h);
                        let h = g.raising(&mut b, h);
                        let pad = if g.rng.below(3) == 0 { head } else { next };
                        let pad_args = g.args(&mut b, pad);
                        let rest = &back_args[1..];
                        b.ins().try_call(h, &[x, y], head, rest, pad, &pad_args);
                    } else {
                        b.ins().jump(head, &back_args);
                    }
                    if g.rng.below(3) == 0 {
                        b.set_cold_block(via);
                    }
                    continue;
                }
                let back_args = if to_self {
                    g.rotated(&mut b, blk)
                } else {
                    g.args(&mut b, head)
                };
                let next_args = g.args(&mut b, next);
                let limit = 1 + g.rng.below(3) as i64;
                let more = b.ins().icmp_imm(IntCC::Ult, c, limit);
                let mut pending = Vec::new();
                let to_head = g.hops(&mut b, head, &back_args, &mut pending);
                b.ins().brif(more, to_head, &back_args, next, &next_args);
                fill_hops(&mut b, &pending);
                continue;
            }
            let choice = g.rng.below(8);
            if choice == 0 {
                // A jump table over later blocks.
                let t = g.rng.pick(&INTS);
                let index = g.value(&mut b, t);
                let mut targets = Vec::new();
                let most = g.rng.pick(&[6, 6, 20]);
                for _ in 0..g.rng.below(most) {
                    let blk = blocks[i + 1 + g.rng.below(n - i - 1)];
                    let args = g.args(&mut b, blk);
                    targets.push((blk, args));
                }
                let default_args = g.args(&mut b, other);
                let refs: Vec<(thinjit::Block, &[Value])> =
                    targets.iter().map(|(blk, a)| (*blk, &a[..])).collect();
                let jt = b.create_jump_table((other, &default_args), &refs);
                b.ins().br_table(index, jt);
                continue;
            }
            if choice == 1
                && let Some(h) = g.helper
                && next_types.first() == Some(&Type::I64)
            {
                // A try_call of the helper; its result goes to next's first
                // parameter. Nothing raises, so the pad is never reached.
                let (x, y) = g.call_args(&mut b);
                let mut rest: Vec<Value> = next_types[1..]
                    .iter()
                    .map(|&t| g.value(&mut b, t))
                    .collect();
                // Sometimes an argument of the call that `next` gets too,
                // so it is read after the call.
                if g.rng.below(3) == 0
                    && let Some(k) = next_types[1..].iter().position(|&t| t == Type::I64)
                {
                    rest[k] = x;
                    // Or a pinned parameter, maybe for the last time.
                    if let Some(pin) = b.func.pinned_values()[0]
                        && !g.pin_read
                        && g.rng.below(2) == 0
                    {
                        rest[k] = pin;
                        entry_values.retain(|&v| v != pin);
                        g.pool.retain(|&v| v != pin);
                        g.pin_read = true;
                    }
                }
                // Sometimes the pad is a block of its own, laid out right after
                // the call, which reads what registers held before it.
                let own_pad = (g.rng.below(2) == 0).then(|| b.create_block());
                let pad_args = match own_pad {
                    Some(_) => Vec::new(),
                    None => g.args(&mut b, other),
                };
                let pad = own_pad.unwrap_or(other);
                if own_pad.is_some() && g.rng.below(2) == 0 {
                    g.read_words(&mut b);
                }
                let indirect = g.rng.below(2) == 0;
                let callee = indirect.then(|| {
                    let sig = g.helper_sig(&mut b);
                    (sig, g.callee(&mut b, sig))
                });
                // Sometimes an argument for `next` made right before the call,
                // which must not take it from `rax`.
                if g.rng.below(2) == 0
                    && let Some(last) = rest.last_mut()
                {
                    *last = g.fresh(&mut b, *last);
                }
                let h = g.one_of(h);
                let h = g.raising(&mut b, h);
                match callee {
                    None => b.ins().try_call(h, &[x, y], next, &rest, pad, &pad_args),
                    Some((sig, callee)) => {
                        b.ins()
                            .try_call_indirect(sig, callee, &[x, y], next, &rest, pad, &pad_args)
                    }
                };
                if let Some(pad) = own_pad {
                    b.switch_to_block(pad);
                    g.read_all(&mut b, &[]);
                    let args = g.args(&mut b, other);
                    b.ins().jump(other, &args);
                }
                continue;
            }
            let next_args = g.args(&mut b, next);
            let mut pending = Vec::new();
            if other == next || g.rng.below(4) == 0 {
                let to = g.hops(&mut b, next, &next_args, &mut pending);
                b.ins().jump(to, &next_args);
            } else {
                let other_args = g.args(&mut b, other);
                if g.rng.below(8) == 0 {
                    g.branch_twice(&mut b, (next, &next_args), (other, &other_args));
                    continue;
                }
                // A byte poll or a comparison separated from its branch
                // by a fall-through jump, as in the host's guard sequences.
                let cond = match g.rng.below(12) {
                    0 => {
                        let (base, off) = g.address(&mut b, 1);
                        b.ins().uload8(Type::I64, base, off)
                    }
                    1 => {
                        let x = g.value(&mut b, Type::I64);
                        let c = b.ins().icmp_imm(IntCC::Slt, x, 0);
                        let test = b.create_block();
                        b.ins().jump(test, &[]);
                        b.switch_to_block(test);
                        c
                    }
                    _ => g.condition(&mut b),
                };
                let to_next = g.hops(&mut b, next, &next_args, &mut pending);
                let to_other = g.hops(&mut b, other, &other_args, &mut pending);
                if g.rng.below(2) == 0 {
                    b.ins()
                        .brif(cond, to_next, &next_args, to_other, &other_args);
                } else {
                    b.ins()
                        .brif(cond, to_other, &other_args, to_next, &next_args);
                }
            }
            fill_hops(&mut b, &pending);
        }
    }
    if let Some((second, false)) = second {
        // Sometimes through a block laid out before it, which sets the
        // variable that the entry has put a parameter in, then reads the
        // parameter.
        match b.block_params(second).first().copied() {
            Some(p) if g.rng.below(2) == 0 => {
                let var = (g.vars.iter().find(|v| v.1 == Type::I64)).expect("one of them");
                let var = var.0;
                let between = b.create_block();
                b.switch_to_block(between);
                let c = b.ins().iconst(Type::I64, g.rng.int());
                b.def_var(var, c);
                let x = b.use_var(var);
                let x = b.ins().iadd(x, p);
                b.ins().jump(blocks[0], &[x, p]);
                b.switch_to_block(second);
                b.def_var(var, p);
                b.ins().jump(between, &[]);
            }
            _ => second_entry(&mut b, g.rng, second, blocks[0]),
        }
    }
    // A quarter of the blocks cold: their code laid out last; the second
    // entry too.
    let second = second.map(|(second, _)| second);
    for &blk in blocks[1..].iter().chain(&second) {
        if g.rng.below(4) == 0 {
            b.set_cold_block(blk);
        }
    }
    b.finalize();
}

/// Fills `second`, an entry (`add_entry`) of the function's signature: it
/// jumps to `to`, which takes the same parameters, with its own, each
/// sometimes changed by a constant, and the pinned parameter's value.
fn second_entry(
    b: &mut FunctionBuilder,
    rng: &mut Rng,
    second: thinjit::Block,
    to: thinjit::Block,
) {
    b.switch_to_block(second);
    let mut own = b.block_params(second).to_vec().into_iter();
    let mut args = Vec::new();
    for n in 0..signature().params.len() {
        let v = match b.func.pinned_params().iter().position(|&k| k == n) {
            Some(k) => b.func.pinned_values()[k].expect("a pinned parameter"),
            None => own.next().expect("a parameter for each but the pinned one"),
        };
        let v = match rng.below(3) {
            0 => b.ins().iadd_imm(v, rng.int() >> 8),
            _ => v,
        };
        args.push(v);
    }
    b.ins().jump(to, &args);
}

/// Fills the blocks of `Gen::hops`: each jumps on to the next.
fn fill_hops(b: &mut FunctionBuilder, pending: &[(thinjit::Block, thinjit::Block)]) {
    for &(h, to) in pending.iter().rev() {
        b.switch_to_block(h);
        b.ins().jump(to, &[]);
    }
}

const VAR_TYPES: [Type; 5] = [Type::I8, Type::I16, Type::I32, Type::I64, Type::F64];

struct Gen<'r> {
    rng: &'r mut Rng,
    slot: StackSlot,
    helper: Option<thinjit::FuncRef>,
    /// The helper with the internal convention, which keeps no register.
    /// The helper with the internal convention, and with the pinned one.
    others: Option<[thinjit::FuncRef; 2]>,
    /// Variables, set and read in any block: they start at zero, so every read
    /// is defined.
    vars: Vec<(Variable, Type)>,
    /// The values the current block may use.
    pool: Vec<Value>,
    /// Whether the pinned parameter was passed on for the last time: nothing
    /// made from then on reads it.
    pin_read: bool,
}

impl Gen<'_> {
    /// A value of type `ty` from the pool, or a new constant.
    fn value(&mut self, b: &mut FunctionBuilder, ty: Type) -> Value {
        let candidates: Vec<Value> = self
            .pool
            .iter()
            .copied()
            .filter(|&v| b.value_type(v) == ty)
            .collect();
        if !candidates.is_empty() && self.rng.below(8) != 0 {
            return self.rng.pick(&candidates);
        }
        let v = if ty == Type::F64 {
            let x = self.rng.int() as f64 / (1 + self.rng.below(1000)) as f64;
            b.ins().f64const(x)
        } else {
            b.ins().iconst(ty, self.rng.int())
        };
        self.pool.push(v);
        v
    }

    /// Reads `first`, then every value of the pool, into one that is added
    /// to it.
    fn read_all(&mut self, b: &mut FunctionBuilder, first: &[Value]) {
        let mut acc = b.ins().iconst(Type::I64, 1);
        for v in [first, &self.pool].concat() {
            let w = match b.value_type(v) {
                Type::I64 => v,
                // (Its bits, but for a NaN's.)
                Type::F64 => {
                    let nan = b.ins().fcmp(FloatCC::Unordered, v, v);
                    let bits = b.ins().bitcast(Type::I64, v);
                    let one = b.ins().iconst(Type::I64, 1);
                    b.ins().select(nan, one, bits)
                }
                _ => b.ins().uextend(Type::I64, v),
            };
            acc = b.ins().imul_imm(acc, 31);
            acc = b.ins().bxor(acc, w);
        }
        self.push(acc);
    }

    /// Reads all of the slot, as more values than there are registers.
    fn read_words(&mut self, b: &mut FunctionBuilder) {
        for k in 0..8 {
            let v = b.ins().stack_load(Type::I64, self.slot, 8 * k);
            self.push(v);
        }
    }

    /// Arguments for `block`. Some are made here, as a loop's counter is for
    /// its next round, so that others, made after them, may still read what
    /// they were made from.
    fn args(&mut self, b: &mut FunctionBuilder, block: thinjit::Block) -> Vec<Value> {
        let types: Vec<Type> = b
            .block_params(block)
            .iter()
            .map(|&p| b.value_type(p))
            .collect();
        let own = (b.current_block()).map_or(Vec::new(), |x| b.block_params(x).to_vec());
        let args = (types.into_iter())
            .map(|t| {
                let mut v = self.value(b, t);
                // Sometimes from one of `block`'s own parameters, if it is
                // this block or the one before.
                let seen: Vec<Value> = (b.block_params(block).iter().copied())
                    .filter(|p| b.value_type(*p) == t)
                    .filter(|p| own.contains(p) || self.pool.contains(p))
                    .collect();
                if !seen.is_empty() && self.rng.below(2) == 0 {
                    v = self.rng.pick(&seen);
                }
                match (self.rng.below(6), t) {
                    (0 | 1, Type::F64) => {
                        let one = b.ins().f64const(1.0);
                        b.ins().fadd(v, one)
                    }
                    (0 | 1, _) => b.ins().iadd_imm(v, 1),
                    // As an operand that may not give up its register.
                    (2, Type::F64) => {
                        let x = self.value(b, t);
                        b.ins().fsub(x, v)
                    }
                    (2, _) => {
                        let x = self.value(b, t);
                        match self.rng.below(3) {
                            0 => b.ins().isub(x, v),
                            1 => b.ins().ishl(x, v),
                            _ => {
                                let c = self.condition(b);
                                b.ins().select(c, x, v)
                            }
                        }
                    }
                    // A variable, which may have a register of its own.
                    (3, _) if self.rng.below(2) == 0 => match self.vars.iter().find(|x| x.1 == t) {
                        Some(x) => b.use_var(x.0),
                        None => v,
                    },
                    _ => v,
                }
            })
            .collect();
        // Sometimes they live past a call.
        if let Some(h) = self.helper
            && self.rng.below(8) == 0
        {
            let (x, y) = self.call_args(b);
            let h = self.one_of(h);
            let c = b.ins().call(h, &[x, y]);
            let r = b.inst_results(c)[0];
            self.push(r);
        }
        args
    }

    /// Arguments for `block`, from inside it: each parameter gets the next
    /// one of its type, so the moves form cycles; a parameter alone of its
    /// type gets any value.
    fn rotated(&mut self, b: &mut FunctionBuilder, block: thinjit::Block) -> Vec<Value> {
        let params = b.block_params(block).to_vec();
        let n = params.len();
        (0..n)
            .map(|k| {
                let ty = b.value_type(params[k]);
                (1..n)
                    .map(|d| params[(k + d) % n])
                    .find(|&p| b.value_type(p) == ty)
                    .unwrap_or_else(|| self.value(b, ty))
            })
            .collect()
    }

    /// Where a branch to `target` with `args` goes: sometimes, with no
    /// arguments, the first of a chain of 1 to 6 blocks that only jump on
    /// (to `pending`, filled by `fill_hops` after the branch), which the
    /// code generator threads and leaves out; the chain may be longer than
    /// it follows.
    fn hops(
        &mut self,
        b: &mut FunctionBuilder,
        target: thinjit::Block,
        args: &[Value],
        pending: &mut Vec<(thinjit::Block, thinjit::Block)>,
    ) -> thinjit::Block {
        if !args.is_empty() || self.rng.below(6) != 0 {
            return target;
        }
        let mut to = target;
        for _ in 0..1 + self.rng.below(6) {
            let h = b.create_block();
            pending.push((h, to));
            to = h;
        }
        to
    }

    /// A condition for a `brif` or `select` built right after: a value from
    /// the pool, or a comparison made for it and used nowhere else, which the
    /// code generator may fuse with its user.
    /// Sometimes it is the overflow flag of arithmetic, or a fresh bool
    /// compared with 0, as front ends test their checks.
    fn condition(&mut self, b: &mut FunctionBuilder) -> Value {
        if self.rng.below(2) == 0 {
            let t = self.rng.pick(&INTS);
            let x = self.value(b, t);
            // One bit of it, or a few, or its sign, in a value of its own.
            return match self.rng.below(8) {
                6 => {
                    let y = self.value(b, t);
                    b.ins().band(x, y)
                }
                // The bit first or last, perhaps used again later, the result
                // perhaps compared with 0.
                7 => {
                    let bit = self.rng.pick(&[0, 20, 30, 31, 32, 33, 47, 62, 63]);
                    let mut x = self.value(b, Type::I64);
                    let m = 1i64 << bit;
                    let m = if self.rng.below(4) == 0 { !m } else { m };
                    let m = b.ins().iconst(Type::I64, m);
                    // Of a word just loaded, at times.
                    if self.rng.below(3) == 0 {
                        let (at, off) = self.address(b, 8);
                        x = b.ins().load(Type::I64, at, off);
                    }
                    if self.rng.below(3) == 0 {
                        self.push(m);
                    }
                    let c = if self.rng.below(2) == 0 {
                        b.ins().band(x, m)
                    } else {
                        b.ins().band(m, x)
                    };
                    match self.rng.below(4) {
                        0 => b.ins().icmp_imm(IntCC::Eq, c, 0),
                        1 => b.ins().icmp_imm(IntCC::Ne, c, 0),
                        _ => c,
                    }
                }
                0 => {
                    let bit = self.rng.below(t.bits() as usize);
                    let mask = (1u64 << bit) as i64;
                    b.ins()
                        .band_imm(x, mask << (64 - t.bits()) >> (64 - t.bits()))
                }
                1 => b.ins().band_imm(x, 6),
                2 => b.ins().icmp_imm(IntCC::Slt, x, 0),
                3 => b.ins().icmp_imm(IntCC::Sge, x, 0),
                _ => x,
            };
        }
        let mut c = self.comparison(b);
        // Joined with others, some read again later.
        while self.rng.below(4) == 0 {
            let d = match self.rng.below(8) {
                0 => {
                    let k = self.rng.pick(&[0, 1, 0, 1, 2, -1]);
                    b.ins().iconst(Type::I8, k)
                }
                _ => self.comparison(b),
            };
            if self.rng.below(4) == 0 {
                self.push(c);
            }
            c = self.join(b, c, d);
        }
        if self.rng.below(3) == 0 {
            let cc = self.rng.pick(&[IntCC::Eq, IntCC::Ne]);
            b.ins().icmp_imm(cc, c, 0)
        } else {
            c
        }
    }

    /// A select on a word less one of its high bits, with something between the
    /// two that needs no code where they are: a constant of one bit read
    /// later, or a read of a variable.
    fn clear_bit_then_select(&mut self, b: &mut FunctionBuilder, (x, y): (Value, Value)) {
        let word = self.value(b, Type::I64);
        let bit = self.rng.pick(&[31, 32, 40, 62, 63]);
        let mask = b.ins().iconst(Type::I64, !(1i64 << bit));
        let cond = b.ins().band(word, mask);
        let other = self.rng.pick(&[33, 41, 61]);
        let between = match self.rng.below(2) {
            0 => b.ins().iconst(Type::I64, 1i64 << other),
            _ => {
                let var = self.vars.iter().find(|v| v.1 == Type::I64);
                b.use_var(var.expect("one of them").0)
            }
        };
        let r = b.ins().select(cond, x, y);
        self.push(r);
        let last = self.value(b, Type::I64);
        let last = b.ins().bor(last, between);
        self.push(last);
    }

    /// The bools `x` and `y` joined.
    fn join(&mut self, b: &mut FunctionBuilder, x: Value, y: Value) -> Value {
        let (x, y) = match self.rng.below(2) {
            0 => (x, y),
            _ => (y, x),
        };
        match self.rng.below(7) {
            0..3 => b.ins().band(x, y),
            3..6 => b.ins().bor(x, y),
            _ => b.ins().bxor(x, y),
        }
    }

    /// Ends the block with a branch on two comparisons joined, and another on
    /// the first of them where it leads: to `one` or `two`, through blocks of
    /// their own that pass on the arguments.
    fn branch_twice(
        &mut self,
        b: &mut FunctionBuilder,
        one: (thinjit::Block, &[Value]),
        two: (thinjit::Block, &[Value]),
    ) {
        let x = self.comparison(b);
        let y = self.comparison(b);
        let c = self.join(b, x, y);
        let [side, p, q, r] = [(); 4].map(|()| b.create_block());
        match self.rng.below(2) {
            0 => b.ins().brif(c, side, &[], p, &[]),
            _ => b.ins().brif(c, p, &[], side, &[]),
        };
        for at in [side, p, q, r] {
            if self.rng.below(8) == 0 {
                b.set_cold_block(at);
            }
        }
        b.switch_to_block(side);
        match self.rng.below(2) {
            0 => b.ins().brif(x, q, &[], r, &[]),
            _ => b.ins().brif(x, r, &[], q, &[]),
        };
        for (at, (to, args)) in [(p, one), (q, two), (r, one)] {
            b.switch_to_block(at);
            b.ins().jump(to, args);
        }
    }

    /// A comparison, or an overflow flag, for `condition`.
    fn comparison(&mut self, b: &mut FunctionBuilder) -> Value {
        if self.rng.below(4) == 0 {
            let t = self.rng.pick(&[Type::I32, Type::I64]);
            let (x, y) = (self.value(b, t), self.value(b, t));
            let (r, o) = match self.rng.below(3) {
                0 => b.ins().sadd_overflow(x, y),
                1 => b.ins().ssub_overflow(x, y),
                _ => b.ins().smul_overflow(x, y),
            };
            self.push(r);
            return o;
        }
        if self.rng.below(3) == 0 {
            // Often equal, or unordered.
            let x = self.value(b, Type::F64);
            let y = match self.rng.below(6) {
                0 => x,
                1 => b.ins().f64const(f64::NAN),
                2 => b.ins().f64const(0.0),
                _ => self.value(b, Type::F64),
            };
            let cc = self.rng.pick(&[
                FloatCC::Eq,
                FloatCC::Ne,
                FloatCC::Eq,
                FloatCC::Ne,
                FloatCC::Lt,
                FloatCC::Le,
                FloatCC::Gt,
                FloatCC::Ge,
                FloatCC::Ordered,
                FloatCC::Unordered,
            ]);
            b.ins().fcmp(cc, x, y)
        } else {
            let t = self.rng.pick(&INTS);
            let (x, y) = (self.value(b, t), self.value(b, t));
            let cc = self.rng.pick(&[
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
            ]);
            b.ins().icmp(cc, x, y)
        }
    }

    /// A value made from `v` by one instruction that leaves it in `rax`.
    fn fresh(&mut self, b: &mut FunctionBuilder, v: Value) -> Value {
        match b.value_type(v) {
            Type::F64 => {
                let bits = b.ins().bitcast(Type::I64, v);
                let bits = b.ins().bxor_imm(bits, 1);
                b.ins().bitcast(Type::F64, bits)
            }
            _ => b.ins().bnot(v),
        }
    }

    /// Two `i64` arguments for the helper. Sometimes they are made right
    /// before the call, which is their last use, in either order, so they
    /// may be in argument registers, the other one's among them.
    /// Or they are what `CallConv::Pinned` is for: the function's own pinned
    /// parameters, the second plus a constant, or crossed.
    fn call_args(&mut self, b: &mut FunctionBuilder) -> (Value, Value) {
        let pins = b.func.pinned_values();
        if let Some(first) = pins[0]
            && !self.pin_read
            && self.rng.below(2) == 0
        {
            let second = pins[1].unwrap_or(first);
            let x = self.rng.pick(&[first, first, second]);
            let k = self.rng.pick(&[0, 8, -16, 1 << 20]);
            return match self.rng.below(5) {
                0 => (x, first),
                1 => (x, self.value(b, Type::I64)),
                2 => (self.value(b, Type::I64), second),
                3 => (x, second),
                _ => (x, b.ins().iadd_imm(second, k)),
            };
        }
        let (x, y) = (self.value(b, Type::I64), self.value(b, Type::I64));
        match self.rng.below(3) {
            0 => (x, y),
            1 => {
                let x = self.fresh(b, x);
                (x, self.fresh(b, y))
            }
            _ => {
                let y = self.fresh(b, y);
                (self.fresh(b, x), y)
            }
        }
    }

    /// The helper's signature for an indirect call: sometimes with the
    /// internal convention, after which no register is kept (the helper
    /// saves what it must anyway), so variables in registers are stored
    /// before and loaded after if they are live; on x86-64 sometimes with
    /// Windows'.
    fn helper_sig(&mut self, b: &mut FunctionBuilder) -> thinjit::SigRef {
        let mut sig = helper_signature();
        sig.call_conv = match self.rng.below(5) {
            0 | 1 => CallConv::Internal,
            2 => CallConv::Pinned,
            3 if cfg!(target_arch = "x86_64") => CallConv::Win64,
            _ => CallConv::SystemV,
        };
        b.import_signature(sig)
    }

    /// The helper that `try_call`s call in place of `h`, of `helper` and
    /// `others` (`declare_helpers`): it may land at the pad.
    fn raising(&mut self, b: &mut FunctionBuilder, h: thinjit::FuncRef) -> thinjit::FuncRef {
        let ext = b.func.func_ref(h);
        let (id, sig) = (ext.id.index(), ext.sig.clone());
        let k = match self.others {
            Some([i, _]) if h == i => 1,
            Some([_, p]) if h == p => 2,
            _ => 0,
        };
        let first = id - k;
        b.import_function(FuncId::from_index(first + 3 + k), sig)
    }

    /// Helper `h`, or with another convention.
    fn one_of(&mut self, h: thinjit::FuncRef) -> thinjit::FuncRef {
        match self.others {
            Some(others) if self.rng.below(3) > 0 => self.rng.pick(&others),
            _ => h,
        }
    }

    /// The helper's address to call it through: a constant, or computed,
    /// so it is in a register.
    fn callee(&mut self, b: &mut FunctionBuilder, sig: thinjit::SigRef) -> Value {
        let address = helper_address(b.func.sig_ref(sig).call_conv);
        if self.rng.below(2) == 0 {
            b.ins().iconst(Type::I64, address)
        } else {
            let a = b.ins().iconst(Type::I64, !address);
            b.ins().bnot(a)
        }
    }

    /// An address in the stack slot and an offset from it for an access of
    /// `bytes`: the slot's address, or that plus a constant or a scaled
    /// index (`x & 3` times 8), as addressing modes may fold. A constant
    /// one is sometimes also the address of a second access, and read as a
    /// value (less the slot's, so the result does not depend on where the
    /// frame is).
    fn address(&mut self, b: &mut FunctionBuilder, bytes: u32) -> (Value, i32) {
        let room = 65 - bytes as usize;
        let base = b.ins().stack_addr(self.slot, 0);
        match self.rng.below(4) {
            0 | 1 => (base, self.rng.below(room) as i32),
            2 => {
                let k = self.rng.below(64) as i64;
                let a = b.ins().iadd_imm(base, k);
                if self.rng.below(2) == 0 {
                    let off = self.rng.below(57) as i32 - k as i32;
                    if self.rng.below(2) == 0 {
                        let r = b.ins().load(Type::I64, a, off);
                        self.push(r);
                    } else {
                        let x = self.value(b, Type::I64);
                        b.ins().store(x, a, off);
                    }
                }
                if self.rng.below(4) == 0 {
                    let d = b.ins().isub(a, base);
                    self.push(d);
                }
                (a, self.rng.below(room) as i32 - k as i32)
            }
            _ => {
                let x = self.value(b, Type::I64);
                let i = match self.rng.below(3) {
                    0 => {
                        let i = b.ins().band_imm(x, 3);
                        b.ins().ishl_imm(i, 3)
                    }
                    1 => {
                        let i = b.ins().band_imm(x, 3);
                        b.ins().imul_imm(i, 8)
                    }
                    _ => b.ins().band_imm(x, 24),
                };
                let a = if self.rng.below(2) == 0 {
                    b.ins().iadd(base, i)
                } else {
                    b.ins().iadd(i, base)
                };
                (a, self.rng.below(room - 24) as i32)
            }
        }
    }

    fn push(&mut self, v: Value) {
        self.pool.push(v);
    }

    /// A loop as front ends make them, of one to three rounds: a head that
    /// only tests a counter, and a body whose end goes back to it with the
    /// next round's values. The block after it goes on.
    /// One in three has its test at the end instead, where both ways on take
    /// values: those of the next round, and those of this one.
    fn counted_loop(&mut self, b: &mut FunctionBuilder) {
        if let Some(h) = self.helper
            && self.rng.below(4) == 0
        {
            return self.loop_by_try_call(b, h);
        }
        if let Some([internal, _]) = self.others
            && self.rng.below(4) == 0
        {
            return self.loop_by_table(b, internal);
        }
        if self.rng.below(3) == 0 {
            return self.loop_tested_last(b);
        }
        let (head, body, after) = (b.create_block(), b.create_block(), b.create_block());
        let count = b.append_block_param(head, Type::I64);
        for _ in 0..self.rng.below(4) {
            b.append_block_param(head, self.rng.pick(&BLOCK_PARAM_TYPES));
        }
        let mut first = self.args(b, head);
        first[0] = b.ins().iconst(Type::I64, 0);
        b.ins().jump(head, &first);
        b.switch_to_block(head);
        self.pool.extend_from_slice(b.block_params(head));
        let limit = 1 + self.rng.below(3) as i64;
        if self.rng.below(2) == 0 {
            let more = b.ins().icmp_imm(IntCC::Slt, count, limit);
            b.ins().brif(more, body, &[], after, &[]);
        } else {
            let done = b.ins().icmp_imm(IntCC::Eq, count, limit);
            b.ins().brif(done, after, &[], body, &[]);
        }
        b.switch_to_block(body);
        let outside = self.pool.len();
        self.round(b);
        // The counter's next value before the others, which may read it, or
        // after them.
        let early = self.rng.below(2) == 0;
        let next = early.then(|| self.next_count(b, count));
        let mut again = self.args(b, head);
        again[0] = match next {
            Some(next) => next,
            None => self.next_count(b, count),
        };
        self.accumulate(b, head, &mut again);
        b.ins().jump(head, &again);
        self.pool.truncate(outside);
        b.switch_to_block(after);
    }

    /// A loop whose way back is a `try_call`, which reads a value from before it
    /// at its head and nowhere else: often nothing keeps that but the call. Its
    /// pad, a block of its own right after it, leaves the loop.
    fn loop_by_try_call(&mut self, b: &mut FunctionBuilder, h: thinjit::FuncRef) {
        let [head, body, pad, after] = [(); 4].map(|()| b.create_block());
        let [result, count, sum] = [(); 3].map(|()| b.append_block_param(head, Type::I64));
        // (A pinned parameter is such a value if nothing reads it later.)
        let kept = match b.func.pinned_values()[0] {
            Some(pin) if !self.pin_read && self.rng.below(2) == 0 => pin,
            _ => {
                let v = self.value(b, Type::I64);
                b.ins().iadd_imm(v, 5)
            }
        };
        let zero = b.ins().iconst(Type::I64, 0);
        let start = self.value(b, Type::I64);
        b.ins().jump(head, &[zero, zero, start]);
        b.switch_to_block(head);
        let x = b.ins().bxor(sum, result);
        let x = b.ins().imul_imm(x, 31);
        let next_sum = b.ins().iadd(x, kept);
        let next_count = b.ins().iadd_imm(count, 1);
        let limit = 2 + self.rng.below(3) as i64;
        let more = b.ins().icmp_imm(IntCC::Slt, next_count, limit);
        b.ins().brif(more, body, &[], after, &[]);
        let outside = self.pool.len();
        b.switch_to_block(body);
        for _ in 0..self.rng.below(3) {
            self.inst(b);
        }
        let (x, y) = self.call_args(b);
        let h = self.one_of(h);
        let h = self.raising(b, h);
        b.ins()
            .try_call(h, &[x, y], head, &[next_count, next_sum], pad, &[]);
        b.switch_to_block(pad);
        b.ins().jump(after, &[]);
        self.pool.truncate(outside);
        b.switch_to_block(after);
        self.push(next_sum);
    }

    /// A loop whose way back is the default of a jump table, after a call that
    /// keeps no register: its moves go from the frame to the frame. The target
    /// laid out next reads what they would have written.
    fn loop_by_table(&mut self, b: &mut FunctionBuilder, internal: thinjit::FuncRef) {
        let [head, out, elsewhere, after] = [(); 4].map(|()| b.create_block());
        let [count, x, y] = [(); 3].map(|()| b.append_block_param(head, Type::I64));
        let zero = b.ins().iconst(Type::I64, 0);
        let (v, w) = (self.value(b, Type::I64), self.value(b, Type::I64));
        let other = b.ins().iadd_imm(v, 1);
        b.ins().jump(head, &[zero, v, w]);
        b.switch_to_block(head);
        let limit = 1 + self.rng.below(3) as i64;
        let more = b.ins().icmp_imm(IntCC::Slt, count, limit);
        let past = b.ins().iconst(Type::I64, 1000);
        let len = self.rng.pick(&[1, 3, 6]);
        let k = self.rng.below(len);
        let within = b.ins().iconst(Type::I64, k as i64);
        let index = b.ins().select(more, past, within);
        let next_count = b.ins().iadd_imm(count, 1);
        b.ins().call(internal, &[count, zero]);
        let mut to: Vec<(thinjit::Block, &[Value])> = vec![(elsewhere, &[]); len];
        to[k].0 = out;
        let back = match self.rng.below(2) {
            0 => [next_count, other, x],
            _ => [next_count, y, x],
        };
        let jt = b.create_jump_table((head, &back), &to);
        b.ins().br_table(index, jt);
        b.switch_to_block(out);
        let r = b.ins().imul_imm(x, 31);
        let r = b.ins().iadd(r, y);
        b.ins().jump(after, &[]);
        b.switch_to_block(elsewhere);
        b.ins().trap();
        b.switch_to_block(after);
        self.push(r);
    }

    /// What a loop does in a round: in half of them it calls the helper, over
    /// which its values live.
    fn round(&mut self, b: &mut FunctionBuilder) {
        for _ in 0..self.rng.below(4) {
            self.inst(b);
        }
        if let Some(h) = self.helper
            && self.rng.below(2) == 0
        {
            let (x, y) = self.call_args(b);
            let h = self.one_of(h);
            let c = b.ins().call(h, &[x, y]);
            let r = b.inst_results(c)[0];
            self.push(r);
        }
    }

    fn loop_tested_last(&mut self, b: &mut FunctionBuilder) {
        let (body, after) = (b.create_block(), b.create_block());
        let count = b.append_block_param(body, Type::I64);
        for _ in 0..1 + self.rng.below(4) {
            b.append_block_param(body, self.rng.pick(&BLOCK_PARAM_TYPES));
        }
        for _ in 0..self.rng.below(4) {
            b.append_block_param(after, self.rng.pick(&BLOCK_PARAM_TYPES));
        }
        let mut first = self.args(b, body);
        first[0] = b.ins().iconst(Type::I64, 0);
        b.ins().jump(body, &first);
        b.switch_to_block(body);
        let params = b.block_params(body).to_vec();
        self.pool.extend_from_slice(&params);
        self.round(b);
        let mut again = match self.rng.below(2) {
            0 => self.args(b, body),
            _ => self.rotated(b, body),
        };
        // This round's values leave the loop, more often than others.
        let mut last = self.args(b, after);
        for (x, p) in last.iter_mut().zip(b.block_params(after).to_vec()) {
            let same: Vec<Value> = (params.iter().copied())
                .filter(|&v| b.value_type(v) == b.value_type(p))
                .collect();
            if !same.is_empty() && self.rng.below(2) == 0 {
                *x = self.rng.pick(&same);
            }
        }
        again[0] = self.next_count(b, count);
        self.accumulate(b, body, &mut again);
        let limit = 1 + self.rng.below(3) as i64;
        if self.rng.below(2) == 0 {
            let more = b.ins().icmp_imm(IntCC::Slt, again[0], limit);
            b.ins().brif(more, body, &again, after, &last);
        } else {
            let done = b.ins().icmp_imm(IntCC::Eq, again[0], limit);
            b.ins().brif(done, after, &last, body, &again);
        }
        b.switch_to_block(after);
        let got = b.block_params(after).to_vec();
        self.pool.extend(got);
    }

    /// At times, one of a loop's values for the next round is made from the
    /// one it has now, with a check for overflow, at the round's end: so it
    /// may be made in that one's register.
    fn accumulate(&mut self, b: &mut FunctionBuilder, head: thinjit::Block, again: &mut [Value]) {
        if again.len() < 2 || self.rng.below(2) == 0 {
            return;
        }
        let k = 1 + self.rng.below(again.len() - 1);
        let x = b.block_params(head)[k];
        let ty = b.value_type(x);
        if !matches!(ty, Type::I32 | Type::I64) {
            return;
        }
        let y = self.value(b, ty);
        let (x, y) = match self.rng.below(2) {
            0 => (x, y),
            _ => (y, x),
        };
        let (r, o) = match self.rng.below(4) {
            0 => b.ins().sadd_overflow(x, y),
            1 => b.ins().ssub_overflow(x, y),
            _ => b.ins().smul_overflow(x, y),
        };
        let o = b.ins().uextend(Type::I64, o);
        b.ins().stack_store(o, self.slot, 8);
        again[k] = r;
    }

    /// The next value of a loop's counter, which is below 8; sometimes the
    /// counter is still read after it is made, as part of an address or
    /// through a stack slot.
    fn next_count(&mut self, b: &mut FunctionBuilder, count: Value) -> Value {
        let form = self.rng.below(6);
        if form == 2 {
            let slot = b.create_stack_slot(8);
            b.ins().stack_store(count, slot, 0);
            let next = b.ins().iadd_imm(count, 1);
            let x = b.ins().stack_load(Type::I64, slot, 0);
            b.ins().stack_store(x, self.slot, 8);
            return next;
        }
        if form > 2 {
            return b.ins().iadd_imm(count, 1);
        }
        let base = b.ins().stack_addr(self.slot, 0);
        let i = match form {
            0 => b.ins().ishl_imm(count, 3),
            _ => count,
        };
        let a = b.ins().iadd(base, i);
        let next = b.ins().iadd_imm(count, 1);
        let x = self.value(b, Type::I64);
        b.ins().store(x, a, 0);
        next
    }

    /// Doubles stored to variables and read back soon after, some of them
    /// written again before that, some past an edge that passes doubles, which
    /// may take the registers they came from.
    fn doubles_in_slots(&mut self, b: &mut FunctionBuilder) {
        let few = [0; 2].map(|_| VAR_TYPES.len() + self.rng.below(6));
        for _ in 0..2 + self.rng.below(5) {
            let var = self.vars[self.rng.pick(&few)].0;
            match self.rng.below(8) {
                0 | 1 => {
                    let mut x = self.value(b, Type::F64);
                    if self.rng.below(2) == 0 {
                        // One used nowhere else: its register is free then.
                        x = b.ins().fneg(x);
                    }
                    b.def_var(var, x);
                }
                5 => {
                    // To one that may have a register, then another there.
                    let doubles = &self.vars[VAR_TYPES.len() - 1..];
                    let hot = self.rng.pick(doubles).0;
                    let x = b.use_var(var);
                    b.def_var(hot, x);
                    let x = self.value(b, Type::F64);
                    b.def_var(hot, x);
                }
                6 | 7 => {
                    let on = b.create_block();
                    for _ in 0..1 + self.rng.below(6) {
                        b.append_block_param(on, Type::F64);
                    }
                    let args = self.args(b, on);
                    if self.rng.below(2) == 0 {
                        b.ins().jump(on, &args);
                    } else {
                        // Past the block the moves are not for, or into the
                        // one they are for.
                        let (c, after) = (self.condition(b), b.create_block());
                        if self.rng.below(2) == 0 {
                            b.ins().brif(c, on, &args, after, &[]);
                        } else {
                            b.ins().brif(c, after, &[], on, &args);
                        }
                        b.switch_to_block(on);
                        let outside = self.pool.len();
                        self.pool.extend_from_slice(b.block_params(on));
                        for _ in 0..1 + self.rng.below(3) {
                            let var = self.vars[self.rng.pick(&few)].0;
                            let (x, y) = (b.use_var(var), self.value(b, Type::F64));
                            let r = b.ins().fadd(x, y);
                            b.def_var(var, r);
                        }
                        b.ins().jump(after, &[]);
                        self.pool.truncate(outside);
                        b.switch_to_block(after);
                        continue;
                    }
                    b.switch_to_block(on);
                    self.pool.extend_from_slice(b.block_params(on));
                }
                2 | 3 => {
                    let x = b.use_var(var);
                    self.push(x);
                }
                _ => {
                    let (x, y) = (b.use_var(var), self.value(b, Type::F64));
                    let r = b.ins().fadd(x, y);
                    b.def_var(var, r);
                    self.push(r);
                }
            }
        }
    }

    /// One random instruction, or a few that belong together.
    fn inst(&mut self, b: &mut FunctionBuilder) {
        if self.rng.below(40) == 0 {
            return self.counted_loop(b);
        }
        if self.vars.len() > VAR_TYPES.len() && self.rng.below(5) == 0 {
            return self.doubles_in_slots(b);
        }
        let ty = self.rng.pick(&INTS);
        match self.rng.below(18) {
            16 => {
                let (var, t) = self.rng.pick(&self.vars);
                let form = self.rng.below(6);
                if form < 2 {
                    let x = self.value(b, t);
                    b.def_var(var, x);
                } else if form == 2 {
                    // A swap: a value made, the variable's old value read,
                    // the new one stored. The code generator must not
                    // compute the new value into the variable's register
                    // while the old one is still to be read.
                    let y = self.value(b, t);
                    let x = if t == Type::F64 {
                        b.ins().fneg(y)
                    } else {
                        b.ins().iadd_imm(y, 1)
                    };
                    let old = b.use_var(var);
                    b.def_var(var, x);
                    self.push(old);
                } else if form == 3 {
                    // A value made, another stored to the variable, then
                    // the first: it must not wait in the variable's register.
                    let y = self.value(b, t);
                    let x = if t == Type::F64 {
                        b.ins().fneg(y)
                    } else {
                        b.ins().iadd_imm(y, 1)
                    };
                    let z = self.value(b, t);
                    b.def_var(var, z);
                    b.def_var(var, x);
                } else {
                    let r = b.use_var(var);
                    self.push(r);
                }
            }
            0..=3 if self.rng.below(4) == 0 => {
                // A product added to another value, or taken from it.
                if self.rng.below(4) == 0 {
                    let (x, y, z) = (self.value(b, ty), self.value(b, ty), self.value(b, ty));
                    let t = b.ins().imul(x, y);
                    let r = match self.rng.below(4) {
                        0 => b.ins().iadd(z, t),
                        1 => b.ins().iadd(t, z),
                        2 => b.ins().isub(z, t),
                        _ => b.ins().isub(t, z),
                    };
                    self.push(r);
                    return;
                }
                // A shift by a constant combined with another value: a
                // shifted operand, a rotation (`x << c` with
                // `x >> (bits - c)`), or a bit field (`(x >> c) & mask`).
                let bits = ty.bits() as i64;
                let x = self.value(b, ty);
                let c = 1 + self.rng.below(bits as usize - 1) as i64;
                let r = match self.rng.below(4) {
                    0 => {
                        let l = b.ins().ishl_imm(x, c);
                        let h = b.ins().ushr_imm(x, bits - c);
                        let (l, h) = if self.rng.below(2) == 0 {
                            (l, h)
                        } else {
                            (h, l)
                        };
                        match self.rng.below(3) {
                            0 => b.ins().iadd(l, h),
                            1 => b.ins().bor(l, h),
                            _ => b.ins().bxor(l, h),
                        }
                    }
                    1 => {
                        let w = 1 + self.rng.below(bits as usize);
                        let mask = if w == 64 {
                            -1
                        } else {
                            (1i64 << w).wrapping_sub(1)
                        };
                        // As a constant of the type: sign-extended.
                        let mask = (mask << (64 - bits)) >> (64 - bits);
                        let f = b.ins().ushr_imm(x, c);
                        b.ins().band_imm(f, mask)
                    }
                    _ => {
                        let y = self.value(b, ty);
                        let s = match self.rng.below(3) {
                            0 => b.ins().ishl_imm(x, c),
                            1 => b.ins().ushr_imm(x, c),
                            _ => b.ins().sshr_imm(x, c),
                        };
                        let (p, q) = if self.rng.below(2) == 0 {
                            (y, s)
                        } else {
                            (s, y)
                        };
                        match self.rng.below(5) {
                            0 => b.ins().iadd(p, q),
                            1 => b.ins().isub(p, q),
                            2 => b.ins().band(p, q),
                            3 => b.ins().bor(p, q),
                            _ => b.ins().bxor(p, q),
                        }
                    }
                };
                self.push(r);
            }
            0..=3 => {
                use BinaryOp::*;
                let op = match ty {
                    Type::I64 if self.rng.below(12) == 0 => Umulhi,
                    Type::I32 | Type::I64 if self.rng.below(12) == 0 => Rotr,
                    _ => self
                        .rng
                        .pick(&[Iadd, Isub, Imul, Band, Bor, Bxor, Ishl, Sshr, Ushr]),
                };
                let (mut x, mut y) = (self.value(b, ty), self.value(b, ty));
                // One bit set, cleared, flipped or kept, at times of a word
                // just loaded, the constant at times used again.
                if ty == Type::I64 && self.rng.below(4) == 0 {
                    let bit = self.rng.pick(&[0, 30, 31, 32, 40, 62, 63]);
                    let k = 1i64 << bit;
                    let k = if self.rng.below(2) == 0 { k } else { !k };
                    y = b.ins().iconst(ty, k);
                    if self.rng.below(3) == 0 {
                        self.push(y);
                    }
                    if self.rng.below(3) == 0 {
                        let (at, off) = self.address(b, 8);
                        x = b.ins().load(ty, at, off);
                    }
                    if self.rng.below(3) == 0 {
                        (x, y) = (y, x);
                    }
                }
                // As in a division by a constant.
                if op == Umulhi && self.rng.below(2) == 0 {
                    let k = self.rng.next_u64() as i64 | 1 << 62;
                    y = b.ins().iconst(ty, k);
                    if self.rng.below(3) == 0 {
                        self.push(y);
                    }
                }
                let i = b.ins();
                let r = match op {
                    Iadd => i.iadd(x, y),
                    Isub => i.isub(x, y),
                    Imul => i.imul(x, y),
                    Umulhi => i.umulhi(x, y),
                    Band => i.band(x, y),
                    Bor => i.bor(x, y),
                    Bxor => i.bxor(x, y),
                    Ishl => i.ishl(x, y),
                    Sshr => i.sshr(x, y),
                    Rotr => i.rotr(x, y),
                    _ => i.ushr(x, y),
                };
                self.push(r);
            }
            4 => {
                // Division by a divisor made non-zero (unsigned) or 1..=64 (signed).
                let (x, y) = (self.value(b, ty), self.value(b, ty));
                let r = match self.rng.below(6) {
                    // By a constant, which code generation does without `div`;
                    // sometimes both the quotient and the remainder, one after
                    // the other, which share a division. Not -1 signed, which
                    // traps on the minimum, nor 0.
                    4 | 5 => {
                        const DIVISORS: [i64; 26] = [
                            1,
                            2,
                            3,
                            4,
                            5,
                            6,
                            7,
                            10,
                            16,
                            64,
                            100,
                            641,
                            1 << 30,
                            1000003,
                            1000000007,
                            i32::MAX as i64,
                            i32::MIN as i64,
                            -2,
                            -3,
                            -7,
                            -8,
                            -10,
                            -1000003,
                            -(1 << 30),
                            0x7fff,
                            -0x8000,
                        ];
                        let signed = self.rng.below(2) == 0;
                        let mut c = self.rng.pick(&DIVISORS);
                        // As the type holds it: narrow types cut it short.
                        let held = match ty.bits() {
                            8 => c as i8 as i64,
                            16 => c as i16 as i64,
                            32 => c as i32 as i64,
                            _ => c,
                        };
                        if held == 0 || (signed && held == -1) {
                            c = 3;
                        }
                        let d = b.ins().iconst(ty, c);
                        let div = |b: &mut FunctionBuilder| match signed {
                            true => b.ins().sdiv(x, d),
                            false => b.ins().udiv(x, d),
                        };
                        let rem = |b: &mut FunctionBuilder| match signed {
                            true => b.ins().srem(x, d),
                            false => b.ins().urem(x, d),
                        };
                        match self.rng.below(4) {
                            0 => div(b),
                            1 => rem(b),
                            // Only whether it divides.
                            2 => {
                                let r = rem(b);
                                let zero = b.ins().iconst(ty, 0);
                                let t = b.ins().icmp(IntCC::Eq, r, zero);
                                b.ins().select(t, x, y)
                            }
                            _ => {
                                let (q, r) = (div(b), rem(b));
                                self.push(q);
                                r
                            }
                        }
                    }
                    0 | 1 => {
                        let one = b.ins().iconst(ty, 1);
                        let d = b.ins().bor(y, one);
                        if self.rng.below(2) == 0 {
                            b.ins().udiv(x, d)
                        } else {
                            b.ins().urem(x, d)
                        }
                    }
                    _ => {
                        // 1 to 64, or anything but 0 and -1.
                        let d = if self.rng.below(2) == 0 {
                            let mask = b.ins().iconst(ty, 63);
                            let d = b.ins().band(y, mask);
                            b.ins().iadd_imm(d, 1)
                        } else {
                            let two = b.ins().iconst(ty, 2);
                            let d = b.ins().bor(y, two);
                            let not_one = b.ins().iconst(ty, !1);
                            b.ins().band(d, not_one)
                        };
                        if self.rng.below(2) == 0 {
                            b.ins().sdiv(x, d)
                        } else {
                            b.ins().srem(x, d)
                        }
                    }
                };
                self.push(r);
            }
            5 => {
                let cc = self.rng.pick(&[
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
                ]);
                let (x, y) = (self.value(b, ty), self.value(b, ty));
                // Sometimes a bit test: `x & c` compared with 0, which compiles
                // to `test`.
                let r = if self.rng.below(4) == 0 && matches!(cc, IntCC::Eq | IntCC::Ne) {
                    let mask = self
                        .rng
                        .pick(&[1, 2, 7, 0x80, 0x100, -2, i32::MIN as i64, -1]);
                    let t = b.ins().band_imm(x, mask);
                    b.ins().icmp_imm(cc, t, 0)
                } else if self.rng.below(6) == 0 && matches!(cc, IntCC::Eq | IntCC::Ne) {
                    // The bit that a value says, as of a bitmap.
                    let s = b.ins().ushr(x, y);
                    if self.rng.below(4) == 0 {
                        self.push(s);
                    }
                    if self.rng.below(4) == 0
                        && let Some(h) = self.helper
                    {
                        let (a, c) = self.call_args(b);
                        let _ = b.ins().call(h, &[a, c]);
                    }
                    let t = b.ins().band_imm(s, 1);
                    b.ins().icmp_imm(cc, t, 0)
                } else if self.rng.below(5) == 0 && matches!(cc, IntCC::Eq | IntCC::Ne) {
                    // The low bits compared, as of a tagged word.
                    let mask = self.rng.pick(&[1, 3, 5, 7, 127, -2, -8]);
                    let tag = self.rng.pick(&[1, 2, 4, 5, 7, 8, -8]);
                    let t = b.ins().band_imm(x, mask);
                    if self.rng.below(4) == 0 {
                        self.push(t);
                    }
                    b.ins().icmp_imm(cc, t, tag)
                } else if self.rng.below(5) == 0 && matches!(cc, IntCC::Eq | IntCC::Ne) {
                    // A select between two constants compared with one of
                    // them (or, rarely, a third): the condition, as flags.
                    let st = self.rng.pick(&[Type::I8, Type::I32, Type::I64]);
                    let cond = self.condition(b);
                    let k1 = self.rng.pick(&[0, 1, 2, -1, 1000]);
                    let k2 = self.rng.pick(&[0, 1, 5, -7, i32::MAX as i64]);
                    let (k1, k2) = if st == Type::I8 {
                        (k1 as i8 as i64, k2 as i8 as i64)
                    } else {
                        (k1, k2)
                    };
                    let a = b.ins().iconst(st, k1);
                    let c = b.ins().iconst(st, k2);
                    let s = b.ins().select(cond, a, c);
                    let against = self.rng.pick(&[k1, k2, k1, k2, 3]);
                    b.ins().icmp_imm(cc, s, against)
                } else {
                    b.ins().icmp(cc, x, y)
                };
                self.push(r);
            }
            6 => {
                let t = self.rng.pick(&VAR_TYPES);
                let (x, y) = (self.value(b, t), self.value(b, t));
                if self.rng.below(6) == 0 {
                    self.clear_bit_then_select(b, (x, y));
                    return;
                }
                let cond = self.condition(b);
                // Sometimes an operand made right before, used nowhere else.
                let (x, y) = match self.rng.below(3) {
                    0 => (self.fresh(b, x), y),
                    1 => (x, self.fresh(b, y)),
                    _ => (x, y),
                };
                let r = b.ins().select(cond, x, y);
                self.push(r);
            }
            7 => {
                let t = self.rng.pick(&[Type::I32, Type::I64]);
                let (x, y) = (self.value(b, t), self.value(b, t));
                let (r, o) = match self.rng.below(3) {
                    0 => b.ins().sadd_overflow(x, y),
                    1 => b.ins().ssub_overflow(x, y),
                    _ => b.ins().smul_overflow(x, y),
                };
                self.push(r);
                self.push(o);
            }
            8 => {
                // Between integer widths.
                let (from, to) = (self.rng.pick(&INTS), self.rng.pick(&INTS));
                let x = self.value(b, from);
                let r = if to.bits() > from.bits() {
                    if self.rng.below(2) == 0 {
                        b.ins().uextend(to, x)
                    } else {
                        b.ins().sextend(to, x)
                    }
                } else if to.bits() < from.bits() {
                    b.ins().ireduce(to, x)
                } else {
                    return;
                };
                self.push(r);
            }
            9 | 10 => {
                let (x, y) = (self.value(b, Type::F64), self.value(b, Type::F64));
                let i = b.ins();
                let r = match self.rng.below(12) {
                    8 => i.trunc(x),
                    9 => i.nearest(x),
                    10 => i.floor(x),
                    11 => i.ceil(x),
                    0 => i.fadd(x, y),
                    1 => i.fsub(x, y),
                    2 => i.fmul(x, y),
                    3 => i.fdiv(x, y),
                    4 => i.fneg(x),
                    5 => i.fabs(x),
                    6 => i.sqrt(x),
                    _ => {
                        let cc = self.rng.pick(&[
                            FloatCC::Eq,
                            FloatCC::Ne,
                            FloatCC::Lt,
                            FloatCC::Le,
                            FloatCC::Gt,
                            FloatCC::Ge,
                            FloatCC::Ordered,
                            FloatCC::Unordered,
                        ]);
                        i.fcmp(cc, x, y)
                    }
                };
                self.push(r);
            }
            11 => {
                // Floats from integers and back: fcvt_from_sint of any integer;
                // the bits of a float, its NaNs made one; or half an i32,
                // which converts back to an integer without going out of range.
                match self.rng.below(4) {
                    0 => {
                        let x = self.value(b, ty);
                        let r = b.ins().fcvt_from_sint(Type::F64, x);
                        self.push(r);
                    }
                    3 => {
                        let x = (self.rng.int() % 1_000_000) as f64 / 4.0;
                        let x = b.ins().f64const(x);
                        let to = self.rng.pick(&[Type::I32, Type::I64]);
                        let r = b.ins().fcvt_to_sint(to, x);
                        self.push(r);
                    }
                    1 => {
                        let x = self.value(b, Type::F64);
                        let nan = b.ins().fcmp(FloatCC::Unordered, x, x);
                        let canonical = b.ins().f64const(f64::NAN);
                        let x = b.ins().select(nan, canonical, x);
                        let r = b.ins().bitcast(Type::I64, x);
                        self.push(r);
                    }
                    _ => {
                        let x = self.value(b, Type::I32);
                        let f = b.ins().fcvt_from_sint(Type::F64, x);
                        let half = b.ins().f64const(0.5);
                        let f = b.ins().fmul(f, half);
                        let to = self.rng.pick(&[Type::I32, Type::I64]);
                        let r = b.ins().fcvt_to_sint(to, f);
                        self.push(r);
                    }
                }
            }
            12 | 13 => {
                // A store into the stack slot, or a load from it (via address or directly).
                if self.rng.below(2) == 0 {
                    let t = self
                        .rng
                        .pick(&[Type::I8, Type::I16, Type::I32, Type::I64, Type::F64]);
                    let x = self.value(b, t);
                    let access = if t.is_int() {
                        self.rng
                            .pick(&INTS[..=INTS.iter().position(|&i| i == t).unwrap()])
                    } else {
                        t
                    };
                    if access == t && self.rng.below(4) == 0 {
                        let off = self.rng.below(65 - access.bytes() as usize) as i32;
                        b.ins().stack_store(x, self.slot, off);
                    } else {
                        let (base, off) = self.address(b, access.bytes());
                        match access {
                            _ if access == t => b.ins().store(x, base, off),
                            Type::I8 => b.ins().istore8(x, base, off),
                            Type::I16 => b.ins().istore16(x, base, off),
                            _ => b.ins().istore32(x, base, off),
                        };
                    }
                } else {
                    let t = self
                        .rng
                        .pick(&[Type::I8, Type::I16, Type::I32, Type::I64, Type::F64]);
                    let access = if t.is_int() {
                        self.rng
                            .pick(&INTS[..=INTS.iter().position(|&i| i == t).unwrap()])
                    } else {
                        t
                    };
                    let r = if access == t && self.rng.below(4) == 0 {
                        let off = self.rng.below(65 - access.bytes() as usize) as i32;
                        b.ins().stack_load(t, self.slot, off)
                    } else {
                        let (base, off) = self.address(b, access.bytes());
                        let signed = self.rng.below(2) == 0;
                        match (access, signed) {
                            _ if access == t && signed => b.ins().load_notrap(t, base, off),
                            _ if access == t => b.ins().load(t, base, off),
                            (Type::I8, false) => b.ins().uload8(t, base, off),
                            (Type::I8, true) => b.ins().sload8(t, base, off),
                            (Type::I16, false) => b.ins().uload16(t, base, off),
                            (Type::I16, true) => b.ins().sload16(t, base, off),
                            (_, false) => b.ins().uload32(t, base, off),
                            (_, true) => b.ins().sload32(t, base, off),
                        }
                    };
                    self.push(r);
                }
            }
            15 => {
                // An atomic access to an aligned place in the stack slot.
                let t = self.rng.pick(&INTS);
                let size = t.bytes() as usize;
                let off = (size * self.rng.below(64 / size)) as i64;
                let base = b.ins().stack_addr(self.slot, 0);
                let addr = b.ins().iadd_imm(base, off);
                if self.rng.below(2) == 0 {
                    b.ins().compiler_fence();
                }
                let r = match self.rng.below(4) {
                    0 => b.ins().atomic_load(t, addr),
                    1 => {
                        let x = self.value(b, t);
                        b.ins().atomic_store(x, addr);
                        return;
                    }
                    2 => {
                        use thinjit::ir::AtomicRmwOp::*;
                        let op = self.rng.pick(&[Add, Sub, And, Or, Xor, Xchg]);
                        let x = self.value(b, t);
                        b.ins().atomic_rmw(op, addr, x)
                    }
                    _ => {
                        let (e, x) = (self.value(b, t), self.value(b, t));
                        b.ins().atomic_cas(addr, e, x)
                    }
                };
                self.push(r);
            }
            14 => {
                if let Some(h) = self.helper {
                    let (x, y) = self.call_args(b);
                    let c = if self.rng.below(2) == 0 {
                        let h = self.one_of(h);
                        b.ins().call(h, &[x, y])
                    } else {
                        let sig = self.helper_sig(b);
                        let callee = self.callee(b, sig);
                        b.ins().call_indirect(sig, callee, &[x, y])
                    };
                    let r = b.inst_results(c)[0];
                    self.push(r);
                }
            }
            _ => {
                let x = self.value(b, ty);
                let r = if self.rng.below(2) == 0 {
                    b.ins().ineg(x)
                } else {
                    b.ins().bnot(x)
                };
                self.push(r);
            }
        }
    }
}
