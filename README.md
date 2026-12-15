# thinjit

A small compiler backend in Rust for JIT compilers, such as those of dynamic-language runtimes. It turns a low-level SSA IR into x86-64 or AArch64 machine code in executable memory, and is built to compile fast. Its API follows Cranelift's, so a front end written for Cranelift is easy to move to it.

- **It compiles 9–15 times faster than Cranelift** at `opt_level=speed`, and 3.5–7 times faster than Cranelift's fastest settings, without IR verification.
- **The code it generates is competitive with Cranelift's optimized code,** though thinjit does only cheap optimizations.
- **In a real JIT runtime** that uses thinjit as its backend, benchmarks take 1.09–1.14 times as long with Cranelift's optimized code as with thinjit's, on a range of hardware configurations, x86-64 and ARM (geometric mean, compiling included).

The first two figures are from a laptop, against the latest Cranelift release (0.138.1). The real-runtime figures, and the figures from other machines, are against an older release (0.131.3); [docs/benchmarks.md](docs/benchmarks.md) says which is which.

[docs/benchmarks.md](docs/benchmarks.md) has the figures per machine, and how they were measured; [docs/design.md](docs/design.md) has the design.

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

**x86-64 Linux**, **AArch64 Linux** (ARMv8.0-A), **macOS on Apple Silicon** and **Windows on Arm** (AArch64), with the platform C calling convention (`CallConv::SystemV`: System V on x86-64, AAPCS64 on AArch64) and an internal convention (`CallConv::Internal`) for JIT-to-JIT calls that saves no callee-saved registers. Only the host target's backend is compiled. Other Unix systems are untested; x86-64 Windows is not supported (its calling convention differs). Windows support is experimental, and not actively maintained or developed. macOS support is new: the tests pass on GitHub's macOS 26 and 27 runners (`.github/workflows/macos.yml`, started by hand), and it has had no other use yet.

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
- **When no register is free,** eviction prefers keeping heavily used and loop-carried values in registers, breaking ties by evicting the interval ending furthest away. Evicted values live in the stack frame for their whole life, sharing slots when non-overlapping.
- **Integers** have twelve registers: `rbx` and `r12`–`r15` for values that live across a call, `r10`, `r11`, `rsi`, `rdi`, `r8` and `r9` for the rest, and `rdx` where nothing clobbers it (calls, division, `select`). Values passed to calls are hinted toward their argument registers. `rax` and `rcx` are scratch.
- **Floats** have `xmm8`–`xmm15`. One that lives across a call is in the frame, since calls keep no `xmm` register; a bounded forward liveness check avoids spilling floats across calls in disjoint cold exits.
- **Variables** (`declare_var`): the three integer and three float ones used most have registers for the whole function; the others are in the frame. Around a call that overwrites their registers, only those still needed after it are saved, and a value stored to one is computed in its register. Private whole-width stack slots with fewer than four uses forward stores to loads within a block and across single-predecessor edges, dropping dead stores and prologue zeroing.
- **A pinned parameter** (`pin_param`) stays in `rbx` for the whole function. It is meant for one that is used everywhere, such as a pointer to the runtime's state.
- **Around `try_call` and internal calls,** values that live across the call are in the frame, since a landing pad or an internal callee can overwrite all registers. The pinned parameter is read back afterwards only if it is still live.

### Instruction selection

- **Fewer moves.** A result takes over the register of an operand no longer needed, so `t = x | y` is one `or`. Three-operand `lea` and `imul` avoid moves when both operands stay live. Call results stay in `rax` into commutative integer consumers, single-use return values compute directly in `rax`, and overlapping block-argument copies resolve in registers (breaking cycles with `rcx` or `xmm0`) instead of staging through frame scratch.
- **Constants** that fit in 32 bits go into the instructions that use them. Operations on two constants are computed while compiling, and identities such as `x + 0`, `x * 1` and `x ^ x` are simplified.
- **Address and load folding.** Stack-slot addresses, constant offsets, and scaled-index sums (`base + index * scale + offset`) fold directly into `load` and `store` memory operands. A `base + constant` used only as an address folds into every access that uses it. Adjacent single-use 32- and 64-bit loads fold directly into comparisons (`cmp reg, [m]`), integer ALU/`imul`, and scalar `f64` arithmetic memory operands; unsigned byte loads feeding a branch fold into `cmp byte ptr [m], 0`.
- **Unused results** are not computed.
- **Flags** are reused: a branch or `select` after a comparison or an overflow check needs no second test, comparisons carry flags across an empty fall-through jump, and zero comparisons reuse live flags from `and`/`or`/`xor` (and `add`/`sub` for `== 0`/`!= 0`).
- **Division** divides directly by a 32- or 64-bit register or stack-slot divisor (`idiv r/m`), tests an unpaired remainder directly in `rdx` when only compared with zero, turns division by a constant into a shift or multiplication, and shares one division for paired quotient and remainder.
- **Short forms:** narrow byte `test` for `x & c` with `0..=255` on registers, `test reg, reg` for zero comparisons, `lea` for adding or multiplying by a small constant, direct 8- and 16-bit `cmp` for narrow comparisons, 2-byte `rel8` backward jumps and branches, and `xmm` memory operands and sign-bit masks for `f64` loads, stores, `fneg` and `fabs`.

### Not done

- **Optimizations across blocks,** beyond register allocation: no common subexpressions, loop optimizations or inlining. Some were tried and rejected, no near term plans to investigate more.
- **Splitting a value's life** between registers and the frame - rejected. In the VM's benchmarks only 1.3% of instructions touch the frame, so it would gain little.
- **Exact liveness,** and **placing cold blocks last.** - rejected. Both were tried and made nothing faster.

## Layout

| Path | Contents |
|---|---|
| `crates/thinjit` | The compiler: IR, builder, verifier, x86-64 and AArch64 code generation, module and executable memory. Depends only on `libc`. |
| `crates/thinjit-bench` | [Standalone benchmarks](docs/host-benchmarks.md) for the code a bytecode VM generates. Depends only on thinjit. |
| `crates/thinjit-ref` | Development only: thinjit IR translated to Cranelift, a random program generator, the differential test, and the `compare` benchmark. |
| `docs/design.md` | Goals, the IR, code generation, measurements, what the first user needs, and the plan. |

## Development

```sh
cargo test                                              # all tests, including 400 random functions against Cranelift
THINJIT_DIFF_CASES=20000 cargo test --release -p thinjit-ref   # a longer differential run
cargo run --release -p thinjit-bench                    # compile and run 26 VM workloads
cargo run --release -p thinjit-ref --bin compare        # compile time, code size and run time against Cranelift
```

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

Unless you state otherwise, any contribution you submit for inclusion in thinjit, as defined in the Apache-2.0 license, is licensed as above, without any additional terms or conditions.
