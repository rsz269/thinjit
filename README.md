<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/thinjit-logo-dark.svg">
    <img src="docs/images/thinjit-logo.svg" alt="thinjit" width="320">
  </picture>
</h1>

A small compiler backend in Rust for JIT compilers, such as those of dynamic-language runtimes. It turns a low-level SSA IR into x86-64 or AArch64 machine code in executable memory, and is built to compile fast. Its API follows Cranelift's, so a front end written for Cranelift is easy to move to it.

- **It compiles 7–13 times faster than Cranelift** at `opt_level=speed`, and 3.2–6.7 times faster than Cranelift's fastest settings, without IR verification.
- **The code it generates is competitive with Cranelift's optimized code,** though thinjit does only cheap optimizations. On 27 functions modeled on those of a real JIT runtime, Cranelift's code takes 1.06–1.22 times as long. On random functions, thinjit's takes 0.55–1.0 times as long as Cranelift's on x86-64, but 1.1–1.75 times on ARM.
- **In a real JIT runtime** that uses thinjit as its backend, benchmarks take 1.24–1.31 times as long with Cranelift's optimized code as with thinjit's (geometric mean, compiling included). About two thirds of that is compile time: without compiling it is 1.09–1.10 on the three server processors, where we measured that. The runtime has been tuned for thinjit, not for Cranelift.

These are the ranges over four processors, two x86-64 (AMD EPYC 9B45 and Intel Xeon 8581C) and two ARM (Google Axion and Apple M4 Pro), measured on 2027-01-01 against the latest Cranelift release (0.139.1).

[docs/design.md](docs/design.md) has the design, optimizations, and what is missing.

## Example

```rust
use thinjit::{Function, FunctionBuilder, Module, Signature, Type};

let mut module = Module::new();
let sig = Signature::new(&[Type::I64, Type::I64], &[Type::I64]);
let id = module.declare_function("add", sig.clone());
let mut func = Function::new("add", sig);
let mut b = FunctionBuilder::new(&mut func);
let entry = b.create_block();
b.append_block_params_for_function_params(entry);
b.switch_to_block(entry);
let (x, y) = (b.block_params(entry)[0], b.block_params(entry)[1]);
let sum = b.ins().iadd(x, y);
b.ins().return_(&[sum]);
module.define_function(id, &func)?;
module.finalize()?;
let add: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(module.get_function(id).unwrap()) };
```

The IR is verified before it is compiled. A front end known to make correct IR can turn that off with `Module::set_verify(false)`.

## What it supports

**Platforms.** Only the host target's backend is compiled.

| Platform | State |
|---|---|
| x86-64 Linux | Supported |
| AArch64 Linux | Supported (ARMv8.0-A baseline; uses ARMv8.3/8.4 RCPC atomics when available) |
| macOS on Apple Silicon | New: tested on GitHub's macOS 26 and 27 runners (`.github/workflows/macos.yml`, started by hand); near calls do not work there yet, and three or four of their tests fail, and apart from our benchmarks on an M4 Pro it has had no other use yet |
| Windows on Arm | Experimental, and not actively maintained or developed |
| Other Unix systems | Untested |
| x86-64 Windows | Experimental: tested on GitHub's runners (`.github/workflows/windows.yml`), no other use yet. Compiled code has System V's calling convention (`system_v!`), registers Windows unwind tables, and can call functions with Windows' (`Win64`) |

**The IR**

- **Types:** `i8`, `i16`, `i32`, `i64` and `f64`. Pointers are `i64`.
- **Instructions:** integer arithmetic, also with overflow checks; float arithmetic; comparisons and conversions; memory, stack slots and atomics; direct and indirect calls; jump tables.
- **Calling conventions:**
  - `SystemV` is System V on x86-64, on Windows too, and AAPCS64 on AArch64.
  - `Win64` is the C convention of x86-64 Windows, for calling functions that have it (x86-64 only).
  - `Internal` is for calls between compiled functions. It saves no callee-saved registers.
  - `Pinned` is `Internal` with the first two parameters kept in the same registers in every function, such as a context and a stack pointer.
- **Exceptions:** `try_call` calls a function and names a landing pad. The unwinder is the runtime's own; thinjit tells it where the landing pads are and how large each frame is.
- **Cold blocks:** `set_cold_block` marks code that rarely runs. It is placed after the rest.
- **Several entries:** `create_entry_block` makes another way into a function, with a signature of its own.

**Running the code**

- **Recompiling:** a function can be defined again while other threads run it. Callers pick up the new code.
- **Background compiling:** `Compiler` makes code without a module, on any thread; `Module::install` adds it.
- **Links:** `declare_link` declares a function that stands for another (or one of its entries, via `set_link_to_entry`), set or changed later, for calls to functions that are not compiled yet.

Not yet: functions with more than one result, more than 6 integer (8 on AArch64) or 8 float parameters, `f32`, and vectors.

## How it compiles

There is no optimizing pass over the IR. A few linear walks over the function record where each value is first and last used, and which instructions can be folded into others. One walk over the values then gives them registers, by linear scan, and one pass over the blocks emits the code. [docs/design.md](docs/design.md) describes this, and lists the optimizations each backend makes and those tried and not kept.

## Layout

| Path | Contents |
|---|---|
| `crates/thinjit` | The compiler: IR, builder, verifier, x86-64 and AArch64 code generation, module and executable memory. Depends only on `libc` on Unix (no dependencies on Windows). |
| `crates/thinjit-bench` | Standalone benchmarks for the code a bytecode VM generates. Depends only on thinjit. |
| `crates/thinjit-ref` | Development only: thinjit IR translated to Cranelift, a random program generator, the differential, pair and memory tests, and the `compare` and `workloads` benchmarks against Cranelift. |
| `docs/design.md` | The design: the IR, conventions and frames, code generation and its optimizations, the module, and what is missing. |

## Development

```sh
cargo test                                                                        # all tests, including 400 random functions against Cranelift
THINJIT_DIFF_CASES=20000 cargo test --release -p thinjit-ref --test differential  # a longer differential run
THINJIT_PAIR_ROUNDS=300 cargo test --release -p thinjit-ref --test pairs          # instruction pairs against Cranelift
THINJIT_MEMORY_CASES=1000000 cargo test --release -p thinjit-ref --test memory    # load/store chains against Cranelift
cargo run --release -p thinjit-bench                                              # compile and run 27 VM workloads
cargo run --release -p thinjit-ref --bin compare                                  # compile time, code size and run time against Cranelift
```

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

Division by constants (`crates/thinjit/src/divide.rs`) is partly derived from [libdivide](https://libdivide.com), used under the zlib License. Its notice is in that file.

Unless you state otherwise, any contribution you submit for inclusion in thinjit, as defined in the Apache-2.0 license, is licensed as above, without any additional terms or conditions.
