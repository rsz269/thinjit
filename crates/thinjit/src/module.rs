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
//! Dropping the module unmaps all its code. No thread may be running it or
//! about to call it then; that is the owner's to ensure, as with any JIT.

use crate::Error;
use crate::arch::patch_call;
use crate::compiled::{CompiledFunction, Compiler};
use crate::ir::{FuncId, Function, Signature};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Decl {
    name: String,
    sig: Signature,
    kind: Kind,
    /// Where calls find the function's code. Boxed, so its address is stable.
    cell: Box<AtomicUsize>,
}

#[derive(PartialEq, Eq)]
enum Kind {
    Local,
    Extern,
}

pub struct Module {
    decls: Vec<Decl>,
    compiler: Compiler,
    /// What `define_function` compiled last, kept to reuse its buffers.
    compiled: CompiledFunction,
    /// Code installed but not yet in executable memory, and where each
    /// function's starts in it.
    pending: Vec<u8>,
    pending_funcs: Vec<(FuncId, usize)>,
    /// Landing pads of pending code: return address and pad, as offsets in
    /// `pending`.
    pending_pads: Vec<(usize, usize)>,
    /// Every finalized landing pad: return address to pad address.
    pads: BTreeMap<usize, usize>,
    regions: Vec<Region>,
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
            regions: Vec::new(),
        }
    }

    /// Whether `define_function` verifies functions first (on by default).
    /// Turning it off saves time when a front end is known to make correct IR;
    /// incorrect IR then gives incorrect code.
    pub fn set_verify(&mut self, on: bool) {
        self.compiler.set_verify(on);
    }

    /// Declares a function to be defined in this module.
    pub fn declare_function(&mut self, name: &str, sig: Signature) -> FuncId {
        self.declare(name, sig, Kind::Local, unresolved as *const () as usize)
    }

    /// Declares a function that exists at `addr`, with the C calling convention.
    pub fn declare_extern(&mut self, name: &str, sig: Signature, addr: *const u8) -> FuncId {
        self.declare(name, sig, Kind::Extern, addr as usize)
    }

    fn declare(&mut self, name: &str, sig: Signature, kind: Kind, addr: usize) -> FuncId {
        self.decls.push(Decl {
            name: name.to_string(),
            sig,
            kind,
            cell: Box::new(AtomicUsize::new(addr)),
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
                "{} is external: it cannot be defined",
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
        }
        for (callee, sig) in &compiled.callees {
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
        // Functions start 16-byte aligned.
        while !self.pending.len().is_multiple_of(16) {
            self.pending.push(0xcc);
        }
        let start = self.pending.len();
        self.pending_funcs.push((id, start));
        self.pending.extend_from_slice(&compiled.code);
        let mut pending = std::mem::take(&mut self.pending);
        self.relocate(compiled, &mut pending[start..]);
        self.pending = pending;
        for &(ret, pad) in &compiled.landing_pads {
            self.pending_pads
                .push((start + ret as usize, start + pad as usize));
        }
        Ok(())
    }

    /// Makes the code of every function installed since the last call
    /// executable, and points calls at it.
    pub fn finalize(&mut self) -> Result<(), Error> {
        if self.pending_funcs.is_empty() {
            return Ok(());
        }
        let region = Region::new(&self.pending).map_err(Error::Memory)?;
        let base = region.ptr as usize;
        for &(ret, pad) in &self.pending_pads {
            self.pads.insert(base + ret, base + pad);
        }
        // Published last, with release stores: a thread that sees the new
        // address sees the code behind it.
        for &(id, offset) in &self.pending_funcs {
            self.decls[id.index()]
                .cell
                .store(base + offset, Ordering::Release);
        }
        self.regions.push(region);
        self.pending.clear();
        self.pending_funcs.clear();
        self.pending_pads.clear();
        Ok(())
    }

    /// The code of `compiled` as `install` writes it: each call of a function
    /// of the module through its cell (`call [rax]`), each of an external
    /// function direct (`call rax`). For listings. Panics if a callee is not
    /// declared in this module.
    pub fn relocated(&self, compiled: &CompiledFunction) -> Vec<u8> {
        let mut code = compiled.code.clone();
        self.relocate(compiled, &mut code);
        code
    }

    /// Writes the callees' addresses into `code`, a copy of `compiled`'s.
    fn relocate(&self, compiled: &CompiledFunction, code: &mut [u8]) {
        for r in &compiled.relocs {
            let callee = &self.decls[r.func.index()];
            let (target, is_extern) = match callee.kind {
                Kind::Extern => (callee.cell.load(Ordering::Relaxed), true),
                Kind::Local => (&*callee.cell as *const AtomicUsize as usize, false),
            };
            patch_call(code, r.offset as usize, target, is_extern);
        }
    }

    /// The address of a finalized function, or of an external one; `None` if
    /// it has not been finalized.
    pub fn get_function(&self, id: FuncId) -> Option<*const u8> {
        let addr = self.decls[id.index()].cell.load(Ordering::Acquire);
        (addr != unresolved as *const () as usize).then_some(addr as *const u8)
    }
}

impl Module {
    /// Where to resume when unwinding to the frame that a call returning to
    /// `return_address` belongs to, if that call is a `try_call` of finalized
    /// code: the address of its landing pad.
    ///
    /// The unwinder walks frame pointers: in a frame whose `rbp` is `fp`, the
    /// return address is at `fp + 8` and the caller's `rbp` at `fp`. To resume
    /// at a pad found for the return address in frame `fp`, it sets `rbp` to the
    /// caller's `rbp` (`*fp`) and jumps to the pad. The pad sets `rsp` itself;
    /// every other register is clobbered.
    pub fn landing_pad(&self, return_address: usize) -> Option<usize> {
        self.pads.get(&return_address).copied()
    }
}

/// Where calls to a declared function go until its code is finalized.
extern "C" fn unresolved() -> ! {
    eprintln!("thinjit: called a function that was declared but whose code was not finalized");
    std::process::abort()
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
        // SAFETY: `sysconf` has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let len = code.len().div_ceil(page) * page;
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
mod win {
    pub const MEM_COMMIT: u32 = 0x1000;
    pub const MEM_RESERVE: u32 = 0x2000;
    pub const MEM_RELEASE: u32 = 0x8000;
    pub const PAGE_READWRITE: u32 = 0x04;
    pub const PAGE_EXECUTE_READ: u32 = 0x20;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn VirtualAlloc(addr: *mut u8, size: usize, kind: u32, protect: u32) -> *mut u8;
        pub fn VirtualProtect(addr: *mut u8, size: usize, protect: u32, old: *mut u32) -> i32;
        pub fn VirtualFree(addr: *mut u8, size: usize, kind: u32) -> i32;
        pub fn GetCurrentProcess() -> *mut u8;
        pub fn FlushInstructionCache(process: *mut u8, addr: *const u8, size: usize) -> i32;
    }
}

#[cfg(windows)]
impl Region {
    fn new(code: &[u8]) -> std::io::Result<Region> {
        let len = code.len().div_ceil(4096) * 4096;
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
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn flush_icache(ptr: *const u8, len: usize) {
    unsafe extern "C" {
        fn sys_icache_invalidate(start: *const libc::c_void, len: usize);
    }
    // SAFETY: `[ptr, ptr + len)` is a valid mapping just created by `Region::new`.
    unsafe { sys_icache_invalidate(ptr.cast(), len) };
}
