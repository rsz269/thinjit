# thinjit

A small compiler backend in Rust for JIT compilers, such as those of dynamic-language runtimes. It turns a low-level SSA IR into x86-64 or AArch64 machine code in executable memory, and is built to compile fast. Its API follows Cranelift's, so a front end written for Cranelift is easy to move to it.

- **It compiles 11–18 times faster than Cranelift** on x86-64 (85–90 ns per IR instruction) and **11–17 times faster** on AArch64 (237–275 ns per instruction on a 2.0 GHz Cortex-A76), without verifying the IR; verifying it makes compiling take 1.3–1.5 times as long.
- **Its x86-64 code runs as fast as Cranelift's optimized code or faster** (random functions: 0.78–0.98 times the time), though thinjit does only cheap optimizations ([below](#how-it-compiles)). On AArch64, random functions run in 0.8–1.1 times the time of Cranelift's unoptimized code and 1.2–2.3 times that of its optimized code.
- **In a real JIT,** a bytecode VM's 65 benchmarks take about 11% less time than with Cranelift's optimized code on x86-64 (i7-13620H, 2026-12-12) and about 10% less on AArch64 (Cortex-A76, 2026-12-12): geometric mean of the cycles of each whole run, compiling included. The calls of deeply recursive code (fib, ackermann) are where Cranelift is still ahead, by 3–10%.

The random-function figures are from `compare` (x86-64: 2026-12-13; AArch64: 2026-12-12, compile time on later code with the same functions); [docs/design.md](docs/design.md#measurements) has the numbers, and the design.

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

**x86-64 Linux** and **AArch64 Linux** (ARMv8.0-A), with the platform C calling convention (`CallConv::SystemV`: System V on x86-64, AAPCS64 on AArch64) and an internal convention (`CallConv::Internal`) for JIT-to-JIT calls that saves no callee-saved registers. Only the host target's backend is compiled. Other Unix systems are untested.

- **Types:** `i8`, `i16`, `i32`, `i64` and `f64`. Pointers are `i64`.
- **Instructions:** integer arithmetic, also with overflow checks; float arithmetic; comparisons and conversions; memory, stack slots and atomics; direct and indirect calls; jump tables.
- **Exceptions:** `try_call` calls a function and names a landing pad. The unwinder is the runtime's own; thinjit tells it where the landing pads are.
- **Recompiling:** a function can be defined again while other threads run it. Callers pick up the new code.
- **Background compiling:** `Compiler` makes code without a module, on any thread; `Module::install` adds it.

Not yet: functions with more than one result, more than 6 integer (8 on AArch64) or 8 float parameters, `f32`, and vectors.

## How it compiles

There is no optimizing pass over the IR. One walk over the instructions records where each value is first and last used, one walk over the values gives them registers, and one pass over the blocks emits the code. The optimizations happen along the way.

### Register allocation

- **Linear scan over the whole function** (Poletto and Sarkar). A value keeps its register from its first use to its last, in layout order; one used in several blocks keeps it through any loop it may be live around. This makes some values seem to live longer than they do, but needs no dataflow analysis.
- **When no register is free,** the value needed for longest lives in the stack frame instead, for its whole life. Values that are never needed at the same time share a slot.
- **Integers** have twelve registers: `rbx` and `r12`–`r15` for values that live across a call, `r10`, `r11`, `rsi`, `rdi`, `r8` and `r9` for the rest, and `rdx` where nothing clobbers it (calls, division, `select`). Values passed to calls are hinted toward their argument registers. `rax` and `rcx` are scratch.
- **Floats** have `xmm8`–`xmm15`. One that lives across a call is in the frame, since calls keep no `xmm` register.
- **Variables** (`declare_var`): the three integer and three float ones used most have registers for the whole function; the others are in the frame. Around a call that overwrites their registers, only those still needed after it are saved, and a value stored to one is computed in its register.
- **A pinned parameter** (`pin_param`) stays in `rbx` for the whole function. It is meant for one that is used everywhere, such as a pointer to the runtime's state.
- **Around `try_call` and internal calls,** values that live across the call are in the frame, since a landing pad or an internal callee can overwrite all registers. The pinned parameter is read back afterwards.

### Instruction selection

- **Fewer moves.** A result takes over the register of an operand no longer needed, so `t = x | y` is one `or`. Three-operand `lea` and `imul` avoid moves when both operands stay live.
- **Constants** that fit in 32 bits go into the instructions that use them. Operations on two constants are computed while compiling, and identities such as `x + 0`, `x * 1` and `x ^ x` are simplified.
- **Address folding.** Stack-slot addresses, constant offsets, and scaled-index sums (`base + index * scale + offset`) fold directly into `load` and `store` memory operands. A `base + constant` used only as an address folds into every access that uses it.
- **Unused results** are not computed.
- **Flags** are reused: a branch or `select` after a comparison or an overflow check needs no second test.
- **Division by a constant** is a shift or a multiplication, and a quotient and a remainder of the same operands share one division.
- **Short forms:** `test` for `x & c` compared with 0, `lea` for adding or multiplying by a small constant, direct 8- and 16-bit `cmp` for narrow comparisons, and `xmm` memory operands and sign-bit masks for `f64` loads, stores, `fneg` and `fabs`.

### Not done

- **Optimizations across blocks,** beyond register allocation: no common subexpressions, loop optimizations or inlining. Some were tried and rejected, no near term plans to investigate more.
- **Splitting a value's life** between registers and the frame - rejected. In the VM's benchmarks only 1.3% of instructions touch the frame, so it would gain little.
- **Exact liveness,** and **placing cold blocks last.** - rejected. Both were tried and made nothing faster.

## Layout

| Path | Contents |
|---|---|
| `crates/thinjit` | The compiler: IR, builder, verifier, x86-64 and AArch64 code generation, module and executable memory. Depends only on `libc`. |
| `crates/thinjit-ref` | Development only: thinjit IR translated to Cranelift, a random program generator, the differential test, and the `compare` benchmark. |
| `docs/design.md` | Goals, the IR, code generation, measurements, what the first user needs, and the plan. |

## Development

```sh
cargo test                                              # all tests, including 400 random functions against Cranelift
THINJIT_DIFF_CASES=20000 cargo test --release -p thinjit-ref   # a longer differential run
cargo run --release -p thinjit-ref --bin compare        # compile time, code size and run time against Cranelift
```

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

Unless you state otherwise, any contribution you submit for inclusion in thinjit, as defined in the Apache-2.0 license, is licensed as above, without any additional terms or conditions.
