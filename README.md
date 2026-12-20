# thinjit

A small compiler backend in Rust for JIT compilers, such as those of dynamic-language runtimes. It turns a low-level SSA IR into x86-64 or AArch64 machine code in executable memory, and is built to compile fast. Its API follows Cranelift's, so a front end written for Cranelift is easy to move to it.

- **It compiles 8–14 times faster than Cranelift** at `opt_level=speed`, and 3–6 times faster than Cranelift's fastest settings, without IR verification.
- **The code it generates is competitive with Cranelift's optimized code,** though thinjit does only cheap optimizations. On 27 functions modeled on those of a real JIT runtime, Cranelift's code takes 1.1–1.4 times as long. On random functions, thinjit's takes 0.7–1.1 times as long as Cranelift's on x86-64, but 1.3–2.5 times on ARM.
- **In a real JIT runtime** that uses thinjit as its backend, benchmarks take 1.17–1.29 times as long with Cranelift's optimized code as with thinjit's (geometric mean, compiling included). About half of that is compile time: without compiling it is 1.13 on the laptop we measured it on. The runtime has been tuned for thinjit, not for Cranelift.

These are the ranges over five processors, three x86-64 and two ARM, measured on 2026-12-20 against the latest Cranelift release (0.138.2).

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

**Platforms.** Only the host target's backend is compiled.

| Platform | State |
|---|---|
| x86-64 Linux | Supported |
| AArch64 Linux (ARMv8.0-A) | Supported |
| macOS on Apple Silicon | New: the tests pass on GitHub's macOS 26 and 27 runners (`.github/workflows/macos.yml`, started by hand), and it has had no other use yet |
| Windows on Arm | Experimental, and not actively maintained or developed |
| Other Unix systems | Untested |
| x86-64 Windows | Not supported: its calling convention differs |

**The IR**

- **Types:** `i8`, `i16`, `i32`, `i64` and `f64`. Pointers are `i64`.
- **Instructions:** integer arithmetic, also with overflow checks; float arithmetic; comparisons and conversions; memory, stack slots and atomics; direct and indirect calls; jump tables.
- **Calling conventions:**
  - `SystemV` is the platform's C convention: System V on x86-64, AAPCS64 on AArch64.
  - `Internal` is for calls between compiled functions. It saves no callee-saved registers.
  - `Pinned` is `Internal` with the first two parameters kept in the same registers in every function, such as a context and a stack pointer.
- **Exceptions:** `try_call` calls a function and names a landing pad. The unwinder is the runtime's own; thinjit tells it where the landing pads are and how large each frame is.
- **Cold blocks:** `set_cold_block` marks code that rarely runs. It is placed after the rest.
- **Several entries** (x86-64 only so far): `create_entry_block` makes another way into a function, with a signature of its own.

**Running the code**

- **Recompiling:** a function can be defined again while other threads run it. Callers pick up the new code.
- **Background compiling:** `Compiler` makes code without a module, on any thread; `Module::install` adds it.
- **Links:** `declare_link` declares a function that stands for another, set or changed later, for calls to functions that are not compiled yet.

Not yet: functions with more than one result, more than 6 integer (8 on AArch64) or 8 float parameters, `f32`, and vectors.

## How it compiles

There is no optimizing pass over the IR. A few linear walks over the function record where each value is first and last used, and which instructions can be folded into others. One walk over the values then gives them registers, and one pass over the blocks emits the code.

Both backends work this way and share most techniques, though each has its own code. What only one of them does is listed under its name.

### Register allocation

- **Linear scan over the whole function** (Poletto and Sarkar). A value keeps its register from its first use to its last, in layout order; one used in several blocks keeps it through any loop it may be live around. This makes some values seem to live longer than they do, but needs no full dataflow analysis.
- **When no register is free,** one value goes to the stack frame for its whole life. Values there share slots when their lives do not overlap.
- **Values that live across a call** get a register the callee keeps. Across a `try_call` or an internal call they are in the frame, since a landing pad or an internal callee can overwrite all registers.
- **Fewer moves.** A block parameter prefers the register of a value passed for it, and a value passed to a call prefers its argument register. Moves on a branch are done in an order that overwrites nothing still needed, with a scratch register to break a cycle.
- **Values for the next round.** The `i + 1` of a loop is computed in the register of `i`, when `i` is not read after it, so the jump back has nothing to move. The same holds for other values passed to a block at the end of the one they are computed in.
- **Variables** (`declare_var`): the ones used most, at least four times, have registers for the whole function. A value stored to one is computed in its register. Around a call that overwrites their registers, only those still needed after it are saved.
- **Store forwarding.** A stack slot used fewer than four times passes the stored value straight to later loads, within a block and into blocks with one predecessor. A store that no load needs any more is dropped.
- **Loads of what was just stored,** or loaded, take the value from its register, also in the blocks that follow if nothing else goes there.
- **Pinned parameters** (`pin_param`, `CallConv::Pinned`) stay in one register for the whole function. They are meant for what is used everywhere, such as a pointer to the runtime's state.

The registers differ:

| | x86-64 | AArch64 |
|---|---|---|
| Integers that live across a call | `rbx`, `r12`–`r15` | `x19`–`x28` |
| Other integers | `r10`, `r11`, `rsi`, `rdi`, `r8`, `r9`, `rdx` | `x9`–`x15`, `x0`–`x7` |
| Floats that live across a call | none: they are in the frame | `d8`–`d15` |
| Other floats | `xmm8`–`xmm15` | `d18`–`d31`, `d0`–`d7` |
| Variables, at most | 3 integers, 3 floats | 5 integers, 6 floats |
| Pinned parameter; the second one of `CallConv::Pinned` | `rbx`; `r15` | `x19`; `x20` |
| Scratch | `rax`, `rcx`, `xmm0`–`xmm7` | `x8`, `x16`, `x17`, `d16`, `d17` |

A value that lives across no call can have a register from either row. AArch64 never uses `x18`, which macOS and Windows reserve.

### Code generation on both

- **Constants** go into the instructions that use them where they fit. Operations on two constants are computed while compiling, and operations such as `x + 0` and `x * 1` need no arithmetic.
- **Addresses.** Stack-slot addresses, constant offsets and scaled indexes fold into the loads and stores that use them.
- **Flags.** A branch or `select` after a comparison or an overflow check uses its flags, also into a block that the code falls through to. `x & y` tested for zero is a single instruction where it can be, also for one bit of 64.
- **Division by a constant** is a shift or a multiplication.
- **Multiplication** by some constants is a shift or an addition.
- **Jumps.** A block that only jumps on has no code; branches to it go straight to its target.
- **Unused results** are not computed.
- **The quotient and the remainder** of the same operands share one division.
- **No frame pointer** in functions with an internal convention. Their frame is addressed from the stack pointer, which saves instructions in each call.
- **Near calls.** `Module::with_code_near` places code within reach of the host's own (1 GiB on x86-64, 64 MiB on AArch64), so that its functions are called with one `call` or `bl`. Links are then called directly too, and rewritten in place when they change.
- **Cold blocks** are placed after the rest of the code.
- **Loops with one branch.** A short test at the head of a loop is repeated at its end, so a round takes one branch and not two. A branch at the end of a loop goes back to its start itself, and jumps on only to leave.
- **A comparison tested twice.** `if t == 3 || t == 5 { if t == 3 { … } else { … } }` is two comparisons, each with a branch to where control goes in the end. No bool is made.
- **Innermost loops** start at a multiple of 64 bytes on x86-64, 32 on AArch64.

### Only on x86-64

Register allocation:

- **The value to evict** is the one used least, counting uses in loops more. A tie goes to the one that ends last.
- **Calls on rare paths.** A short forward search checks whether a value is really needed after a call inside its range. One that is not can keep any register, so a call on a cold exit does not force a float into the frame.
- **Two-operand instructions.** A result takes over the register of an operand no longer needed, so `t = x | y` is one `or`. When both stay live, `lea` and three-operand `imul` avoid a move.
- **`rax`** carries a result straight into the next instruction, or to the `return`, without a move through another register.
- **Floats and their stack slots.** A float just stored to a stack slot, or loaded from one, is read again from its register. A store of what the slot already holds is left out.

Instruction selection:

- **Memory operands.** A 32- or 64-bit load used once, by the next instruction, folds into a comparison, an integer operation or an `imul`; an `f64` load into float arithmetic. A byte load that only feeds a branch becomes `cmp byte ptr [m], 0`.
- **Flags of arithmetic.** A comparison with zero uses the flags that `and`, `or`, `xor`, `add` or `sub` already set, also in the next block if nothing else goes there.
- **Comparisons joined with `and` or `or`** right before a branch are two jumps on the flags, without making a bool.
- **Float equality.** A branch on `==` or `!=` of floats is two jumps on the flags, the second for NaN, without making the bool.
- **Division.** A quotient or remainder by a constant is computed in the result's own register. A remainder only compared with zero is not moved out of `rdx`, and by a constant is not computed at all.
- **Short forms:** `test` for comparisons with zero, 8- and 16-bit `cmp` for narrow integers, and 2-byte backward branches.

### Only on AArch64

Register allocation:

- **The value to evict** is the one that ends last.
- **Argument registers.** A parameter stays in the register it arrives in if no call comes before its last use. A call's arguments move as one parallel move, so a value may stay in an argument register up to the call that reads it last.
- **Loop parameters.** Each jump back to a loop writes its parameters again, so a call after a parameter's last read does not count as one it lives across.
- **Registers left over** keep what was last read from or written to the frame, so it is not read again.
- **Landing pads.** A value that no landing pad leads to may stay in a register across a `try_call` of a C function.

Instruction selection:

- **Shifted operands.** A shift by a constant folds into the `add`, `sub`, `and`, `orr` or `eor` that uses it. Two opposite shifts of one value become a rotation, and a shift right with a mask becomes `ubfx`.
- **Constants.** A 64-bit constant that would take more than two instructions is loaded from a literal pool after the code, as are float constants `fmov` cannot make and the addresses of called functions.
- **Zero** comes from `xzr` without loading a constant, and a branch on a comparison with zero is one `cbz` or `cbnz`.
- **`select`** is `csel`, `cset` or `csinc`, depending on its constants.
- **Single bits.** A branch on one bit or on the sign is a `tbz` or `tbnz`.
- **Comparisons joined with `and` or `or`** are made in the flags: the second one is a `ccmp`, which depends on the first. This also works for chains of them, and for floats.
- **`madd` and `msub`** do a multiplication and the addition or subtraction that uses it.
- **Small jump tables,** up to four targets, are a chain of comparisons, which is easier to predict than an indirect branch.

Layout:

- **Landing pads and division traps** are placed after the code that normally runs.

### Not done

- **Optimizations across blocks,** beyond those above: no common subexpressions, loop optimizations or inlining. Some were tried and rejected, and there are no near-term plans for more.
- **Splitting a value's life** between registers and the frame: rejected. In the VM's benchmarks only 1.3% of instructions touch the frame, so it would gain little.
- **Exact liveness:** tried and rejected. The cheaper analysis gave code as fast, for less compile time.
- **Functions without a frame** on paths that make no call: tried on x86-64 and rejected. It saved instructions but no time.

## Layout

| Path | Contents |
|---|---|
| `crates/thinjit` | The compiler: IR, builder, verifier, x86-64 and AArch64 code generation, module and executable memory. Depends only on `libc`. |
| `crates/thinjit-bench` | [Standalone benchmarks](docs/host-benchmarks.md) for the code a bytecode VM generates. Depends only on thinjit. |
| `crates/thinjit-ref` | Development only: thinjit IR translated to Cranelift, a random program generator, the differential test, and the `compare` and `workloads` benchmarks against Cranelift. |
| `docs/design.md` | Goals, the IR, code generation, measurements, what the first user needs, and the plan. |

## Development

```sh
cargo test                                              # all tests, including 400 random functions against Cranelift
THINJIT_DIFF_CASES=20000 cargo test --release -p thinjit-ref   # a longer differential run
cargo run --release -p thinjit-bench                    # compile and run 27 VM workloads
cargo run --release -p thinjit-ref --bin compare        # compile time, code size and run time against Cranelift
```

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

Unless you state otherwise, any contribution you submit for inclusion in thinjit, as defined in the Apache-2.0 license, is licensed as above, without any additional terms or conditions.
