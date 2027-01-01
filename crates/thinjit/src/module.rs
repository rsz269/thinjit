//! A module: the functions a program declares, compiled code for those it
//! defines, and the memory that code runs from.
//!
//! As in `cranelift-jit`: declare functions (`declare_function`, or
//! `declare_extern` for a function at a known address), define them from IR
//! (`define_function`, or `install` for code a `Compiler` made, possibly on
//! another thread), then `finalize` to copy the code into executable memory,
//! after which `get_function` gives each function's address.
//!
//! Every function of the module has a cell holding its current address, and
//! calls to it go through the cell, so a function can be defined again (compiled
//! anew, say with better code) and callers pick up the new code at the next
//! `finalize`. Old code stays mapped until the module is dropped, since frames
//! may still be running in it.
//!
//! # Threads
//!
//! A `Module` is `Send` and `Sync`:
//! - it can be made on one thread and used on another;
//! - its finalized functions can be called from any number of threads at once,
//!   and `get_function` and `landing_pad` asked from any of them, through a
//!   shared reference;
//! - changing it (`declare_*`, `define_function`, `install`, `finalize`) takes
//!   `&mut`, so one thread at a time: put it behind a lock to change it from
//!   several.
//!
//! Compiling, the costly part, needs no module: `Compiler` and
//! `CompiledFunction` are `Send`, so any thread can compile, and the owner
//! installs. A redefinition reaches callers on other threads atomically: a
//! call reads the callee's cell once, and sees either the old code or the new,
//! whole. The new code is written to fresh memory and made executable before
//! the cell is set (a release store), and executable memory is never written
//! again, so no thread can run code that is being changed.
//!
//! # Near calls
//!
//! A call of an absolute address takes two instructions: on x86-64
//! `movabs rax, imm64` and `call rax`, on AArch64 a load of the address and
//! `blr`. A module made with `with_code_near` reserves address space within
//! 1 GiB (AArch64: 64 MiB) of an address in the host's code, and puts its code
//! there, as LuaJIT does. Calls of external functions that near to that
//! address are then one `call rel32` or `bl`, whose displacement `finalize`
//! fills in once it knows where the code goes. If no such space can be
//! reserved, the module works as one made with `new`. If it runs out later,
//! `finalize` fails on x86-64; on AArch64, where there is less of it, the code
//! goes elsewhere and its calls through stubs next to it.
//!
//! # Links
//!
//! A link (`declare_link`) is a function that stands for another, or for none
//! (`set_link`), as a runtime's function does whose code is compiled when it
//! proves worth it, and anew when that code proves wrong. Code tests it
//! (`is_linked`) and calls it as any function. In a module made with
//! `with_code_near` the call is one `call rel32` (`bl`) of the function it
//! stands for, and the test, right before a branch on it, a `nop`, or a jump
//! while the link is not set: `set_link` rewrites every such place. So **a module
//! with links may be changed only while no other thread runs its code** (the
//! thread that changes it may have frames in it). Elsewhere both read the
//! link's cell.
//!
//! Dropping the module unmaps all its code. No thread may be running it or
//! about to call it then; that is the owner's to ensure, as with any JIT.

use crate::Error;
use crate::arch::patch_call;
use crate::compiled::{CompiledFunction, Compiler, Frame, LOOP_ALIGN};
use crate::ir::{FuncId, Function, Signature};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Entries added to a function (`Function::add_entry`), by number: where each
/// starts, and what it takes and returns.
type Entries = Vec<(usize, Signature)>;

struct Decl {
    name: Cow<'static, str>,
    sig: Signature,
    kind: Kind,
    /// Where calls find the function's code.
    cell: Cell,
    /// Those of the finalized code.
    entries: Entries,
    /// For a link, the finalized code that tests it or calls it directly: the
    /// address of what is rewritten there.
    sites: Vec<(usize, Site)>,
}

/// Where a function's code is.
enum Cell {
    /// Of an external function, which stays where it is.
    Fixed(usize),
    /// Of one whose code comes later, or changes. Boxed, so that its address,
    /// which code reads it from, is stable.
    Kept(Box<AtomicUsize>),
}

impl Cell {
    fn load(&self, order: Ordering) -> usize {
        match self {
            Cell::Fixed(addr) => *addr,
            Cell::Kept(cell) => cell.load(order),
        }
    }

    fn kept(&self) -> &AtomicUsize {
        match self {
            Cell::Fixed(_) => unreachable!("an external function's code does not move"),
            Cell::Kept(cell) => cell,
        }
    }
}

/// What `Module::set_link` rewrites in code.
#[derive(Clone, Copy)]
enum Site {
    /// The displacement of a `call rel32`; on AArch64 a `bl`.
    Call,
    /// A test: the displacement its `jmp rel32` has while the link is not set;
    /// on AArch64 the `b` itself.
    Test([u8; 4]),
}

impl Site {
    /// Whether what is at `at` can be made `target`'s (0: not set).
    fn reaches(self, at: usize, target: usize) -> bool {
        target == 0 || matches!(self, Site::Test(_)) || call_reaches(at, target)
    }

    /// The bytes to write at `at` while the link is `target`'s (0: not set).
    fn bytes(self, at: usize, target: usize) -> ([u8; 5], usize) {
        match self {
            Site::Call => {
                // Not called while it is not set: it may stay as it was.
                let [a, b, c, d] = near_call(at, target);
                ([a, b, c, d, 0], 4)
            }
            Site::Test([a, b, c, d]) if target == 0 => match cfg!(target_arch = "x86_64") {
                true => ([0xe9, a, b, c, d], 5),
                false => ([a, b, c, d, 0], 4),
            },
            Site::Test(_) => {
                let mut bytes = [0; 5];
                bytes[..NOP.len()].copy_from_slice(NOP);
                (bytes, NOP.len())
            }
        }
    }

    /// The test in `code` at `at`, as compiled: a jump.
    fn test(code: &[u8], at: usize) -> Site {
        let at = at + usize::from(cfg!(target_arch = "x86_64"));
        Site::Test(code[at..at + 4].try_into().expect("four bytes"))
    }
}

/// What a test of a link is while the link is set: a `nop` of 5 bytes, or of 4
/// on AArch64.
const NOP: &[u8] = if cfg!(target_arch = "x86_64") {
    &[0x0f, 0x1f, 0x44, 0x00, 0x00]
} else {
    &[0x1f, 0x20, 0x03, 0xd5]
};

/// Whether a near call whose displacement (on AArch64, whose `bl`) is at `at`
/// reaches `target`.
fn call_reaches(at: usize, target: usize) -> bool {
    target.abs_diff(at) < 2 * WINDOW - 8 && (cfg!(target_arch = "x86_64") || (target | at) & 3 == 0)
}

fn out_of_reach() -> Error {
    Error::Memory(std::io::Error::other(
        "a link's target is out of reach of a direct call",
    ))
}

/// The displacement at `at` of a `call rel32` of `target`; on AArch64 the `bl`
/// at `at`.
fn near_call(at: usize, target: usize) -> [u8; 4] {
    match cfg!(target_arch = "x86_64") {
        true => (target as i64 - (at as i64 + 4)) as i32,
        false => 0x9400_0000u32 as i32 | (target.wrapping_sub(at) as i64 >> 2) as i32 & 0x3ff_ffff,
    }
    .to_le_bytes()
}

#[derive(PartialEq, Eq)]
enum Kind {
    Local,
    Extern,
    /// `declare_link`.
    Link,
}

pub struct Module {
    decls: Vec<Decl>,
    compiler: Compiler,
    /// What `define_function` compiled last, kept to reuse its buffers.
    compiled: CompiledFunction,
    /// Code installed but not yet in executable memory, and where each
    /// function's and its added entries start in it.
    pending: Vec<u8>,
    pending_funcs: Vec<(FuncId, usize, Entries)>,
    /// Landing pads of pending code: return address and pad, as offsets in
    /// `pending`.
    pending_pads: Vec<(usize, usize)>,
    /// Every finalized landing pad: return address to pad address.
    pads: BTreeMap<usize, usize>,
    /// The functions of pending code: where each starts and ends, as offsets in
    /// it, and its frame's size.
    pending_frames: Vec<(usize, usize, Frame)>,
    /// The finalized ones, with the addresses, in the order of `finalize`.
    frames: Vec<(usize, usize, Frame)>,
    /// By the address that the code of each `finalize` starts at, which of
    /// `frames` are in it: they are in the order of their addresses.
    frame_runs: BTreeMap<usize, Range<usize>>,
    /// What Windows is told of pending code, and was told of finalized code, for
    /// unwinding. (Before the memory of the code, so as to be dropped first.)
    #[cfg(all(windows, target_arch = "x86_64"))]
    pending_unwind: crate::unwind::Pending,
    #[cfg(all(windows, target_arch = "x86_64"))]
    tables: Vec<crate::unwind::Table>,
    regions: Vec<Region>,
    /// Address space near the host's code (`with_code_near`), if reserved.
    near: Option<Near>,
    /// For each declared function, whether calls reach it directly
    /// (`near_calls`).
    near_ids: Vec<bool>,
    /// The near calls in `pending`: where each displacement is, and the
    /// address it is to reach.
    pending_near: Vec<(usize, usize)>,
    /// Where `pending` tests links or calls them directly.
    pending_links: Vec<(FuncId, usize, Site)>,
}

impl Default for Module {
    fn default() -> Module {
        Module::new()
    }
}

impl Module {
    pub fn new() -> Module {
        Module {
            decls: Vec::new(),
            compiler: Compiler::new(),
            compiled: CompiledFunction::default(),
            pending: Vec::new(),
            pending_funcs: Vec::new(),
            pending_pads: Vec::new(),
            pads: BTreeMap::new(),
            pending_frames: Vec::new(),
            frames: Vec::new(),
            frame_runs: BTreeMap::new(),
            #[cfg(all(windows, target_arch = "x86_64"))]
            pending_unwind: Default::default(),
            #[cfg(all(windows, target_arch = "x86_64"))]
            tables: Vec::new(),
            regions: Vec::new(),
            near: None,
            near_ids: Vec::new(),
            pending_near: Vec::new(),
            pending_links: Vec::new(),
        }
    }

    /// A module whose code goes within 1 GiB of `anchor` (64 MiB on AArch64),
    /// an address in the host's code, so that calls of external functions also
    /// that near to it are direct (`call rel32`, `bl`; see "Near calls" above).
    /// When no address space can be reserved there, the same as `new`.
    pub fn with_code_near(anchor: *const u8) -> Module {
        let mut m = Module::new();
        m.near = Near::new(anchor as usize);
        m
    }

    /// For each declared function, by its index: whether calls reach it
    /// directly. For a host that compiles with a `Compiler` of its own and
    /// installs the result (`Compiler::set_near_calls`).
    pub fn near_calls(&self) -> &[bool] {
        &self.near_ids
    }

    /// Whether `define_function` verifies functions first (on by default).
    /// Turning it off saves time when a front end is known to make correct IR;
    /// incorrect IR then gives incorrect code.
    pub fn set_verify(&mut self, on: bool) {
        self.compiler.set_verify(on);
    }

    /// Declares a function to be defined in this module.
    pub fn declare_function(&mut self, name: &str, sig: Signature) -> FuncId {
        self.declare(
            name.to_string().into(),
            sig,
            Kind::Local,
            unresolved as *const () as usize,
        )
    }

    /// Declares a function that exists at `addr`, with the C calling convention.
    pub fn declare_extern(
        &mut self,
        name: impl Into<Cow<'static, str>>,
        sig: Signature,
        addr: *const u8,
    ) -> FuncId {
        self.declare(name.into(), sig, Kind::Extern, addr as usize)
    }

    /// Declares a link, which stands for no function until `set_link`: code may
    /// test whether it is set (`is_linked`), and must call it only if it is.
    pub fn declare_link(&mut self, name: &str, sig: Signature) -> FuncId {
        self.declare(name.to_string().into(), sig, Kind::Link, 0)
    }

    /// Has link `link` stand for `target`, a finalized function of this module
    /// with the same signature, or for none. Code that is running goes on, and
    /// its next call of the link finds the new function. No other thread may
    /// be running the module's code (see "Links" above).
    ///
    /// The link stands for the code `target` has now: if `target` is defined
    /// again, the link still goes to the old code until this is called again.
    /// When this fails, the link is as it was.
    pub fn set_link(&mut self, link: FuncId, target: Option<FuncId>) -> Result<(), Error> {
        let l = self.link(link)?;
        let to = match target {
            Some(id) => {
                let Some(d) = self.decls.get(id.index()) else {
                    return Err(Error::Define(format!(
                        "{} cannot link to {id}, which was not declared in this module",
                        l.name
                    )));
                };
                let same = d.kind == Kind::Local && d.sig == l.sig;
                let Some(at) = self.get_function(id).filter(|_| same) else {
                    return Err(Error::Define(format!(
                        "{} cannot link to {}: that is not a finalized function with its signature",
                        l.name, d.name
                    )));
                };
                at as usize
            }
            None => 0,
        };
        self.point(link, to)
    }

    /// Has link `link` stand for the entry numbered `entry`, from 0, of those
    /// `Function::add_entry` added to `target`, a finalized function of this
    /// module; the entry has the link's signature. As `set_link` otherwise.
    pub fn set_link_to_entry(
        &mut self,
        link: FuncId,
        target: FuncId,
        entry: usize,
    ) -> Result<(), Error> {
        let l = self.link(link)?;
        let entries = self.decls.get(target.index()).map(|d| &d.entries[..]);
        let found = entries.unwrap_or_default().get(entry);
        let Some(&(to, _)) = found.filter(|(_, sig)| *sig == l.sig) else {
            return Err(Error::Define(format!(
                "{} cannot link to entry {entry} of {target}: that is not an added entry, \
                 with its signature, of a finalized function",
                l.name
            )));
        };
        self.point(link, to)
    }

    /// The declaration of link `id`.
    fn link(&self, id: FuncId) -> Result<&Decl, Error> {
        let decl = self.decls.get(id.index()).filter(|l| l.kind == Kind::Link);
        decl.ok_or_else(|| Error::Define(format!("{id} is not a link of this module")))
    }

    /// Has link `link` stand for the code at `to`, or for none (0).
    fn point(&mut self, link: FuncId, to: usize) -> Result<(), Error> {
        let decl = &mut self.decls[link.index()];
        let from = decl.cell.load(Ordering::Relaxed);
        if to == from {
            return Ok(());
        }
        if !decl.sites.iter().all(|&(at, site)| site.reaches(at, to)) {
            return Err(out_of_reach());
        }
        if let Err(e) = rewrite(&mut decl.sites, to) {
            // What was rewritten goes back, as far as that can be done.
            let _ = rewrite(&mut decl.sites, from);
            return Err(Error::Memory(e));
        }
        decl.cell.kept().store(to, Ordering::Release);
        Ok(())
    }

    fn declare(
        &mut self,
        name: Cow<'static, str>,
        sig: Signature,
        kind: Kind,
        addr: usize,
    ) -> FuncId {
        let near = self.near.as_ref().is_some_and(|n| match kind {
            Kind::Extern => n.reaches(addr),
            Kind::Link => true,
            Kind::Local => false,
        });
        self.near_ids.push(near);
        let cell = match kind {
            Kind::Extern => Cell::Fixed(addr),
            Kind::Local | Kind::Link => Cell::Kept(Box::new(AtomicUsize::new(addr))),
        };
        self.decls.push(Decl {
            name,
            sig,
            kind,
            cell,
            entries: Vec::new(),
            sites: Vec::new(),
        });
        FuncId::new(self.decls.len() - 1)
    }

    pub fn signature(&self, id: FuncId) -> &Signature {
        &self.decls[id.index()].sig
    }

    pub fn name(&self, id: FuncId) -> &str {
        &self.decls[id.index()].name
    }

    /// Imports function `id` into `func`, for `call`.
    pub fn declare_func_in_func(&self, id: FuncId, func: &mut Function) -> crate::ir::FuncRef {
        func.import_function(id, self.signature(id).clone())
    }

    /// Compiles `func` and installs it as the code of `id`; it runs once
    /// `finalize` is called. Gives the compiled function, for its size and for
    /// listings, until the next definition.
    pub fn define_function(
        &mut self,
        id: FuncId,
        func: &Function,
    ) -> Result<&CompiledFunction, Error> {
        let mut compiled = std::mem::take(&mut self.compiled);
        self.compiler.set_near_calls(&self.near_ids);
        let result = self
            .compiler
            .compile_into(func, &mut compiled)
            .and_then(|()| self.install(id, &compiled));
        self.compiled = compiled;
        result.map(|()| &self.compiled)
    }

    /// Installs code a `Compiler` made as the code of `id`, patching its calls;
    /// it runs once `finalize` is called.
    pub fn install(&mut self, id: FuncId, compiled: &CompiledFunction) -> Result<(), Error> {
        let decl = self
            .decls
            .get(id.index())
            .ok_or_else(|| Error::Define(format!("{id} was not declared in this module")))?;
        if decl.kind != Kind::Local {
            return Err(Error::Define(format!(
                "{} is external, or a link: it cannot be defined",
                decl.name
            )));
        }
        if compiled.code.is_empty() {
            return Err(Error::Define(format!(
                "%{} has no code to install",
                compiled.name
            )));
        }
        if decl.sig != compiled.signature {
            return Err(Error::Define(format!(
                "%{}'s signature {:?} differs from {}'s declaration {:?}",
                compiled.name, compiled.signature, decl.name, decl.sig
            )));
        }
        for r in &compiled.relocs {
            if r.func.index() >= self.decls.len() {
                return Err(Error::Define(format!(
                    "%{} calls {}, which was not declared in this module",
                    compiled.name, r.func
                )));
            }
            if r.near && !self.near_ids[r.func.index()] {
                return Err(Error::Define(format!(
                    "%{} calls {} directly, but this module cannot put code within reach of it \
                     (compile with `Compiler::set_near_calls(module.near_calls())`)",
                    compiled.name,
                    self.decls[r.func.index()].name
                )));
            }
        }
        let tested = compiled.link_tests.iter().map(|(_, f)| f);
        for f in tested.chain(&compiled.links_read) {
            if (self.decls.get(f.index())).is_none_or(|d| d.kind != Kind::Link) {
                return Err(Error::Define(format!(
                    "%{} tests whether {f} is linked, which is not a link of this module",
                    compiled.name
                )));
            }
        }
        if let Some((_, f)) = (compiled.link_tests.iter())
            .find(|(_, f)| !self.near_ids.get(f.index()).copied().unwrap_or(false))
        {
            return Err(Error::Define(format!(
                "%{} tests {f} directly, which is not a link of this module near its code",
                compiled.name
            )));
        }
        for (callee, sig) in compiled.callees.iter() {
            let Some(cdecl) = self.decls.get(callee.index()) else {
                return Err(Error::Define(format!(
                    "%{} calls {callee}, which was not declared in this module",
                    compiled.name
                )));
            };
            if cdecl.sig != *sig {
                return Err(Error::Define(format!(
                    "%{} calls {} with signature {sig:?}, which differs from its declaration {:?}",
                    compiled.name, cdecl.name, cdecl.sig
                )));
            }
        }
        // Functions start 16-byte aligned, or as their loops need.
        let align = if compiled.loops_aligned {
            LOOP_ALIGN
        } else {
            16
        };
        let start = self.pending.len().next_multiple_of(align);
        self.pending.resize(start, 0xcc);
        let entries = compiled.entries.iter().zip(&compiled.entry_sigs);
        let entries = entries.map(|(&at, sig)| (start + at as usize, sig.clone()));
        self.pending_funcs.push((id, start, entries.collect()));
        self.pending.extend_from_slice(&compiled.code);
        let end = self.pending.len();
        self.pending_frames.push((start, end, compiled.frame));
        #[cfg(all(windows, target_arch = "x86_64"))]
        self.pending_unwind.add(start, end, &compiled.prologue);
        let mut pending = std::mem::take(&mut self.pending);
        let mut near = std::mem::take(&mut self.pending_near);
        self.relocate(compiled, &mut pending[start..], |offset, callee| {
            // (A link's call is `pending_links`'.)
            if callee.kind != Kind::Link {
                near.push((start + offset, callee.cell.load(Ordering::Relaxed)));
            }
        });
        self.pending = pending;
        self.pending_near = near;
        for r in compiled.relocs.iter().filter(|r| r.near) {
            if self.decls[r.func.index()].kind == Kind::Link {
                let at = start + r.offset as usize;
                self.pending_links.push((r.func, at, Site::Call));
            }
        }
        for &(offset, id) in &compiled.link_tests {
            let at = start + offset as usize;
            let site = Site::test(&self.pending, at);
            self.pending_links.push((id, at, site));
        }
        for &(ret, pad) in &compiled.landing_pads {
            self.pending_pads
                .push((start + ret as usize, start + pad as usize));
        }
        Ok(())
    }

    /// Makes the code of every function installed since the last call
    /// executable, and points calls at it. When this fails, none of that code
    /// is: it is dropped, and its functions are as before they were defined.
    pub fn finalize(&mut self) -> Result<(), Error> {
        if self.pending_funcs.is_empty() {
            return Ok(());
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        self.pending_unwind.append_to(&mut self.pending);
        let placed = self.place_pending();
        #[cfg(all(windows, target_arch = "x86_64"))]
        let placed = placed.and_then(|base| {
            let table = self.pending_unwind.register(base).map_err(Error::Memory)?;
            self.tables.push(table);
            Ok(base)
        });
        let base = match placed {
            Ok(base) => base,
            Err(e) => {
                self.clear_pending();
                return Err(e);
            }
        };
        for &(ret, pad) in &self.pending_pads {
            self.pads.insert(base + ret, base + pad);
        }
        let first = self.frames.len();
        let frames = self.pending_frames.drain(..);
        (self.frames).extend(frames.map(|(start, end, frame)| (base + start, base + end, frame)));
        self.frame_runs.insert(base, first..self.frames.len());
        for (id, offset, site) in self.pending_links.drain(..) {
            self.decls[id.index()].sites.push((base + offset, site));
        }
        // Published last, with release stores: a thread that sees the new
        // address sees the code behind it.
        for (id, offset, mut entries) in self.pending_funcs.drain(..) {
            entries.iter_mut().for_each(|e| e.0 += base);
            let decl = &mut self.decls[id.index()];
            decl.entries = entries;
            decl.cell.kept().store(base + offset, Ordering::Release);
        }
        self.clear_pending();
        Ok(())
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_funcs.clear();
        self.pending_pads.clear();
        self.pending_frames.clear();
        #[cfg(all(windows, target_arch = "x86_64"))]
        self.pending_unwind.clear();
        self.pending_near.clear();
        self.pending_links.clear();
    }

    /// Puts the pending code in executable memory; gives its address.
    fn place_pending(&mut self) -> Result<usize, Error> {
        let len = self.pending.len().div_ceil(page_size()) * page_size();
        if let Some(near) = &mut self.near
            && let Some(ptr) = near.take(len)
        {
            let base = ptr as usize;
            // A link may stand for a function that found no room near.
            let target = |id: FuncId| self.decls[id.index()].cell.load(Ordering::Relaxed);
            let reached = (self.pending_links.iter())
                .all(|&(id, offset, site)| site.reaches(base + offset, target(id)));
            if reached {
                for &(id, offset, site) in &self.pending_links {
                    let (bytes, n) = site.bytes(base + offset, target(id));
                    self.pending[offset..offset + n].copy_from_slice(&bytes[..n]);
                }
                for &(offset, target) in &self.pending_near {
                    patch_near_call(&mut self.pending, offset, base, target)
                        .expect("code near the anchor reaches what is near it");
                }
                commit(ptr, len, &self.pending).map_err(Error::Memory)?;
                return Ok(base);
            }
            near.give_back(len);
            if cfg!(target_arch = "x86_64") {
                return Err(out_of_reach());
            }
        }
        self.reach_from_afar()?;
        let region = Region::new(&self.pending).map_err(Error::Memory)?;
        let base = region.ptr as usize;
        self.regions.push(region);
        Ok(base)
    }

    /// Readies pending code that calls functions directly, or tests links so,
    /// to go where there is room, as none is left near the host's code.
    #[cfg(target_arch = "x86_64")]
    fn reach_from_afar(&mut self) -> Result<(), Error> {
        if self.pending_near.is_empty() && self.pending_links.is_empty() {
            return Ok(());
        }
        Err(Error::Memory(std::io::Error::other(
            "no address space is left within reach of the host's code \
             for code that calls it directly",
        )))
    }

    /// Readies pending code that calls functions directly, or tests links so,
    /// to go where there is room, as none is left near the host's code (there
    /// is little that a `bl` reaches): its calls go to stubs added after it,
    /// which jump on to the address they hold, or a link's cell does.
    #[cfg(target_arch = "aarch64")]
    fn reach_from_afar(&mut self) -> Result<(), Error> {
        let mut stubs: Vec<((usize, bool), usize)> = Vec::new();
        let code = &mut self.pending;
        let mut call = |code: &mut Vec<u8>, offset: usize, to: (usize, bool)| {
            let known = stubs.iter().find(|s| s.0 == to).map(|s| s.1);
            let at = known.unwrap_or_else(|| {
                code.resize(code.len().next_multiple_of(8), 0);
                let at = code.len();
                // `ldr x16, 1f; ldar x16, [x16] | nop; br x16; nop; 1: .quad`
                let read = if to.1 { 0xc8df_fe10 } else { 0xd503_201f };
                for word in [0x5800_0090u32, read, 0xd61f_0200, 0xd503_201f] {
                    code.extend_from_slice(&word.to_le_bytes());
                }
                code.extend_from_slice(&to.0.to_le_bytes());
                stubs.push((to, at));
                at
            });
            patch_near_call(code, offset, 0, at).ok_or_else(|| {
                Error::Memory(std::io::Error::other(
                    "more code at once than a `bl` reaches",
                ))
            })
        };
        for &(offset, target) in &self.pending_near {
            call(code, offset, (target, false))?;
        }
        for &(id, offset, site) in &self.pending_links {
            let cell = &self.decls[id.index()].cell;
            match site {
                Site::Call => {
                    let cell = cell.kept() as *const AtomicUsize as usize;
                    call(code, offset, (cell, true))?;
                }
                Site::Test(_) => {
                    let (bytes, n) = site.bytes(0, cell.load(Ordering::Relaxed));
                    code[offset..offset + n].copy_from_slice(&bytes[..n]);
                }
            }
        }
        (self.pending_links).retain(|(_, _, site)| matches!(site, Site::Test(_)));
        Ok(())
    }

    /// The code of `compiled` as it runs at `base`, where it was installed
    /// (`get_function`): each call of a function of the module through its
    /// cell (`call [rax]`), each of an external function with its address
    /// (`call rax`) or, if near, by its displacement (`call rel32`). For
    /// listings; its tests of links as they are while the links are set. Panics
    /// if a callee is not declared in this module.
    pub fn relocated(&self, compiled: &CompiledFunction, base: usize) -> Vec<u8> {
        let mut code = compiled.code.clone();
        let mut near = Vec::new();
        self.relocate(compiled, &mut code, |offset, callee| {
            near.push((offset, callee.cell.load(Ordering::Relaxed)))
        });
        for &(offset, _) in &compiled.link_tests {
            let at = offset as usize;
            code[at..at + NOP.len()].copy_from_slice(NOP);
        }
        for (offset, target) in near {
            // Out of reach only if `base` is not where the code was installed.
            let _ = patch_near_call(&mut code, offset, base, target);
        }
        code
    }

    /// Writes the callees' addresses into `code`, a copy of `compiled`'s, and
    /// gives each near call's offset and callee to `near`, to be filled in
    /// once the code's address is known.
    fn relocate(
        &self,
        compiled: &CompiledFunction,
        code: &mut [u8],
        mut near: impl FnMut(usize, &Decl),
    ) {
        for r in &compiled.relocs {
            let callee = &self.decls[r.func.index()];
            if r.near {
                near(r.offset as usize, callee);
                continue;
            }
            let (target, is_extern) = match callee.kind {
                Kind::Extern => (callee.cell.load(Ordering::Relaxed), true),
                Kind::Local | Kind::Link => {
                    (callee.cell.kept() as *const AtomicUsize as usize, false)
                }
            };
            patch_call(code, r.offset as usize, target, is_extern);
        }
    }

    /// The address of a finalized function, of an external one, or of what a link
    /// stands for; `None` if it has not been finalized, or the link is not set.
    pub fn get_function(&self, id: FuncId) -> Option<*const u8> {
        let addr = self.decls[id.index()].cell.load(Ordering::Acquire);
        (addr != 0 && addr != unresolved as *const () as usize).then_some(addr as *const u8)
    }
}

impl Module {
    /// Where to resume when unwinding to the frame that a call returning to
    /// `return_address` belongs to, if that call is a `try_call` of finalized
    /// code: the address of its landing pad.
    ///
    /// The unwinder walks from return address to return address: that of the
    /// caller, if it is compiled code, is kept `size` bytes above the callee's,
    /// with `size` from the caller's `Frame` (`frame_at` the callee's return
    /// address), and a function's frame pointer (`get_frame_pointer`) is
    /// `return_at` bytes under where its return address is. To resume at a pad
    /// found for a return address, it sets `rbp` (`x29`) to the frame pointer
    /// of the caller that has the pad and jumps to it. The pad sets `rsp`
    /// itself; every other register is clobbered.
    pub fn landing_pad(&self, return_address: usize) -> Option<usize> {
        self.pads.get(&return_address).copied()
    }

    /// The frame of the finalized function whose code `address`, a return
    /// address say, is in; `None` if it is in none.
    pub fn frame_at(&self, address: usize) -> Option<Frame> {
        let (_, run) = self.frame_runs.range(..=address).next_back()?;
        let run = &self.frames[run.clone()];
        let k = run.partition_point(|&(start, ..)| start <= address);
        let (_, end, frame) = run[k.checked_sub(1)?];
        (address < end).then_some(frame)
    }
}

crate::system_v! {
    /// Where calls to a declared function go until its code is finalized.
    extern "C" fn unresolved() -> ! {
        eprintln!("thinjit: called a function that was declared but whose code was not finalized");
        std::process::abort()
    }
}

/// Executable memory holding a batch of functions, unmapped on drop.
struct Region {
    ptr: *mut u8,
    /// Unused on Windows, where `VirtualFree` releases the whole allocation.
    #[cfg_attr(windows, allow(dead_code))]
    len: usize,
}

#[cfg(unix)]
impl Region {
    fn new(code: &[u8]) -> std::io::Result<Region> {
        let len = code.len().div_ceil(page_size()) * page_size();
        // SAFETY: an anonymous private mapping of fresh memory; nothing aliases it.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        let ptr = ptr as *mut u8;
        // SAFETY: `ptr` is `len >= code.len()` writable bytes, just mapped.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), ptr, code.len()) };
        // SAFETY: the mapping is ours; from now on it is only executed.
        if unsafe { libc::mprotect(ptr.cast(), len, libc::PROT_READ | libc::PROT_EXEC) } != 0 {
            let e = std::io::Error::last_os_error();
            // SAFETY: unmapping what was just mapped.
            unsafe { libc::munmap(ptr.cast(), len) };
            return Err(e);
        }
        #[cfg(target_arch = "aarch64")]
        flush_icache(ptr, code.len());
        Ok(Region { ptr, len })
    }
}

#[cfg(windows)]
pub(crate) mod win {
    pub const MEM_COMMIT: u32 = 0x1000;
    pub const MEM_RESERVE: u32 = 0x2000;
    pub const MEM_RELEASE: u32 = 0x8000;
    pub const PAGE_NOACCESS: u32 = 0x01;
    pub const PAGE_READWRITE: u32 = 0x04;
    pub const PAGE_EXECUTE_READ: u32 = 0x20;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn VirtualAlloc(addr: *mut u8, size: usize, kind: u32, protect: u32) -> *mut u8;
        pub fn VirtualProtect(addr: *mut u8, size: usize, protect: u32, old: *mut u32) -> i32;
        pub fn VirtualFree(addr: *mut u8, size: usize, kind: u32) -> i32;
        pub fn GetCurrentProcess() -> *mut u8;
        pub fn FlushInstructionCache(process: *mut u8, addr: *const u8, size: usize) -> i32;
        #[cfg(target_arch = "x86_64")]
        pub fn RtlAddFunctionTable(table: *const RuntimeFunction, count: u32, base: u64) -> u8;
        #[cfg(target_arch = "x86_64")]
        pub fn RtlDeleteFunctionTable(table: *const RuntimeFunction) -> u8;
    }

    /// `RUNTIME_FUNCTION`: where a function starts and ends and where its
    /// `UNWIND_INFO` is, from the base its table was added with.
    #[cfg(target_arch = "x86_64")]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct RuntimeFunction {
        pub start: u32,
        pub end: u32,
        pub info: u32,
    }
}

#[cfg(windows)]
impl Region {
    fn new(code: &[u8]) -> std::io::Result<Region> {
        let len = code.len().div_ceil(page_size()) * page_size();
        // SAFETY: fresh read-write pages; nothing aliases them.
        let ptr = unsafe {
            win::VirtualAlloc(
                std::ptr::null_mut(),
                len,
                win::MEM_COMMIT | win::MEM_RESERVE,
                win::PAGE_READWRITE,
            )
        };
        if ptr.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `ptr` is `len >= code.len()` writable bytes, just allocated.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), ptr, code.len()) };
        let mut old = 0;
        // SAFETY: the pages are ours; from now on they are only executed.
        if unsafe { win::VirtualProtect(ptr, len, win::PAGE_EXECUTE_READ, &mut old) } == 0 {
            let e = std::io::Error::last_os_error();
            // SAFETY: releasing what was just allocated.
            unsafe { win::VirtualFree(ptr, 0, win::MEM_RELEASE) };
            return Err(e);
        }
        // SAFETY: `[ptr, ptr + len)` is ours, just written.
        unsafe { win::FlushInstructionCache(win::GetCurrentProcess(), ptr, len) };
        Ok(Region { ptr, len })
    }
}

// SAFETY: a region is memory the module owns and nothing writes once it is
// made: any thread may run the code in it, and it may be unmapped from any
// thread (when the module, which owns it, is dropped).
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: the memory was allocated by `Region::new`, and the module,
        // which owns it, is going away with every function it holds.
        #[cfg(unix)]
        unsafe {
            libc::munmap(self.ptr.cast(), self.len)
        };
        #[cfg(windows)]
        unsafe {
            win::VirtualFree(self.ptr, 0, win::MEM_RELEASE)
        };
    }
}

#[cfg(unix)]
fn page_size() -> usize {
    // SAFETY: `sysconf` has no preconditions.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

#[cfg(windows)]
fn page_size() -> usize {
    4096
}

/// Fills in a near call (`call rel32`, or `bl`) whose displacement is at
/// `offset`, in code that runs at `base`. `None` if `target` is out of its
/// reach.
fn patch_near_call(code: &mut [u8], offset: usize, base: usize, target: usize) -> Option<()> {
    let at = base + offset;
    if !call_reaches(at, target) {
        return None;
    }
    code[offset..offset + 4].copy_from_slice(&near_call(at, target));
    Some(())
}

/// Code goes within this distance of the anchor (`Module::with_code_near`),
/// and calls reach directly the functions within this distance of it, less a
/// page: two such addresses are less than 2 GiB apart, the reach of a
/// `call rel32`, or on AArch64 128 MiB, that of a `bl`.
const WINDOW: usize = if cfg!(target_arch = "x86_64") {
    1 << 30
} else {
    64 << 20
};

/// Address space is reserved near the anchor this much at a time, at
/// addresses that are multiples of it.
const CHUNK: usize = WINDOW / 16;

/// The alignment of a random address to reserve at: Windows reserves address
/// space in units of 64 KiB.
const ALIGN: usize = 64 << 10;

/// A random number, different in each process and at each call.
fn random_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_usize(&h as *const _ as usize);
    h.finish() | 1
}

/// Address space reserved near the host's code, inaccessible until code is
/// written to it (`commit`), handed out a page at a time and never reused.
struct Near {
    anchor: usize,
    /// Each reserved range: its start, length, and how much of it is used.
    chunks: Vec<(*mut u8, usize, usize)>,
    /// No more can be reserved, not even a chunk of the usual size.
    full: bool,
}

impl Near {
    /// Reserves the first chunk; `None` if none can be had near `anchor`.
    fn new(anchor: usize) -> Option<Near> {
        let mut near = Near {
            anchor,
            chunks: Vec::new(),
            full: false,
        };
        near.grow(CHUNK)?;
        Some(near)
    }

    /// Whether code near the anchor reaches `target` with a `call rel32`.
    fn reaches(&self, target: usize) -> bool {
        target.abs_diff(self.anchor) < WINDOW - 4096
    }

    /// `len` bytes, a whole number of pages, of reserved memory near the
    /// anchor; `None` if no more can be reserved there.
    fn take(&mut self, len: usize) -> Option<*mut u8> {
        let room = (self.chunks.last()).is_some_and(|&(_, size, used)| size - used >= len);
        if !room {
            if len >= 2 * WINDOW {
                return None;
            }
            if self.full {
                return None;
            }
            if self.grow(len).is_none() {
                // There may be room for less.
                self.full = len <= CHUNK;
                return None;
            }
        }
        let (start, _, used) = self.chunks.last_mut().expect("a chunk was reserved");
        // Within the chunk: `used + len <= size`.
        let ptr = start.wrapping_add(*used);
        *used += len;
        Some(ptr)
    }

    /// Gives back the `len` bytes that `take` gave last, if nothing was written
    /// to them.
    fn give_back(&mut self, len: usize) {
        let (.., used) = self.chunks.last_mut().expect("the chunk they are in");
        *used -= len;
    }

    /// Reserves a chunk of at least `len` bytes within the window. Tries
    /// random addresses in it first, as LuaJIT does, so that the code's
    /// address stays random (and not a fixed distance from the host's code),
    /// then every multiple of `CHUNK` in it from the ends inward, below the
    /// anchor first: the host's `brk` heap grows up from just above its code.
    fn grow(&mut self, len: usize) -> Option<()> {
        let len = len.checked_next_multiple_of(CHUNK)?;
        if len >= 2 * WINDOW || 2 * WINDOW - len < ALIGN {
            return None;
        }
        let span = (2 * WINDOW - len) / ALIGN;
        let lowest = self.anchor.saturating_sub(WINDOW).next_multiple_of(ALIGN);
        let mut random = random_seed();
        let random = (0..32).filter_map(|_| {
            // xorshift64
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            lowest.checked_add((random % span as u64) as usize * ALIGN)
        });
        let base = self.anchor & !(CHUNK - 1);
        let below = (1..16).rev().filter_map(|k| base.checked_sub(k * CHUNK));
        let above = (1..16).rev().filter_map(|k| base.checked_add(k * CHUNK));
        for hint in random.chain(below).chain(above) {
            let Some(ptr) = reserve(hint, len) else {
                continue;
            };
            let start = ptr as usize;
            if start.abs_diff(self.anchor) <= WINDOW
                && start
                    .checked_add(len)
                    .is_some_and(|end| end.abs_diff(self.anchor) <= WINDOW)
            {
                self.chunks.push((ptr, len, 0));
                return Some(());
            }
            // SAFETY: just reserved, and not handed out.
            unsafe { release(ptr, len) };
        }
        None
    }
}

// SAFETY: as for `Region`: the module owns the address space, and code in it
// is written only as `Module::set_link` says.
unsafe impl Send for Near {}
unsafe impl Sync for Near {}

impl Drop for Near {
    fn drop(&mut self) {
        for &(ptr, len, _) in &self.chunks {
            // SAFETY: reserved by `grow`, and the module, which owns it, is
            // going away with every function in it.
            unsafe { release(ptr, len) };
        }
    }
}

/// Reserves `len` bytes of address space, inaccessible, at `hint` if it is
/// free, otherwise where the system puts it (on Windows, nowhere).
// FIXME: on macOS (26 and 27, Apple Silicon) `Near::grow` gets nothing within
// the window this way, for a reason not known yet. `Module::with_code_near` is
// then the same as `new`: calls go through addresses, and three tests in
// `run.rs` fail: `near_calls`, `near_calls_need_a_module_near_their_targets`
// and `links_stand_for_what_they_were_last_set_to`. At times a fourth does,
// `near_code_past_all_that_is_near`: it takes code once far to stay far, but
// the system may put some near by chance. Seen 2026-12-22.
#[cfg(unix)]
fn reserve(hint: usize, len: usize) -> Option<*mut u8> {
    // SAFETY: an anonymous mapping, not fixed: it replaces nothing.
    let ptr = unsafe {
        libc::mmap(
            hint as *mut libc::c_void,
            len,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    (ptr != libc::MAP_FAILED).then_some(ptr.cast())
}

#[cfg(windows)]
fn reserve(hint: usize, len: usize) -> Option<*mut u8> {
    // SAFETY: reserving address space allocates nothing and aliases nothing.
    let ptr =
        unsafe { win::VirtualAlloc(hint as *mut u8, len, win::MEM_RESERVE, win::PAGE_NOACCESS) };
    (!ptr.is_null()).then_some(ptr)
}

/// Gives back what `reserve` reserved.
///
/// # Safety
///
/// `[ptr, ptr + len)` is one whole reservation, and nothing runs in it.
unsafe fn release(ptr: *mut u8, len: usize) {
    // SAFETY: the caller's.
    #[cfg(unix)]
    unsafe {
        libc::munmap(ptr.cast(), len)
    };
    #[cfg(windows)]
    {
        let _ = len;
        // SAFETY: the caller's.
        unsafe { win::VirtualFree(ptr, 0, win::MEM_RELEASE) };
    }
}

/// What the pages made writable at once never cross, for `site_run`: on Windows
/// the start of a reservation, as `VirtualProtect` takes pages of one only,
/// and reservations start at multiples of `ALIGN`. Elsewhere nothing.
const RUN_LIMIT: usize = if cfg!(windows) { ALIGN } else { 1 << 62 };

/// How many of `sites`, sorted, from the first on are on pages next to each
/// other, with none after a multiple of `limit` that the first is before; and
/// where those pages start and end.
fn site_run(sites: &[(usize, Site)], page: usize, limit: usize) -> (usize, usize, usize) {
    let first = sites[0].0;
    let start = first & !(page - 1);
    let limit = (first / limit + 1).saturating_mul(limit);
    let (mut end, mut n) = (start, 0);
    while let Some(&(at, site)) = sites.get(n)
        && at & !(page - 1) <= end
        && at < limit
    {
        let len = match site {
            Site::Call => 4,
            Site::Test(_) => NOP.len(),
        };
        end = end.max((at + len).next_multiple_of(page));
        n += 1;
    }
    (n, start, end)
}

/// Writes what each of `sites`, a link's, holds while it is `target`'s (0: not
/// set), making the pages they are on writable meanwhile.
fn rewrite(sites: &mut [(usize, Site)], target: usize) -> std::io::Result<()> {
    sites.sort_unstable_by_key(|s| s.0);
    let page = page_size();
    let mut rest = &*sites;
    while !rest.is_empty() {
        let (n, start, end) = site_run(rest, page, RUN_LIMIT);
        let run;
        (run, rest) = rest.split_at(n);
        let ptr = start as *mut u8;
        protect(ptr, end - start, true)?;
        for &(at, site) in run {
            let (bytes, len) = site.bytes(at, target);
            // SAFETY: the sites are in code this module finalized, on pages
            // just made writable, which nothing runs now (`set_link`).
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, len) };
        }
        protect(ptr, end - start, false)?;
        #[cfg(all(target_arch = "aarch64", unix))]
        flush_icache(ptr, end - start);
    }
    Ok(())
}

/// Makes code at `[ptr, ptr + len)`, whole pages of a module's, writable and not
/// executable, or the reverse.
#[cfg(unix)]
fn protect(ptr: *mut u8, len: usize, write: bool) -> std::io::Result<()> {
    let other = if write {
        libc::PROT_WRITE
    } else {
        libc::PROT_EXEC
    };
    // SAFETY: the pages are a module's own, and only code is on them.
    match unsafe { libc::mprotect(ptr.cast(), len, libc::PROT_READ | other) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(windows)]
fn protect(ptr: *mut u8, len: usize, write: bool) -> std::io::Result<()> {
    let to = if write {
        win::PAGE_READWRITE
    } else {
        win::PAGE_EXECUTE_READ
    };
    let mut old = 0;
    // SAFETY: the pages are a module's own, and only code is on them.
    unsafe {
        if win::VirtualProtect(ptr, len, to, &mut old) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        win::FlushInstructionCache(win::GetCurrentProcess(), ptr, len);
    }
    Ok(())
}

/// Makes `len` reserved bytes at `ptr` hold `code` and nothing else, then
/// executable and never again writable.
#[cfg(unix)]
fn commit(ptr: *mut u8, len: usize, code: &[u8]) -> std::io::Result<()> {
    // SAFETY: `[ptr, ptr + len)` was reserved by this module and handed out
    // once (`Near::take`); nothing else refers to it yet.
    unsafe {
        if libc::mprotect(ptr.cast(), len, libc::PROT_READ | libc::PROT_WRITE) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), ptr, code.len());
        if libc::mprotect(ptr.cast(), len, libc::PROT_READ | libc::PROT_EXEC) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    #[cfg(target_arch = "aarch64")]
    flush_icache(ptr, code.len());
    Ok(())
}

#[cfg(windows)]
fn commit(ptr: *mut u8, len: usize, code: &[u8]) -> std::io::Result<()> {
    // SAFETY: `[ptr, ptr + len)` was reserved by this module and handed out
    // once (`Near::take`); nothing else refers to it yet.
    unsafe {
        if win::VirtualAlloc(ptr, len, win::MEM_COMMIT, win::PAGE_READWRITE).is_null() {
            return Err(std::io::Error::last_os_error());
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), ptr, code.len());
        let mut old = 0;
        if win::VirtualProtect(ptr, len, win::PAGE_EXECUTE_READ, &mut old) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        win::FlushInstructionCache(win::GetCurrentProcess(), ptr, len);
    }
    Ok(())
}

/// Cleans the data cache to PoU and invalidates the instruction cache for
/// `[ptr, ptr + len)` so freshly written code is visible to instruction fetch.
#[cfg(all(target_arch = "aarch64", unix, not(target_os = "macos")))]
fn flush_icache(ptr: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    let start = ptr as usize;
    let end = start + len;
    // SAFETY: `ctr_el0`, `dc cvau`, `ic ivau`, `dsb ish`, and `isb` are
    // EL0-accessible ARMv8.0-A cache-maintenance instructions; `[start, end)`
    // is a valid readable/executable mapping just created by `Region::new`.
    unsafe {
        let ctr: usize;
        std::arch::asm!("mrs {ctr}, ctr_el0", ctr = out(reg) ctr, options(nomem, nostack));
        let dline = 4usize << ((ctr >> 16) & 0xf);
        let iline = 4usize << (ctr & 0xf);
        let mut p = start & !(dline - 1);
        while p < end {
            std::arch::asm!("dc cvau, {p}", p = in(reg) p, options(nostack));
            p += dline;
        }
        std::arch::asm!("dsb ish", options(nostack));
        let mut p = start & !(iline - 1);
        while p < end {
            std::arch::asm!("ic ivau, {p}", p = in(reg) p, options(nostack));
            p += iline;
        }
        std::arch::asm!("dsb ish", "isb", options(nostack));
    }
    sync_cores();
}

/// Synchronizes instruction fetch on other cores (ARMv8-A B2.4.4) via Linux's
/// `membarrier(MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE)`, so threads running
/// concurrently on other cores discard any stale prefetched instructions before
/// executing newly published code. Falls back silently on kernels that lack it.
#[cfg(all(target_arch = "aarch64", unix, not(target_os = "macos")))]
fn sync_cores() {
    use std::sync::atomic::AtomicU8;
    const CMD_SYNC_CORE: libc::c_int = 1 << 5;
    const CMD_REGISTER_SYNC_CORE: libc::c_int = 1 << 6;
    // 0 = unknown, 1 = registered, 2 = unavailable.
    static STATE: AtomicU8 = AtomicU8::new(0);
    let state = STATE.load(Ordering::Relaxed);
    if state == 2 {
        return;
    }
    if state == 0 {
        // SAFETY: `membarrier` syscall with valid register command and flags=0.
        let r = unsafe { libc::syscall(libc::SYS_membarrier, CMD_REGISTER_SYNC_CORE, 0) };
        if r == 0 {
            STATE.store(1, Ordering::Relaxed);
        } else {
            STATE.store(2, Ordering::Relaxed);
            return;
        }
    }
    // SAFETY: `membarrier` syscall after successful registration, flags=0.
    unsafe {
        libc::syscall(libc::SYS_membarrier, CMD_SYNC_CORE, 0);
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn flush_icache(ptr: *const u8, len: usize) {
    unsafe extern "C" {
        fn sys_icache_invalidate(start: *const libc::c_void, len: usize);
    }
    // SAFETY: `[ptr, ptr + len)` is a valid mapping just created by `Region::new`.
    unsafe { sys_icache_invalidate(ptr.cast(), len) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Function, FunctionBuilder, Signature, Type};

    /// A 4-byte link site at the very end of a page (`page - 4`) must not
    /// `mprotect` the following page (`(at + 5).next_multiple_of(page)`).
    #[cfg(unix)]
    #[test]
    fn rewrite_at_end_of_page_does_not_touch_next_page() {
        let page = page_size();
        // SAFETY: anonymous private mapping of two pages, then unmapping the
        // second page so it is guaranteed unmapped right after the first.
        let ptr = unsafe {
            let p = libc::mmap(
                std::ptr::null_mut(),
                2 * page,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            assert_ne!(p, libc::MAP_FAILED);
            assert_eq!(libc::munmap(p.cast::<u8>().add(page).cast(), page), 0);
            assert_eq!(
                libc::mprotect(p, page, libc::PROT_READ | libc::PROT_EXEC),
                0
            );
            p.cast::<u8>()
        };
        let at = ptr as usize + page - 4;
        let mut sites = [(at, Site::Call)];
        let res = rewrite(&mut sites, ptr as usize);
        // SAFETY: unmapping the single page that remains mapped.
        unsafe { libc::munmap(ptr.cast(), page) };
        assert_eq!((page, res.is_ok()), (page, true));
    }

    /// Requesting `>= 2 * WINDOW` bytes from `Near::grow` must return `None`
    /// instead of dividing by zero (`span == 0`) or underflowing.
    #[test]
    fn near_grow_oversized_request_returns_none() {
        let mut near = Near {
            anchor: 0x0001_0000_0000,
            chunks: Vec::new(),
            full: false,
        };
        assert_eq!((2 * WINDOW, near.grow(2 * WINDOW)), (2 * WINDOW, None));
        assert_eq!(
            (2 * WINDOW + CHUNK, near.grow(2 * WINDOW + CHUNK)),
            (2 * WINDOW + CHUNK, None)
        );
    }

    /// `set_link` must reject a finalized target whose address is out of reach
    /// of a direct `Site::Call` instead of silently truncating the branch offset.
    #[test]
    fn set_link_rejects_out_of_reach_target() {
        extern "C" fn anchor() {}
        let mut m = Module::with_code_near(anchor as *const () as *const u8);
        if m.near.is_none() {
            return;
        }
        let sig = Signature::new(&[], &[Type::I64]);
        let link = m.declare_link("link", sig.clone());
        let caller = m.declare_function("caller", sig.clone());
        let target = m.declare_function("target", sig.clone());
        let mut func = Function::new("caller", sig.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let e = b.create_block();
        b.switch_to_block(e);
        let fref = b.import_function(link, sig);
        let c = b.ins().call(fref, &[]);
        let r = b.inst_results(c)[0];
        b.ins().return_(&[r]);
        b.finalize();
        m.define_function(caller, &func).unwrap();
        m.finalize().unwrap();
        assert!(!m.decls[link.index()].sites.is_empty());
        let site_at = m.decls[link.index()].sites[0].0;
        // Simulate `target` finalized in an out-of-window `Region` beyond `2 * WINDOW`.
        let far_target = site_at.wrapping_add(4 * WINDOW) & !0xf;
        m.decls[target.index()]
            .cell
            .kept()
            .store(far_target, Ordering::Release);
        let got = m.set_link(link, Some(target));
        assert_eq!(
            (site_at, far_target, got.is_err()),
            (site_at, far_target, true)
        );
    }

    /// A function that calls `callee`, which takes nothing, and gives what it
    /// gives.
    fn caller_of(callee: FuncId, sig: &Signature) -> Function {
        let mut func = Function::new("caller", sig.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let e = b.create_block();
        b.switch_to_block(e);
        let fref = b.import_function(callee, sig.clone());
        let c = b.ins().call(fref, &[]);
        let r = b.inst_results(c)[0];
        b.ins().return_(&[r]);
        b.finalize();
        func
    }

    /// A function that gives `n`.
    fn constant(n: i64, sig: &Signature) -> Function {
        let mut func = Function::new("constant", sig.clone());
        let mut b = FunctionBuilder::new(&mut func);
        let e = b.create_block();
        b.switch_to_block(e);
        let r = b.ins().iconst(Type::I64, n);
        b.ins().return_(&[r]);
        b.finalize();
        func
    }

    /// A link set before any code calls it has no site for `set_link` to check,
    /// so `finalize` must check that the calls it fills in reach the target:
    /// here one that found no room near the anchor and went elsewhere.
    #[test]
    fn finalize_rejects_out_of_reach_link_target() {
        extern "C" fn anchor() {}
        let mut m = Module::with_code_near(anchor as *const () as *const u8);
        if m.near.is_none() {
            return;
        }
        let sig = Signature::new(&[], &[Type::I64]);
        let link = m.declare_link("link", sig.clone());
        let target = m.declare_function("target", sig.clone());
        let caller = m.declare_function("caller", sig.clone());
        // As after a batch too large for the first chunk, when no other can be
        // reserved: the target goes to a `Region`, and the chunk has room left.
        let near = m.near.as_mut().unwrap();
        let (_, size, used) = near.chunks[0];
        near.chunks[0].2 = size;
        near.full = true;
        m.define_function(target, &constant(7, &sig)).unwrap();
        m.finalize().unwrap();
        m.near.as_mut().unwrap().chunks[0].2 = used;
        let to = m.get_function(target).unwrap() as usize;
        let start = m.near.as_ref().unwrap().chunks[0].0 as usize;
        if to.abs_diff(start) < 2 * WINDOW + CHUNK {
            // The system put the region near by chance (a static executable):
            // a target that is certainly far stands for it.
            let far = start.wrapping_add(4 * WINDOW);
            m.decls[target.index()]
                .cell
                .kept()
                .store(far, Ordering::Release);
        }
        m.set_link(link, Some(target)).unwrap();
        m.define_function(caller, &caller_of(link, &sig)).unwrap();
        // Either an error, or a call that gets there some other way (on
        // AArch64, a stub), but no direct call.
        let done = m.finalize().is_ok();
        let direct = (m.decls[link.index()].sites.iter())
            .filter(|(_, site)| matches!(site, Site::Call))
            .count();
        assert_eq!((done, direct), (done, 0));
    }

    /// When rewriting the code fails, `set_link` must not leave the link set:
    /// the same call again would find nothing to do and say all is well, with
    /// the code still as it was.
    #[cfg(unix)]
    #[test]
    fn set_link_that_fails_changes_nothing() {
        let mut m = Module::new();
        let sig = Signature::new(&[], &[Type::I64]);
        let link = m.declare_link("link", sig.clone());
        let target = m.declare_function("target", sig.clone());
        m.define_function(target, &constant(7, &sig)).unwrap();
        m.finalize().unwrap();
        // A site on a page that is never mapped (the second of all), so that
        // it cannot be made writable.
        let hole = page_size();
        m.decls[link.index()].sites.push((hole, Site::Test([0; 4])));
        let first = m.set_link(link, Some(target)).is_ok();
        let set = m.get_function(link).is_some();
        let again = m.set_link(link, Some(target)).is_ok();
        m.decls[link.index()].sites.clear();
        assert_eq!((first, set, again), (false, false, false));
    }

    /// A batch too large to go near the anchor must not keep later, small ones
    /// from getting address space there.
    #[test]
    fn near_take_after_an_oversized_request() {
        extern "C" fn anchor() {}
        let Some(mut near) = Near::new(anchor as *const () as usize) else {
            return;
        };
        // The whole window but one chunk: the host's code is in the middle.
        let large = 2 * WINDOW - CHUNK;
        assert_eq!((large, near.take(large)), (large, None));
        // The first chunk's room, then another chunk's.
        let first = near.take(CHUNK).is_some();
        let second = near.take(CHUNK).is_some();
        assert_eq!((first, second), (true, true));
    }

    /// Code that could not be finalized does not keep later code from it.
    #[test]
    fn finalize_that_fails_drops_the_code() {
        extern "C" fn anchor() {}
        let mut m = Module::with_code_near(anchor as *const () as *const u8);
        if m.near.is_none() || cfg!(not(target_arch = "x86_64")) {
            return; // (On AArch64 calls go through stubs.)
        }
        let sig = Signature::new(&[], &[Type::I64]);
        let external = m.declare_extern("anchor", sig.clone(), anchor as *const u8);
        let caller = m.declare_function("caller", sig.clone());
        let other = m.declare_function("other", sig.clone());
        // No room is left near the anchor.
        let near = m.near.as_mut().unwrap();
        near.chunks[0].2 = near.chunks[0].1;
        near.full = true;
        m.define_function(caller, &caller_of(external, &sig))
            .unwrap();
        let first = m.finalize().is_ok();
        m.define_function(other, &constant(7, &sig)).unwrap();
        let second = m.finalize().is_ok();
        let defined = [caller, other].map(|f| m.get_function(f).is_some());
        assert_eq!((first, second, defined), (false, true, [false, true]));
    }

    /// Pages next to each other are made writable at once, but on Windows not
    /// over the start of a reservation, a multiple of `ALIGN`.
    #[test]
    fn site_runs_end_at_reservations() {
        let page = 4096;
        let at = 16 * ALIGN;
        // Two on the last page before `at`, one of them up to its end, and two
        // on the pages after it.
        let sites = [at - 100, at - 4, at + 8, at + page].map(|a| (a, Site::Call));
        assert_eq!(
            site_run(&sites, page, 1 << 62),
            (4, at - page, at + 2 * page)
        );
        assert_eq!(site_run(&sites, page, ALIGN), (2, at - page, at));
        assert_eq!(site_run(&sites[2..], page, ALIGN), (2, at, at + 2 * page));
        // One that goes on past the start of a page is in the run whole.
        let across = [(at + page - 2, Site::Call)];
        assert_eq!(site_run(&across, page, ALIGN), (1, at, at + 2 * page));
    }
}
