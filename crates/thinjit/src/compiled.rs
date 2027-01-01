//! Compiling apart from installing, so that compiling can happen on any thread.
//!
//! A `Compiler` turns a `Function` into a `CompiledFunction`: machine code that
//! does not yet know where it will run or where the functions it calls are.
//! Calls are left as relocations (`Reloc`), which `Module::install` patches.
//! Neither holds an address, so both can move between threads. A front end can
//! build IR on the thread that runs the program, compile on a background thread,
//! and install the result back on the first, as JITs built on Cranelift do.
//! `Module::define_function` does both steps at once.
//!
//! A compiled function also says, for listings, which bytes come from which
//! source location (`srclocs`), which bytes are data rather than instructions
//! (`data_ranges`: jump tables), and where it calls other functions (`relocs`).

use crate::Error;
use crate::arch::Codegen;
use crate::ir::{FuncId, Function, Signature, SourceLoc};

/// A call of a module's function: the offset in the code of what installing
/// fills in, and the function. That is an 8-byte address, or for a `near` call
/// (`Compiler::set_near_calls`) the 4-byte displacement of a `call rel32`, or a
/// `bl`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Reloc {
    pub offset: u32,
    pub func: FuncId,
    pub near: bool,
}

/// The bytes `start..end` of a function's code come from instructions with
/// source location `loc`. The prologue and anything else not from an
/// instruction has the default location.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SrcSpan {
    pub start: u32,
    pub end: u32,
    pub loc: SourceLoc,
}

/// The frame of a function on the native stack.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Frame {
    /// The bytes a call of the function takes, from the return address to the
    /// end of what its prologue reserves. They stay the same until it returns:
    /// nothing is pushed for calls it makes.
    pub size: u32,
    /// How far above its frame pointer (`get_frame_pointer`) its return address
    /// is: `RETURN_ADDRESS_AT` for an internal function, 8 for others.
    pub return_at: u32,
}

/// `Frame::return_at` of an internal function: its frame pointer is where its
/// return address is.
pub const RETURN_ADDRESS_AT: u32 = 0;

/// Where the code of an innermost loop starts: at a multiple of this, as the
/// processor fetches and keeps decoded code in blocks of it. So does a function
/// that has one. (On Neoverse V2, loops of 11 instructions that started 24 or
/// 28 bytes after a multiple of 32 took half as long again.)
pub(crate) const LOOP_ALIGN: usize = if cfg!(target_arch = "x86_64") { 64 } else { 32 };

/// The functions a function calls, with the signatures it calls them with.
#[derive(Clone, Debug, Default)]
pub(crate) struct Callees {
    /// The first `len`; the rest is left from functions before, so that their
    /// signatures' buffers are used again.
    list: Vec<(FuncId, Signature)>,
    len: usize,
}

impl Callees {
    fn clear(&mut self) {
        self.len = 0;
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &(FuncId, Signature)> {
        self.list[..self.len].iter()
    }

    /// Adds `id`, called with `sig`, unless it is the same as the last time.
    pub(crate) fn add(&mut self, id: FuncId, sig: &Signature, seen: &mut SeenCallees) {
        let k = id.index();
        if k >= seen.last.len() {
            seen.last.resize(k + 1, (0, 0));
        }
        let (round, at) = seen.last[k];
        if round == seen.round && self.list[at as usize].1 == *sig {
            return;
        }
        seen.last[k] = (seen.round, self.len as u32);
        match self.list.get_mut(self.len) {
            Some((to, s)) => {
                *to = id;
                s.params.clone_from(&sig.params);
                s.returns.clone_from(&sig.returns);
                s.call_conv = sig.call_conv;
            }
            None => self.list.push((id, sig.clone())),
        }
        self.len += 1;
    }
}

/// Where each function was last put in a `Callees`: in which round, and at what
/// index.
#[derive(Default)]
pub(crate) struct SeenCallees {
    last: Vec<(u32, u32)>,
    round: u32,
}

impl SeenCallees {
    /// For the next function to compile.
    pub(crate) fn next_round(&mut self) {
        self.round = self.round.checked_add(1).unwrap_or_else(|| {
            self.last.clear();
            1
        });
    }
}

/// A function's machine code, not yet installed in a module.
#[derive(Clone, Debug, Default)]
pub struct CompiledFunction {
    pub(crate) name: String,
    pub(crate) signature: Signature,
    pub(crate) code: Vec<u8>,
    pub(crate) relocs: Vec<Reloc>,
    pub(crate) callees: Callees,
    pub(crate) link_tests: Vec<(u32, FuncId)>,
    /// The functions whose cells `is_linked` reads: links, like those of
    /// `link_tests`.
    pub(crate) links_read: Vec<FuncId>,
    pub(crate) srclocs: Vec<SrcSpan>,
    pub(crate) data: Vec<(u32, u32)>,
    pub(crate) landing_pads: Vec<(u32, u32)>,
    pub(crate) internal_calls: Vec<(u32, SourceLoc)>,
    pub(crate) frame: Frame,
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) prologue: crate::unwind::Prologue,
    pub(crate) entries: Vec<u32>,
    pub(crate) entry_sigs: Vec<Signature>,
    pub(crate) cold_start: Option<u32>,
    /// Whether a loop in it starts at a multiple of `LOOP_ALIGN` from its start.
    pub(crate) loops_aligned: bool,
}

impl CompiledFunction {
    pub(crate) fn clear(&mut self) {
        self.name.clear();
        self.code.clear();
        self.relocs.clear();
        self.callees.clear();
        self.link_tests.clear();
        self.links_read.clear();
        self.srclocs.clear();
        self.data.clear();
        self.landing_pads.clear();
        self.internal_calls.clear();
        self.frame = Frame::default();
        self.entries.clear();
        self.entry_sigs.clear();
        self.cold_start = None;
        self.loops_aligned = false;
    }

    /// Where the code of the cold blocks (`set_cold_block`, and those only
    /// they lead to) starts, after all the rest, if there is any laid out so:
    /// for listings.
    pub fn cold_start(&self) -> Option<u32> {
        self.cold_start
    }

    /// Where each entry `Function::add_entry` added starts, in order, as an
    /// offset in the code.
    pub fn entries(&self) -> &[u32] {
        &self.entries
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    /// The bytes of native stack a call of the function takes (`Frame::size`).
    pub fn frame_size(&self) -> u32 {
        self.frame.size
    }

    /// The function's frame, for a walker of the stack.
    pub fn frame(&self) -> Frame {
        self.frame
    }

    /// The machine code. Calls of module functions hold zero as the callee's
    /// address until installed (`relocs`).
    pub fn code(&self) -> &[u8] {
        &self.code
    }

    pub fn size(&self) -> usize {
        self.code.len()
    }

    /// Where the code calls module functions.
    pub fn relocs(&self) -> &[Reloc] {
        &self.relocs
    }

    /// Where the code tests a link that is called directly (`is_linked`): the
    /// offset of a 5-byte jump to where it goes when the link is not set,
    /// which is a `nop` while it is.
    pub fn link_tests(&self) -> &[(u32, FuncId)] {
        &self.link_tests
    }

    /// Which bytes come from which source location, in order, covering the
    /// whole code.
    pub fn srclocs(&self) -> &[SrcSpan] {
        &self.srclocs
    }

    /// Byte ranges that are data, not instructions (jump tables), for a
    /// disassembler to skip.
    pub fn data_ranges(&self) -> &[(u32, u32)] {
        &self.data
    }

    /// For each `try_call`: the offset its call returns to, and the offset of
    /// its landing pad, in ascending order of return offset.
    pub fn landing_pads(&self) -> &[(u32, u32)] {
        &self.landing_pads
    }

    /// For each call of a function with an internal convention (`Internal`, `Pinned`): the offset it returns
    /// to, and the source location of the call, in ascending order of return
    /// offset. A front end that walks the
    /// native stack along the frame pointers finds by a frame's return address
    /// which call its caller is at.
    pub fn internal_calls(&self) -> &[(u32, SourceLoc)] {
        &self.internal_calls
    }
}

/// A compiler: IR in, `CompiledFunction`s out. Reusing one keeps its buffers.
pub struct Compiler {
    codegen: Codegen,
    verify: bool,
}

impl Default for Compiler {
    fn default() -> Compiler {
        Compiler::new()
    }
}

impl Compiler {
    pub fn new() -> Compiler {
        Compiler {
            codegen: Codegen::new(),
            verify: true,
        }
    }

    /// Which functions calls may reach directly, with a `call rel32` or `bl`
    /// (true at a `FuncId`'s index): those a module placing code near the host's
    /// (`Module::with_code_near`) finds within reach, as `Module::near_calls`
    /// gives them. Calls of the others load the address first. None by default.
    pub fn set_near_calls(&mut self, near: &[bool]) {
        self.codegen.set_near(near);
    }

    /// Whether functions are verified before they are compiled (on by default).
    /// Turning it off saves time when a front end is known to make correct IR;
    /// incorrect IR then gives incorrect code.
    pub fn set_verify(&mut self, on: bool) {
        self.verify = on;
    }

    /// Compiles `func` into `out`, reusing `out`'s buffers.
    pub fn compile_into(
        &mut self,
        func: &Function,
        out: &mut CompiledFunction,
    ) -> Result<(), Error> {
        if self.verify {
            crate::verify::verify(func).map_err(Error::Verify)?;
        }
        self.codegen.compile(func, out)
    }

    pub fn compile(&mut self, func: &Function) -> Result<CompiledFunction, Error> {
        let mut out = CompiledFunction::default();
        self.compile_into(func, &mut out)?;
        Ok(out)
    }
}
