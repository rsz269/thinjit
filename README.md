# thinjit

A small compiler backend in Rust for JIT compilers, such as those of dynamic-language runtimes. It turns a low-level SSA IR into x86-64 or AArch64 machine code in executable memory, and is built to compile fast. Its API follows Cranelift's, so a front end written for Cranelift is easy to move to it.

- **It compiles 11–18 times faster than Cranelift** without IR verification.
- **The code it generates is competitive with Cranelift's optimized code,** though thinjit does only cheap optimizations.
- **In a real JIT runtime** that uses thinjit as its backend, benchmarks take 1.09–1.14 times as long with Cranelift's optimized code as with thinjit's, on a range of hardware configurations, x86-64 and ARM (geometric mean, compiling included).

[Performance](#performance) has the figures per machine and per benchmark; [docs/design.md](docs/design.md#measurements) has more, and the design.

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

**x86-64 Linux**, **AArch64 Linux** (ARMv8.0-A) and **Windows on Arm** (AArch64), with the platform C calling convention (`CallConv::SystemV`: System V on x86-64, AAPCS64 on AArch64) and an internal convention (`CallConv::Internal`) for JIT-to-JIT calls that saves no callee-saved registers. Only the host target's backend is compiled. Other Unix systems are untested; x86-64 Windows is not supported (its calling convention differs). Windows support is experimental, and not actively maintained or developed.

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

## Performance

Measured 2026-12-13 on the master branch. Every program was built for the machine's CPU (`-C target-cpu=…`), except on Windows, where the builds are generic; on Axion that made no measurable difference.

| | Intel Core i7-13620H | AMD EPYC 9B45 (Zen 5) | Intel Xeon 6985P-C (Granite Rapids) | Cortex-A76, 2.0 GHz | Google Axion (Neoverse V2) | Snapdragon X Elite | Snapdragon X2 Elite |
|---|---|---|---|---|---|---|---|
| Instruction set | x86-64 | x86-64 | x86-64 | AArch64 | AArch64 | AArch64 | AArch64 |
| Machine | laptop, one P-core | Google Cloud `c4d-highcpu-2` | Google Cloud `c4-highcpu-2` | Cubie single-board computer (Allwinner sun60iw2) | Google Cloud `c4a-highcpu-2` | Qualcomm reference design, Windows 11 | Qualcomm reference design (X2E88100), Windows 11, one Prime core |
| Compile time, ns per IR instruction (small / medium / large functions) | 84 / 89 / 87 | 67–69 / 71 / 70–72 | 78 / 82–84 / 83–86 | 237 / 229 / 282 | 92 / 95 / 98 | 100 / 105 / 103 | 71 / 75 / 73 |
| … times faster than Cranelift `speed` | 18.2 / 15.8 / 13.0 | 18.2–18.7 / 16.9–17.0 / 13.2–13.6 | 18.3–18.4 / 16.0–16.2 / 12.7–13.1 | 17.4 / 16.4 / 13.8 | 18.4 / 17.5 / 14.5 | 13.2 / 12.4 / 11.1 | 13.3 / 12.6 / 11.3 |
| … times faster than Cranelift `none` | 15.3 / 14.1 / 11.6 | 14.8–15.3 / 14.8–14.9 / 11.5–11.8 | 15.3 / 14.3–14.6 / 11.4–11.6 | 16.0 / 15.3 / 11.5 | 17.7 / 15.7 / 12.1 | 11.8 / 11.7 / 9.5 | 11.7 / 11.9 / 9.6 |
| Run time of random functions, × Cranelift `speed` | 0.97 / 0.99 / 0.77 | 0.84–0.86 / 0.66–0.68 / 0.67–0.68 | 0.94–1.00 / 1.00 / 0.76–0.77 | 2.13 / 1.39 / 1.29 | 1.56 / 1.26 / 1.20 | 0.74–0.90 / 0.61–0.68 / 0.58 (see below) | 1.29–1.36 / 1.19–1.50 / 1.12–1.15 |
| Code, bytes per IR instruction (thinjit / Cranelift `speed`) | 5.7 / 5.0, 4.8 / 4.6, 4.8 / 4.0 | as on the i7 | as on the i7 | 5.7 / 3.8, 5.9 / 3.4, 5.8 / 3.1 | as on the Cortex-A76 | as on the Cortex-A76 | as on the Cortex-A76 |
| A bytecode VM's 65 benchmarks: Cranelift's time ÷ thinjit's (geometric mean) | **1.13** | **1.12** | **1.14** | **1.12** | **1.14** | **1.10** | **1.09** |
| Time measured as | cycles (hardware counters) | cycles (hardware counters) | cycles (hardware counters) | cycles (hardware counters) | wall clock (counters were not enabled on that VM) | wall clock | wall clock |

The random functions come from `cargo run --release -p thinjit-ref --bin compare` (2000 small, 200 medium and 10 large functions; best of 5). The bytecode VM is a JIT for a Python-like language that can use either backend; each benchmark ran 3 times (5 on Axion and the Google Cloud x86-64 machines, 7 on the Snapdragons) with each backend, alternating, best run kept, compiling included. On all but the Cortex-A76 and Axion the table is the mean of two such series, which differed by 1.3% (i7), 0.1% (EPYC), 0.2% (Xeon), 0.6% (X Elite) and 1.1% (X2 Elite) in the geometric mean. On the Google Cloud x86-64 machines `compare` ran three times. On the Snapdragons `compare` ran three times; ranges are given where the runs differ. On the X Elite it was not pinned to a core, and Cranelift's code ran slower than thinjit's, unlike on every other machine; on the X2 Elite, pinned to a Prime core, the order is as elsewhere. The X Elite figure is likely an artifact of the run moving between cores, and is kept until it can be measured again.

<details>
<summary>The bytecode VM's benchmarks, one by one: Cranelift's time ÷ thinjit's (above 1: thinjit is faster)</summary>

| Benchmark | i7-13620H | EPYC 9B45 | Xeon 6985P-C | Cortex-A76 | Neoverse V2 | Snapdragon X Elite | Snapdragon X2 Elite |
|---|---:|---:|---:|---:|---:|---:|---:|
| abstract_shapes | 1.35 | 1.33 | 1.44 | 1.22 | 1.38 | 1.27 | 1.15 |
| ackermann | 0.90 | 0.94 | 0.96 | 1.09 | 0.98 | 1.02 | 0.98 |
| binary_tree | 1.18 | 1.16 | 1.19 | 1.14 | 1.30 | 1.12 | 1.12 |
| boxed_ints | 1.16 | 1.20 | 1.11 | 1.04 | 1.10 | 1.04 | 1.04 |
| builtins_mix | 1.05 | 1.07 | 1.04 | 1.00 | 1.01 | 1.08 | 1.05 |
| closures | 1.14 | 1.07 | 1.13 | 1.07 | 1.13 | 1.00 | 0.95 |
| collatz | 1.07 | 1.12 | 1.15 | 1.21 | 1.02 | 1.08 | 0.98 |
| comprehensions | 1.03 | 1.02 | 1.00 | 1.05 | 1.00 | 1.03 | 1.01 |
| context_managers | 1.21 | 1.20 | 1.22 | 0.99 | 1.04 | 1.12 | 1.15 |
| counter_words | 1.07 | 1.07 | 1.07 | 1.05 | 1.06 | 1.03 | 1.06 |
| csv_parse | 1.15 | 1.16 | 1.17 | 1.18 | 1.24 | 1.18 | 1.16 |
| custom_exceptions | 1.09 | 1.10 | 1.10 | 1.08 | 1.09 | 1.05 | 1.09 |
| dataclass_objects | 1.13 | 1.14 | 1.14 | 1.11 | 1.14 | 1.07 | 1.09 |
| datetime_math | 1.41 | 1.40 | 1.55 | 1.43 | 1.57 | 1.55 | 1.50 |
| defaultdict_graph | 0.91 | 1.03 | 1.03 | 1.00 | 1.02 | 1.01 | 1.02 |
| digits | 1.02 | 1.12 | 1.00 | 1.05 | 1.11 | 1.08 | 1.07 |
| enum_dispatch | 1.14 | 1.14 | 1.14 | 1.11 | 1.17 | 1.09 | 1.12 |
| exceptions | 1.17 | 1.12 | 1.16 | 1.13 | 1.12 | 1.04 | 1.08 |
| fib | 0.92 | 0.88 | 0.96 | 1.13 | 0.98 | 0.97 | 1.05 |
| fizzbuzz | 1.01 | 0.93 | 0.94 | 1.01 | 1.07 | 1.02 | 1.03 |
| frozenset_keys | 1.13 | 1.18 | 1.14 | 1.12 | 1.17 | 1.13 | 1.10 |
| fstrings | 1.01 | 1.02 | 1.00 | 1.02 | 1.02 | 1.03 | 1.02 |
| functools_cache | 1.08 | 1.10 | 1.10 | 1.09 | 1.15 | 1.09 | 1.11 |
| gcd | 1.09 | 1.05 | 1.07 | 1.07 | 1.03 | 1.03 | 1.03 |
| generator_pipeline | 1.07 | 1.08 | 1.09 | 1.02 | 1.01 | 1.04 | 1.00 |
| generators | 1.13 | 1.00 | 1.09 | 1.10 | 0.95 | 0.78 | 0.76 |
| hash_objects | 1.06 | 1.06 | 1.07 | 1.08 | 1.10 | 1.09 | 1.06 |
| hashlib_bytes | 1.14 | 1.12 | 1.15 | 1.04 | 1.06 | 1.09 | 1.08 |
| heapq_dijkstra | 1.21 | 1.30 | 1.21 | 1.13 | 1.18 | 1.04 | 1.04 |
| in_place | 1.06 | 1.08 | 1.05 | 1.04 | 1.07 | 1.08 | 1.06 |
| itertools_mix | 1.24 | 1.24 | 1.21 | 1.23 | 1.22 | 1.17 | 1.18 |
| json_roundtrip | 1.09 | 1.09 | 1.08 | 1.05 | 1.08 | 1.08 | 1.08 |
| lcg | 1.23 | 1.15 | 1.22 | 1.04 | 1.04 | 1.05 | 1.06 |
| leibniz | 1.10 | 1.10 | 1.10 | 1.40 | 1.12 | 1.13 | 1.09 |
| list_build | 1.08 | 1.07 | 1.07 | 1.04 | 1.04 | 1.02 | 1.04 |
| long_lived | 1.12 | 1.10 | 1.10 | 1.04 | 1.08 | 1.06 | 1.06 |
| mandelbrot | 1.04 | 1.00 | 1.04 | 1.21 | 1.29 | 1.25 | 1.33 |
| match_classes | 1.55 | 1.58 | 1.59 | 1.54 | 1.70 | 1.30 | 1.23 |
| match_dispatch | 1.59 | 1.69 | 1.60 | 1.71 | 1.86 | 1.42 | 1.37 |
| matrix | 1.14 | 1.14 | 1.15 | 1.08 | 1.18 | 1.08 | 1.13 |
| nested_loops | 1.19 | 1.00 | 1.03 | 1.07 | 1.11 | 1.10 | 1.25 |
| newton_sqrt | 1.18 | 1.26 | 1.37 | 1.05 | 1.16 | 1.68 | 1.63 |
| objects | 1.56 | 1.40 | 1.57 | 1.36 | 1.50 | 1.27 | 1.22 |
| operator_methods | 1.81 | 1.85 | 1.83 | 1.59 | 1.89 | 1.50 | 1.57 |
| pool_map | 1.04 | 1.03 | 1.07 | 1.21 | 1.26 | 1.02 | 1.04 |
| primes | 1.08 | 1.09 | 1.09 | 1.12 | 1.08 | 1.08 | 0.99 |
| properties | 1.52 | 1.34 | 1.51 | 1.17 | 1.23 | 1.14 | 1.07 |
| regex | 1.22 | 1.23 | 1.26 | 1.19 | 1.30 | 1.21 | 1.22 |
| set_membership | 1.03 | 1.04 | 1.01 | 1.02 | 1.05 | 1.03 | 1.03 |
| sieve | 0.79 | 1.17 | 1.06 | 1.00 | 1.04 | 1.04 | 1.16 |
| slicing | 1.05 | 1.06 | 1.04 | 1.03 | 1.03 | 1.02 | 1.06 |
| sort_keys | 1.02 | 1.03 | 1.01 | 0.97 | 1.04 | 1.02 | 1.00 |
| star_args | 1.02 | 1.03 | 1.04 | 1.08 | 1.05 | 1.07 | 1.04 |
| str_format | 1.02 | 1.01 | 1.02 | 1.01 | 1.02 | 1.01 | 1.02 |
| string_build | 1.01 | 1.01 | 0.97 | 1.04 | 1.07 | 1.06 | 1.10 |
| string_compare | 1.04 | 1.03 | 1.04 | 1.08 | 1.09 | 1.01 | 1.00 |
| string_index | 1.07 | 1.08 | 1.08 | 1.08 | 1.12 | 1.06 | 1.07 |
| string_methods | 1.05 | 1.06 | 1.05 | 1.05 | 1.06 | 1.06 | 1.03 |
| string_scan | 1.00 | 1.00 | 1.00 | 1.09 | 1.11 | 1.05 | 1.08 |
| tak | 1.29 | 1.02 | 1.39 | 1.13 | 1.05 | 1.08 | 1.07 |
| threads_cpu | 1.14 | 1.15 | 1.15 | 1.20 | 1.26 | 1.14 | 1.14 |
| tuple_unpack | 1.25 | 1.29 | 1.27 | 1.22 | 1.23 | 1.13 | 1.25 |
| typed_particles | 1.04 | 0.89 | 1.04 | 1.11 | 1.15 | 1.20 | 1.10 |
| word_count | 1.03 | 1.04 | 1.05 | 1.04 | 1.06 | 1.03 | 1.04 |
| xorshift | 1.28 | 1.24 | 1.25 | 1.15 | 1.16 | 1.06 | 0.91 |
| **geometric mean** | **1.13** | **1.12** | **1.14** | **1.12** | **1.14** | **1.10** | **1.09** |

Single benchmarks move by up to 5–10% between builds, with where the code lands in memory; the geometric mean is steady to 1–2%. Cranelift is ahead on 2–6 benchmarks per machine: deep recursion (fib, ackermann), whose cost is the call sequence, sieve, and a few that differ from machine to machine.

</details>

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
