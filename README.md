# thinjit

A small and simple compiler backend in Rust, built for compilation speed rather than code quality. It compiles an explicit, low-level SSA IR to x86-64 machine code in executable memory. It is meant as a pluggable JIT backend for things like dynamic-language runtimes. For easy integration its API follows Cranelift.

It compiles 14–20 times faster than Cranelift, and its code runs about as fast as Cranelift's optimized code, or faster on large functions. thinjit performs only cheap optimizations (below).

On random test functions (`compare`, 2026-12-11, on a performance core). Cranelift's times include translating thinjit's IR into Cranelift's, about 5% of them. Much of what these functions compute is never used, which thinjit gives no code since that day; real code gains less from that:

| | 2000 small functions | 200 medium | 10 large |
|---|---|---|---|
| thinjit's compile time | 18.7 ms (75 ns per instruction) | 14.7 ms (85 ns) | 10.0 ms (83 ns) |
| Cranelift's, unoptimized / optimized | 17× / 20× as long | 16× / 18× | 14× / 15× |
| thinjit's code's run time, against Cranelift's optimized | 1.02× | 1.01× | 0.76× |

A bytecode VM's 65 benchmarks take about 3% less time with thinjit than with Cranelift's optimized code (geometric mean, 2026-12-10; compiling included, in the background with Cranelift): 37 of them are faster, the slowest takes 1.3 times as long.

**Status (2026-12-09):** compiles integer, float, memory, atomic, call, jump-table and exception-handling (`try_call`) instructions on x86-64 Linux.

See [docs/design.md](docs/design.md) for the design and the measurements.

## How it compiles

One pass over the blocks in layout order, after a prepass over the instructions that records, for each value, where it is first and last used and whether more than one block uses it. Nothing is rewritten: there is no optimizing IR pass. What it does instead is cheap, and done while emitting code.

### Register allocation

- **Linear scan over the whole function** (Poletto and Sarkar), with no sort, in one walk over the values. Integers live in registers, block parameters included; each block argument moves straight into its parameter's register.
- **Intervals** run from where a value is first met to where it is last met, in layout order. A branch back to an earlier block closes a loop, and a value used in more than one block is widened over the loops that start after it is first met: one defined inside a loop is not live around it. That holds when every block comes after its dominators in the layout, which one pass over the branches checks; otherwise values are widened over every loop they overlap. This avoids a dataflow pass, at the price of some values looking live longer than they are.
- **Eleven registers.** `rbx` and `r12`–`r15` hold values live across a call; the function saves those it uses. `r10` and `r11` hold the rest, and so do `rsi`, `rdi`, `r8` and `r9` for values that no call or atomic meets, their end included (so setting up a call never overwrites one). `rax`, `rcx` and `rdx` are scratch.
- **A pinned parameter** (`pin_param`): one the code reads through everywhere, such as a context pointer, lives in `rbx` for the whole function, even across `try_call`s; the prologue also writes it to a slot, which landing pads read it back from.
- **Registers taken over.** A result takes the register of an operand whose interval ends there, so `t = x | y` is one `or`, with no move before it; a block parameter takes that of its argument. The other operand will do where the two may be swapped.
- **When none is free,** the value whose interval ends last goes to a stack slot for its whole life; nothing is split.
- **Floats in `xmm` registers.** A float whose interval contains no call lives in `xmm8`–`xmm15` (every `xmm` register is the caller's to save); float arithmetic computes straight into the result's register. `xmm0`–`xmm7` are scratch and carry arguments.
- **Variables** (`declare_var`): the three integer ones used most live in `r13`–`r15` for the whole function, and the three float ones in `xmm15`–`xmm13`, written to their slots around each call and read back after it. The others are stack slots. Reading one that lives in a register makes no code: its register is used directly, until the variable is written.
- **In memory:** floats live across a call, and values live across a `try_call`, whose landing pad is reached with registers clobbered.

### Instruction selection

- **Computing in place.** A result is computed in its own register: `mov r13, r12; add r13, rbx`, or `lea r13, [r12 + 8]`. Operands are read straight from their registers, and loads and stores use the address's register as the base.
- **Constants as immediates.** An `iconst` that fits in 32 bits makes no code; its uses take it as an immediate (`add r10, 31`, `cmp rbx, 7`, `mov qword ptr [rbp-16], 5`).
- **Values in slots go through `rax`,** and the last result stays there: the next instruction takes it from `rax` instead of reloading it. A result read only by the next instruction, once, from `rax` or the flags, is never stored.
- **Unused results.** An instruction whose result nothing reads, and which does nothing else, makes no code, nor does what is computed only for it.
- **Flags reused.** A `brif` or `select` after a comparison or an overflowing add, subtract or multiply, with only loads, stores and constants between, uses the flags it left (`jl`, `jo`, `cmovo`); so does comparing such a bool with 0. A bool that only branches and selects read needs no `movzx`.
- **Constants folded.** An add, compare or the like of two constants makes no code; its result is a constant too.
- **Division by constants** is a shift, or a multiply by a magic number, never `idiv`. A quotient and a remainder of the same operands, side by side, share one division.
- **Two-instruction patterns.** `x & c` compared with 0 is `test`. A constant is stored as an immediate. A jump table with one entry is a compare. A `select` by a bool of two constants 1, 2, 4 or 8 apart is a `lea`.

### Control flow and frames

- **Fall-through branches.** A jump to the next block is dropped, and a `brif` whose else block comes next is one conditional jump.
- **Small frames.** Values whose intervals do not overlap share a slot, and short offsets fit in a byte.
- **Callee-saved registers** are saved only when used, except in functions with a landing pad, which save all five.

### Not done

- Exact liveness. It was tried: it ran no faster than the approximation above and cost up to a quarter of the compile time (see [docs/design.md](docs/design.md)).
- More than three variables in registers, and the argument registers, `rcx` and `rdx` for values.
- Splitting a value's interval, or saving a register around a call. Little would come of it: in a bytecode VM's 65 benchmarks, 1.3% of the instructions run read or write the frame (2026-12-10).
- Instruction selection over longer patterns.
- Placing cold blocks last. It was tried and made no difference, so Cranelift's `set_cold_block` has no counterpart.
- Anything across blocks beyond register allocation: no common subexpressions, no loop optimizations, no inlining.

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

## Layout

| Path | Contents |
|---|---|
| `crates/thinjit` | The compiler: IR, builder, verifier, x86-64 code generation, module and executable memory. Depends only on `libc`. |
| `crates/thinjit-ref` | Development only: thinjit IR translated to Cranelift, a random program generator, the differential test, and the `compare` benchmark. |
| `docs/design.md` | Goals, the IR, code generation, measurements, what the first user needs, and the plan. |

## Development

```sh
cargo test                                              # all tests, including 400 random functions against Cranelift
THINJIT_DIFF_CASES=20000 cargo test --release -p thinjit-ref   # a longer differential run
cargo run --release -p thinjit-ref --bin compare        # compile time, code size and run time against Cranelift
```
