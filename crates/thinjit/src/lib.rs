//! thinjit: a small JIT compiler built for compilation speed.
//!
//! The input is an explicit, low-level SSA IR (`ir`), built with a
//! Cranelift-like builder (`builder`). Nothing is abstracted away: memory,
//! object layout, calls into a runtime and dispatch are the front end's to
//! write out as loads, stores and calls. The output is machine code for the host
//! (x86-64 or AArch64), placed in executable memory by a `Module`.
//!
//! ```
//! use thinjit::{FunctionBuilder, Function, Module, Signature, Type};
//!
//! let mut module = Module::new();
//! let sig = Signature::new(&[Type::I64, Type::I64], &[Type::I64]);
//! let id = module.declare_function("add", sig.clone());
//! let mut func = Function::new("add", sig);
//! let mut b = FunctionBuilder::new(&mut func);
//! let entry = b.create_block();
//! b.append_block_params_for_function_params(entry);
//! b.switch_to_block(entry);
//! let (x, y) = (b.block_params(entry)[0], b.block_params(entry)[1]);
//! let sum = b.ins().iadd(x, y);
//! b.ins().return_(&[sum]);
//! module.define_function(id, &func).unwrap();
//! module.finalize().unwrap();
//! let add: extern "C" fn(i64, i64) -> i64 =
//!     unsafe { std::mem::transmute(module.get_function(id).unwrap()) };
//! assert_eq!(add(2, 40), 42);
//! ```
//!
//! See `docs/design.md` for the design and what is not done yet.

// The x86-64 backend emits the System V calling convention, not Windows'.
#[cfg(not(any(
    all(any(target_arch = "x86_64", target_arch = "aarch64"), unix),
    all(target_arch = "aarch64", windows)
)))]
compile_error!(
    "thinjit generates code only for x86-64 and AArch64 on Unix, and AArch64 on Windows, so far"
);

#[cfg(target_arch = "aarch64")]
mod aarch64;
pub mod builder;
pub mod compiled;
mod divide;
mod fold;
pub mod ir;
pub mod module;
mod promote;
mod split;
pub mod verify;
#[cfg(target_arch = "x86_64")]
mod x64;

#[cfg(target_arch = "aarch64")]
use aarch64 as arch;
#[cfg(target_arch = "x86_64")]
use x64 as arch;

pub use builder::{FunctionBuilder, InstBuilder, Variable};
pub use compiled::{CompiledFunction, Compiler, Frame, RETURN_ADDRESS_AT, Reloc, SrcSpan};
pub use ir::{
    Block, CallConv, FloatCC, FuncId, FuncRef, Function, Inst, IntCC, SigRef, Signature, SourceLoc,
    StackSlot, Type, Value,
};
pub use module::Module;
pub use verify::verify;

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// The function is not valid IR; each line is one problem.
    Verify(String),
    /// A definition that does not match its declaration.
    Define(String),
    /// Valid IR that this version cannot compile yet.
    Unsupported(String),
    /// Executable memory could not be had.
    Memory(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Verify(s) => write!(f, "invalid IR:\n{s}"),
            Error::Define(s) | Error::Unsupported(s) => f.write_str(s),
            Error::Memory(e) => write!(f, "cannot map executable memory: {e}"),
        }
    }
}

impl std::error::Error for Error {}
