# thinjit design

How thinjit works and why. The measurements are in [benchmarks.md](benchmarks.md). The history of each change, with what it gained or cost, is in the git log and in this file's history (up to 2026-12-20).

## Goal

A backend that turns a low-level IR into machine code as fast as possible, for the JIT of a dynamic-language runtime. Its first user, *the host* below, is a bytecode VM for a Python-like language. thinjit is the host's default backend; its Cranelift backend is kept for its tests.

Compile speed comes first, code quality second. The baseline is current Cranelift, its latest release with `main` checked as well. thinjit has to be competitive with it at `opt_level=speed` and at its fastest settings (`none`, `regalloc_algorithm=single_pass`).

Non-goals:

- WebAssembly or any other standard input. The IR is thinjit's own, shaped by what a JIT for a dynamic language emits.
- Abstractions over memory, objects, allocation, dispatch or garbage collection. The front end writes these out as loads, stores and calls.
- Heavy optimization. An optimization is in scope if it pays for its compile time on JIT workloads. Global value numbering, loop optimizations, inlining and instruction scheduling are not.

## The IR (`ir.rs`)

SSA with block parameters, as in Cranelift.

- **Types:** `i8`, `i16`, `i32`, `i64` and `f64`. Pointers are `i64`. Comparisons give an `i8` of 0 or 1.
- **Instructions:** constants; integer `iadd isub imul umulhi sdiv udiv srem urem band bor bxor ishl sshr ushr ineg bnot`, and `rotr` on `i32` and `i64`; `sadd_overflow`, `ssub_overflow` and `smul_overflow` on `i32` and `i64`, which give the value and an `i8` flag; float `fadd fsub fmul fdiv fneg fabs sqrt trunc nearest floor ceil`; `icmp`, `fcmp`, `select`; `uextend sextend ireduce fcvt_from_sint fcvt_to_sint bitcast`; `load` and `store`, also of 8, 16 and 32 bits with zero or sign extension, and `load_notrap`; `stack_addr`, `stack_load`, `stack_store`; `get_frame_pointer`, `get_stack_pointer`; `atomic_load`, `atomic_store`, `atomic_rmw` (add, sub, and, or, xor, xchg), `atomic_cas`, `fence`, `compiler_fence`; `call`, `call_indirect`, `is_linked`; and the terminators `jump`, `brif`, `br_table`, `try_call`, `try_call_indirect`, `return`, `trap`.
- **Semantics** follow Cranelift's where both have the instruction, so that the differential test can compare them. One deliberate difference: `fcvt_to_sint` does not trap, and gives x86's result for NaN and out-of-range values.
- **Storage:** flat vectors and `u32` handles, with operand lists in one pool and `Signature` storing up to eight parameter or return types inline. A `Function` can be cleared and reused, so building one allocates little.
- **Builder** (`builder.rs`): the names of `cranelift_frontend` (`b.ins().iadd(x, y)`, `create_block`, `switch_to_block`, `append_block_param`), so that porting a front end written for Cranelift is mostly renaming. Blocks are laid out in the order they are first switched to.
- **Verifier** (`verify.rs`): types, block structure, and that each definition dominates its uses. It runs by default and adds about 30% to the compile time. A front end known to make correct IR turns it off (`Module::set_verify(false)`).

**SSA, not mutable registers** (decided 2026-12-08). The front end passes values between blocks as block arguments, and thinjit builds no SSA. The host's emitter was written against Cranelift's builder, so a close IR made the port cheap. A register allocator needs each value's one definition and its last use, which SSA gives without a dataflow pass.

**Narrow arguments of C functions** are the front end's to extend. An `i8` or `i16` argument is passed with unspecified upper bits, while code that rustc and clang compile expects them extended to 32 bits. A `Signature` does not say signed or unsigned, so thinjit cannot choose. Extend the value (`uextend`, `sextend`) and declare the parameter `i32` or `i64`.

**Variables** (`declare_var`, `def_var`, `use_var`) have the names and meaning of `cranelift_frontend`, but are stack slots: `declare_var` makes a zeroed 8-byte slot, `def_var` stores to it and `use_var` loads from it. There is no SSA construction and no sealing (`seal_block` does not exist). The most used variables live in registers for the whole function (below), which gives most of what SSA construction would, at no compile time. Real SSA construction behind the same names stays possible if a front end needs it.

**Rounding.** `trunc` (toward zero), `nearest` (halves to even), `floor` and `ceil` keep infinities, NaNs and the sign of zero, and leave values of 2^52 or more alone. On x86-64 each is one SSE4.1 `roundsd`; without SSE4.1, compiling one fails with `Error::Unsupported`.

**Jump tables.** `br_table` takes the index as unsigned, of its type's width. An index in range jumps through a table of 32-bit offsets in the code; any other goes to the default. Edges with arguments go through a short stub that moves them.

**Atomics** are sequentially consistent, on integers at naturally aligned addresses, without an offset. On x86-64, as in Cranelift: `atomic_load` is a `mov`, `atomic_store` an `xchg`, add, sub and xchg are `lock xadd` or `xchg`, and, or and xor a `lock cmpxchg` loop, `fence` an `mfence`. On AArch64, `atomic_load` is `ldar` (`ldapr` when ARMv8.3-A RCPC is available, or `ldapur` with a folded 9-bit signed offset on ARMv8.4-A RCPC2), `atomic_store` is `stlr` (`stlur` with a folded offset on RCPC2), read-modify-write and CAS are `ldaxr`/`stlxr` loops, and `fence` is `dmb ish`.

## Calls, conventions and frames

Calls are plain `call` and `ret` (`bl` and `ret` on AArch64). There are no tail calls; the host does not need them (decided 2026-12-08).

**Conventions** (`CallConv`):

- `SystemV` is System V on x86-64, on Windows too, and AAPCS64 on AArch64: the platform's C convention, except on x86-64 Windows.
- `Win64` is the C convention of x86-64 Windows, for calling the system's functions and C libraries there. An argument goes by its place among all: the first four in `rcx`, `rdx`, `r8`, `r9` or `xmm0` to `xmm3`, the rest on the stack, in room at the low end of the caller's frame. The caller treats the same registers as clobbered as for `SystemV`, which are more than the callee may change. Only calls have it, on any x86-64 system; compiling a function with it, or a call on AArch64, is `Error::Unsupported`. Variadic functions do not get their floats in integer registers too, as they expect.
- `Internal` is for calls between compiled functions. The callee saves no callee-saved register, even with a `try_call` in it. So a caller treats every register as clobbered by an internal call: values live across it are in the frame, variables in registers are stored before it where they are live after it, and a pinned parameter is read back after it. A `SystemV` function that makes an internal call saves all callee-saved registers.
- `Pinned` is `Internal`, but its first two parameters, which must be integers, are in `rbx` and `r15` (`x19` and `x20` on AArch64) in every function of the convention, for the whole function. The callee gives them back as it got them. A call that passes on the caller's own first one does nothing for it. One that passes the caller's second one plus a constant adds before the call and subtracts after it (`Function::pinned_step`), and the `iadd` makes no code of its own. A call that passes other values loses the caller's (`Function::pins_lost`); they are read back from the frame after it. A function of another convention that calls a pinned one keeps nothing in the two registers (`sets_pins`). This fits a host whose functions all take a context and a pointer into a stack of its own.

`Function::pin_param(n)` keeps one parameter of any function in `rbx` (`x19`) for the whole function in the same way. It must never be written, which SSA parameters are not.

**Frames.** A `SystemV` function keeps a frame pointer (`push rbp; mov rbp, rsp`). An internal function keeps none: its frame is addressed from the stack pointer, `sub rsp, N` at entry and `add rsp, N; ret` at the end, which leaves out three instructions a call. Its frame pointer, as `get_frame_pointer` gives it, is where its return address is (`RETURN_ADDRESS_AT`, 0), and its slots start right under it. A `SystemV` function makes its own `rbp` again after an internal call (`lea rbp, [rsp + N]`), as an unwinder may have changed it. On AArch64 a leaf function of an internal convention stores no return address, and one without slots has no frame.

**Exceptions.** `try_call` and `try_call_indirect` end a block and have two destinations. On return, the call's result (at most one) and then the normal edge's arguments go to the normal block's parameters. On unwinding, execution goes on at the landing pad block with the pad edge's arguments, which are values from before the call.

The unwinder is the runtime's own. thinjit gives it what it needs:

- **The pad:** `Module::landing_pad(return_address)` gives the pad of a `try_call` whose call returns there, or `None`.
- **The frames:** `Module::frame_at(return_address)` gives the caller's `Frame`: its size, which is how far the caller's return address is above the callee's, and `return_at`, how far its frame pointer is under that. The walk starts from `get_frame_pointer` in the raising frame. A host with tables of its own takes the same from `CompiledFunction::frame`.
- **Resuming:** set `rbp` (`x29`) to the frame pointer of the frame being resumed and jump to the pad. The pad sets the stack pointer itself. Every other register is clobbered.

This works because no value live across a `try_call`, or passed on its edges, is in a register: those are in the frame. A `SystemV` function with a `try_call` saves the callee-saved registers in its prologue and restores them before it returns, so that its caller gets them back even after a landing pad. Values in callee-saved registers across plain calls belong to frames that unwinding abandons. Variables in registers are stored before a `try_call` and read back at its pad. An exception: on AArch64 a value that no landing pad leads to may stay in a callee-saved register across a `try_call` of a C function (`pad_reads`).

**For a host that walks frames.** `create_frame_slot(size)` makes the stack slot right under the frame pointer, `[fp - size]`, for what the host keeps in each frame. `CompiledFunction::internal_calls()` gives, for each internal call, the offset it returns to and its source location, so that a return address tells which call a frame made. Tools that walk by `rbp`, such as `perf record --call-graph fp`, do not see through internal frames.

**Entries besides the first.** `create_entry_block(sig)` makes a block that is an entry of its own, with a signature of its own in the function's convention. Its parameters are `sig`'s, less the pinned parameter, which it shares with the first entry. The verifier computes dominators from a root above all entries, where the pinned value is defined. Nothing may branch to an entry. Each entry gets the whole prologue: the frame (the same size for every entry, so the epilogue and the unwinder need nothing new), the saved registers, the zeroed slots, and its parameters moved from where they arrive. `CompiledFunction::entries` gives the offsets. The host uses one to skip the dispatch at the start of its functions when compiled code calls them.

## Code generation

There is no optimizing pass over the IR. Each backend (`x64/mod.rs`, `aarch64/mod.rs`) makes three passes over a function:

1. **`analyze`**, a few linear walks. They number positions in layout order: each block's start has a position, then each instruction. For each value they note where it is first and last met (`Span`) and how often it is used. They also find the constants, the loops (a branch to a block laid out at or before it), the calls, whether every block comes after its dominators in the layout, and the instructions that make no code. Small passes after it decide merges: addresses folded into loads and stores (`fold_addrs`), stores forwarded to loads (`forward_loads`), loads of what was just stored (`Known`), bit tests (`fold_bit_tests`), comparisons tested twice (`split.rs`).
2. **`place_values`**, one walk over the values in the order their intervals start: linear scan (Poletto and Sarkar). Each value gets a register or a slot in the frame for its whole life.
3. **`block_code`**, one pass over the blocks in code order, emitting each instruction (`inst`). The only fix-up afterwards patches jumps.

Both backends work this way and share most techniques, though each has its own code. Folding constants (`fold.rs`), division by constants (`divide.rs`) and the comparisons tested twice (`split.rs`) are shared.

### Liveness without dataflow

A value's interval runs from the first to the last position that defines, reads or, for a block parameter, writes it: each branch to a block writes its parameters. That is exact for a value used in one block. For others it is right except around loops:

- A value used in one block only is never widened.
- A value met in several blocks is widened over the loops it may be live around. If every block comes after its dominators in the layout, which one pass over the edges checks, a value defined inside a loop is not live around it: from the loop's head every path to a use passes the definition. So it is widened only over the loops that start after it is first met. Otherwise it is widened over every loop it overlaps. Unreachable blocks do not count for the check.
- Values are taken in the order of their intervals' starts. The few that start before they are first met (widened backwards) are sorted and merged into the rest; all others come in order from `analyze`, so no sort is needed.
- An interval is one range in layout order, so it may hold calls the value is not live across, such as those on a slow path that goes elsewhere. `live_across_calls` asks, for each call in the interval, whether the value is read on a way on from it. The search goes breadth-first to the block of the value's last use and stops there; it skips blocks outside the interval and the one that defines the value, and gives up after 128 instructions with the answer "live". A value met in one block only is live across every call in its interval, which is answered at once. This is on x86-64 only (see "Tried and not kept").

Exact liveness (walking back from each use to the definition) was built and dropped (2026-12-09). With the dominance check it gave no faster code, and it cost 15–25% of the host's compile time. An allocator built on it was dropped too (2026-12-21, see "Tried and not kept").

**Cold blocks.** The layout stays as the front end built it, and values are placed by it. Only the code goes in another order (`Function::code_order`, made by `FunctionBuilder::finalize`): blocks marked with `set_cold_block`, and those reached from an entry only through them, go after the rest. Moving cold blocks in the layout itself made every slow path's jump back look like a loop around all the hot code in between.

### Register allocation

- **Linear scan over the whole function.** A value keeps its register from its first use to its last. When none is free, one value goes to the frame for its whole life. There is no splitting. Values in the frame share slots when their lives do not overlap.
- **Values that live across a call** get a register the callee keeps. Across a `try_call` or an internal call they are in the frame, since a landing pad or an internal callee can overwrite all registers.
- **A result never takes an operand's register,** as an interval ends at its last use and a register goes only to one that starts after it. The exception is deliberate: a result may take over the register of an operand that dies at that instruction (`dying`), and that register cannot be evicted again at the same position (`taken`).
- **Fewer moves.** A block parameter prefers the register of a value passed for it, and a value passed to a call prefers its argument register. A parameter of an entry stays in the register it arrives in if nothing writes that register before its last use, or only a call that it is that same argument of. Moves on a branch are done in an order that overwrites nothing still needed, with a scratch register to break a cycle.
- **Values for the next round** (`join_params`). The `i + 1` of a loop is computed in the register of `i` when `i` is not read after it, so the jump back has nothing to move. The same holds for other values passed to a block at the end of the one they are computed in. A conditional branch goes straight to its target when its arguments are all in place (`no_moves`, `same_place`).
- **Variables** in registers (`choose_var_regs`): the ones used most, at least four times, zeroed 8-byte slots read and written only whole, at one type and never addressed, have registers for the whole function. A value stored to one is computed in its register. Around a call that overwrites their registers, only those still needed after it are stored and read back.
- **Store forwarding** (`forward_loads`). A stack slot used fewer than four times passes the stored value straight to later loads, within a block and into blocks with one predecessor. Slots used more are left to the variables in registers. A store that no load needs any more is dropped.
- **Loads of what was just stored** (`Known`, `take_known`), or loaded, take the value from its register, also in the blocks that follow if each is entered only by falling out of the one before. The same place is the same address value and offset, or two addresses read from the same stack slot with no write between and no one holding the slot's address. A store through any other address, a call, an atomic access or a fence ends what is known; `compiler_fence`, which makes no code, is there only for that: a load after it reads a word again that another thread may have changed. At most 8 places are known at a time.
- **Unused results** are not computed. Walking the values backwards, an instruction that only makes a result nobody uses makes no code, and its operands lose a use. Divisions, which may trap, and loads are kept, except `load_notrap`. A store into a slot nothing reads makes no code either, and frees its value.
- **Pinned parameters** stay in one register for the whole function.

The registers:

| | x86-64 | AArch64 |
|---|---|---|
| Integers that live across a call | `rbx`, `r12`–`r15` | `x19`–`x28` |
| Other integers | `r10`, `r11`, `rsi`, `rdi`, `r8`, `r9`, `rdx` | `x9`–`x15`, `x0`–`x7` |
| Floats that live across a call | none: they are in the frame | `d8`–`d15` |
| Other floats | `xmm8`–`xmm15` | `d18`–`d31`, `d0`–`d7` |
| Variables, at most | 3 integers, 3 floats | 5 integers, 6 floats |
| Pinned parameter; the second one of `CallConv::Pinned` | `rbx`; `r15` | `x19`; `x20` |
| Scratch | `rax`, `rcx`, `xmm0`–`xmm7` | `x8`, `x16`, `x17`, `d16`, `d17` |

A value that lives across no call can have a register from either row. On x86-64 `rsi`, `rdi`, `r8` and `r9` go only to values whose interval meets no call, `try_call` or atomic read-modify-write, so that setting up a call never overwrites one; `rdx` only to values whose interval meets no division, call or `select`. AArch64 never uses `x18`, which macOS and Windows reserve.

### Code generation on both

- **Constants** go into the instructions that use them where they fit. Operations on two constants are computed while compiling, and operations such as `x + 0` and `x * 1` need no arithmetic.
- **Addresses.** Stack-slot addresses, constant offsets and scaled indexes fold into the loads and stores that use them.
- **Flags.** A branch or `select` after a comparison or an overflow check uses its flags, also into a block that the code falls through to (`falls_into`). Flags live on over loads, stores and constants. `x & y` tested for zero is a single instruction where it can be, also for one bit of 64.
- **Division by a constant** is a shift or a multiplication (`divide.rs`). A front end that knows the dividend is below 2^63 can do better with `umulhi`, the upper half of a product of two `i64`s: a multiplier of 64 bits is then always enough, with no correction after it. On x64 its second operand, if a constant, is made in `rax`, and takes no register.
- **Multiplication** by some constants is a shift or an addition.
- **Jumps.** A block that only jumps on has no code; branches to it go straight to its target (`thread_jumps`). A branch with both ways to one place is no branch.
- **The quotient and the remainder** of the same operands share one division.
- **Near calls** (see "The module").
- **Loops with one branch.** A short test at the head of a loop is repeated at its end (`small_head`), so a round takes one branch and not two. A branch at the end of a loop goes back to its start itself, and jumps on only to leave.
- **A comparison tested twice** (`split.rs`). `if t == 3 || t == 5 { if t == 3 { … } else { … } }` is two comparisons, each with a branch to where control goes in the end. No bool is made, and the block that only tested again has no code.
- **Innermost loops** start at a multiple of 64 bytes on x86-64, 32 on AArch64 (`LOOP_ALIGN`), and so does a function that has one. A loop whose ways back are all repeated heads is aligned after its head, so that a round does not run through the padding.

### Only on x86-64

Each instruction reads its operands into fixed scratch registers where it must (`rax`, `rcx`, `rdx` for division and shifts), computes in its result's register where it can, and otherwise in `rax`.

Register allocation:

- **The value to evict** is the one used least, counting uses in loops eight times. A tie goes to the one that ends last.
- **Two-operand instructions.** As a result takes over the register of an operand that dies there (`dying`, on both), `t = x | y` is one `or`. When both stay live, `lea` and three-operand `imul` avoid a move.
- **`rax`** carries a result straight into the next instruction, or to the `return`, without a move through another register. A result read only by the next instruction, from `rax` or the flags, is never stored (`unread`).
- **What a function returns** is computed in `rax` from its first load on (`place_returned`): the value returned, and back along first operands, while each is used once, by the next instruction that makes code. A branch on overflow to cold code may come between. The load the chain starts from may also be read by a check before it, such as a test of a bit (`rax_is_free`). No other value is given `rax`.
- **A frame made late** (`frame_late`). An internal function whose calls are all in cold blocks that end it moves `rsp` only there. Elsewhere, what it keeps is in the 128 bytes under `rsp` that System V leaves alone, so not on Windows, nor for a larger frame, landing pads, or a function that reads the stack pointer. `Frame::size` is that of the frame made, as only a call's return address is looked up. A small function whose slow path calls the host has no `sub` and `add` of `rsp` on its fast path.
- **Floats and their stack slots.** A float just stored to a stack slot, or loaded from one, is read again from its register (`xmm_slot`). A store of what the slot already holds is left out.

Instruction selection:

- **Memory operands.** A 32- or 64-bit load used once, by the next instruction, folds into a comparison, an integer operation or an `imul`; an `f64` load into float arithmetic. A byte load that only feeds a branch becomes `cmp byte ptr [m], 0`. Not `cmp [mem], imm` before a branch: that pair does not macro-fuse, and was slower.
- **Flags of arithmetic.** A comparison with zero uses the flags that `and`, `or`, `xor`, `add` or `sub` already set, also in the next block if nothing else goes there. `and`, `or` and `xor` of 8-bit values work on the low byte, so that their flags say whether it is 0.
- **Comparisons joined with `and` or `or`** right before a branch are two jumps on the flags, without making a bool.
- **Float equality.** A branch on `==` or `!=` of floats is two jumps on the flags, the second for NaN, without making the bool.
- **Bits.** `x & c` read only by a branch is `test`; with one bit set too high for an immediate, `bt`. So is `(x >> n) & 1`, a bit whose place is a value (`shifted_bit`): no shift by `cl`, and `rcx` stays free if `n` has a register. `x & 0xff` and `x & 0xffff` into another register are one `movzx`. A constant with one bit set or clear, too high for an immediate, used by `and`, `or` or `xor`, is a `btr`, `bts` or `btc` (`changed_bit`). In those cases the constant itself makes no code. `(x & m) == c`, with all bits of `c` in `m`, is `((x - c) & m) == 0`: a `lea` and a `test` where `x` would have to be copied (`masked_equal`).
- **Division.** A quotient or remainder by a constant is computed in the result's own register, and a remainder can take over the register of a dividend that dies there. Rounding towards zero adds 1 to a negative quotient: for a divisor above 0 the sign comes from the dividend, which is ready before the product, not from the quotient after it. A remainder only compared with zero is not moved out of `rdx`, and by a power of two is not computed at all: a `test` of the low bits stands for it. A divisor in a register or slot is used directly.
- **`select`** between constants 1, 2, 4 or 8 apart is `movzx; lea`.
- **Short forms:** `test` for comparisons with zero, 8- and 16-bit `cmp` for narrow integers, and 2-byte backward branches. Forward branches stay long.

### Only on AArch64

Register allocation:

- **The value to evict** is the one that ends last.
- **Argument registers.** A call's arguments move as one parallel move, so a value may be in any argument register up to the call that reads it last. On x86-64 only in the one it is passed in.
- **Loop parameters.** Each jump back to a loop writes its parameters again, so a call after a parameter's last read does not count as one it lives across (`use_hi`).
- **Registers left over** keep what was last read from or written to the frame, so it is not read again (`kept_regs`).
- **Landing pads.** A value that no landing pad leads to may stay in a register across a `try_call` of a C function (`pad_reads`).

Instruction selection:

- **Shifted operands.** A shift by a constant folds into the `add`, `sub`, `and`, `orr` or `eor` that uses it. Two opposite shifts of one value become a rotation, and a shift right with a mask becomes `ubfx`.
- **Constants.** A 64-bit constant that would take more than two instructions is loaded from a literal pool after the code, as are float constants `fmov` cannot make and the addresses of called functions.
- **Zero** comes from `xzr`, and a branch on a comparison with zero is one `cbz` or `cbnz`.
- **`select`** is `csel`, `cset` or `csinc`, depending on its constants.
- **Single bits.** A branch on one bit or on the sign is a `tbz` or `tbnz`. These reach only 32 KiB, so a function where one does not reach is compiled again without them.
- **Comparisons joined with `and` or `or`** are made in the flags: the second one is a `ccmp`, `ccmn` or `fccmp`, which depends on the first. Chains work too. A comparison is joined with its branch across a jump that makes no code (`follows`, `runs_on`).
- **`madd` and `msub`** do a multiplication and the addition or subtraction that uses it. A product checked for overflow is made in its own register, low half first.
- **Small jump tables,** up to four targets, are a chain of comparisons, which is easier to predict than an indirect branch.
- **RCPC/RCPC2 atomics.** Runtime feature detection selects `ldapr` (ARMv8.3-A RCPC) for `atomic_load` and indirect call cell loads, and `ldapur`/`stlur` (ARMv8.4-A RCPC2) to fold a single-use `iadd` with a 9-bit signed offset (`-256..=255`) into `atomic_load` and `atomic_store`, avoiding `ldar` store-load stalls while falling back to `ldar`/`stlr` on ARMv8.0-A.
- **Layout.** Landing pads and division traps are placed after the code that normally runs.

### Tried and not kept

Each was built, measured and dropped. The numbers are in the git history.

- **Exact liveness:** no faster code than the dominance check, for 15–25% more compile time on the host.
- **Maintaining the prepass while building the IR (2026-12-09):** updating liveness/use-count metadata incrementally as each instruction is appended, falling back to the walk on out-of-order edits, saved 14–17% of compile time alone but slowed IR building by 10–41% (47% in the host), making build + compile 1.2–5.7% slower in thinjit and 15.5% slower in the host. The same steps cost more interleaved with a front end's work than in one tight loop.
- **Register allocation over exact live ranges (2026-12-21),** on x86-64, to remove copies. Each value got its live ranges, with holes, at three points per instruction (reads, a call's clobbers, writes), so a result could take the register of an operand read for the last time. Values a copy joins (an operand and the result it dies into, a branch's argument and the parameter) were grouped when their ranges did not meet, those in loops first; each group took a register free over all its ranges, or was split up again. The code was 0.5% smaller, and fell by 0.25% in instructions and 0.5% in cycles on the host's benchmarks (typed_particles 4% faster). But compiling took twice as long, so the host as a whole got 2% slower. The copies left are set by the code each instruction needs, not by which register a value gets: a copy before a two-operand instruction whose source is still needed (shifts, overflow checks, tag tests), and values going into and out of `rax` and `rdx`.
- **Splitting a value's life** between registers and the frame: in the host's benchmarks only 1.3% of instructions touch the frame.
- **Values across calls in `r10` and `r11`,** saved around each call: no gain on the host, more compile time.
- **Functions without a frame** on paths that make no call: 5–8% fewer instructions in small recursive functions, no time saved.
- **Short forward jumps:** smaller code, no faster, and branches that moved were mispredicted more.
- **Padding loop heads to 16 bytes,** and other padding for particular benchmarks: where code lands moves single benchmarks by ±5–15% either way, and no general rule came out of it.
- **`movsd` for floats moved between slots on edges:** store forwarding of `xmm` registers was slower.
- **Pairs of loads and stores** (`ldp`, `stp`) on AArch64: fewer instructions, slower on the Cortex-A76, no gain on Axion.
- **What each backend does alone, tried on the other (2026-12-21).** Kept: an entry's parameter staying in the register it arrives in, on x86-64. Not kept:
  - `pad_reads` on x86-64: the same code for the host, and its walk took up to 4% more compile time.
  - Small jump tables as chains of comparisons on x86-64: the dispatch benchmark took 1.12 times the cycles, and the host gained nothing.
  - `live_across_calls` on AArch64: nearly every value it frees crosses an internal call, since callee-saved registers rarely run out. 0.2–0.5% fewer instructions on the host, for 1.2–2% more compile time.
  - Eviction by uses and loops on AArch64: the same code in all of the host's programs and benchmarks, as evictions are rare with 27 registers.
- **Checked and not built (2026-12-21),** as the code they help is not there:
  - On x86-64, `kept_regs`: 173 reads of a slot whose value a register still held, in all of the host's code, only 11 of them in functions with a caller-saved register to spare. Rotations: the host's opposite shifts are by 62 and 3, which is not one. (It now asks for rotations as such: `rotr`, 2026-12-28.)
  - On AArch64, a remainder by a power of two compared with zero as a `tst`: the host and the benchmarks divide by no power of two. Flags of `adds` or `subs` for a comparison with zero: about 21 places in the host's code, as `cbz`, `tbz` and `tst` cover the rest. The extended-register `cmp` for 8- and 16-bit comparisons: the host compares no two such registers.
- **From a profile of the host's compiled code (2026-12-21),** on x86-64:
  - What is known after a block carried across a branch to a block with one way in, laid out later (only fall-through is followed): 0.12% fewer instructions on the host, but collatz got slower. Its odd path's reload went, while the value now lived over the more common even path laid out between, and a shift there could no longer take its register. Limited to values live there anyway, it changed 4 of 278 functions, for 0.8% more compile time.
  - `bt x, 63; adc rdx, 0` for the rounding of a quotient by a constant, one instruction less than the kept form: fizzbuzz 7% slower on a P-core, where `bt`, `adc`, shifts and branches share two ports.
  - Three-operand AVX forms of float arithmetic, saving a copy: within 1% on the float benchmarks (mandelbrot 1.2% faster), as copies are eliminated at rename; it would need CPU detection and both paths tested. BMI2's `shlx` and the like take the count in a register only, so they cannot replace a copy and a shift by a constant.
  - BMI2 for a bit test and for shifts by a value, timed by hand in a loop (2026-12-24, i7-13620H, cycles a round on a P-core and an E-core), and not built. A test of a bit in a bitmap, nine instructions ending in `bt r, r`: 4.1 and 5.1. With `rorx` for its copy and shift by a constant (`bt` reads the low bits only, so a rotation will do): 3.95 and 5.1. With `bt [mem], r`, six instructions: 8.3 and 13.0. A copy, a move to `rcx` and `shr r, cl`: 1.9 and 3.0; `shrx`: 1.7 and 3.2. Shorter code, but no faster beyond a few percent of the sequence, for CPU detection and both paths tested.
  - VM registers in SSA values (slots at constant offsets from a pinned parameter, stores deferred to calls, returns and the edges into cold blocks), as a prototype: collatz 20%, pool_map 7.5% and threads_cpu 3.7% faster, but leibniz 10% slower and more instructions overall. Two things stand in the way. The promoted values need registers, and linear scan in layout order gives loop-carried block parameters stack slots, so memory traffic moves from the VM's frame to the stack, plus copies on the edges. Also the front end must mark every access that may touch its frames: the host also writes them through other pointers (a generator's yield, into its resumer's register), so a flag cannot be inferred. Tried again with the allocator over exact live ranges below, used only in functions with promoted values (2026-12-21): the extra instructions went, and promotion then saved them (leibniz 2.7%, collatz 2.2%, pool_map 3.2%, xorshift 12.7%; nested_loops, which had been 40% worse, within 1.5%), but threads_cpu was still 7.6% worse. So the allocator was the first obstacle; the marking by the front end is still needed.

### Keeping compile time down

- No allocation per instruction. Buffers live in `Codegen` and `Compiler` and are refilled for each function; `Function::clear` reuses the IR's.
- Every search has a budget, so large functions stay linear: `live_across_calls` 128 instructions per value.
- Positions and intervals come from the walks that are made anyway. Calls and loops are found with cursors that move forward as the values do, not with searches.
- Checks are made only where they can be true: bit constants only if `analyze` saw one, the `rax` shortcut for a return only near the returned value.
- Compile time is judged on two sets: the host's own functions, replayed, and the random functions of `compare`. An optimization for the host's patterns can cost much on functions that do not profit, and the host's functions alone do not show it.

## The module (`module.rs`, `compiled.rs`)

**Compiling apart from installing.** `Compiler::compile(&Function) -> CompiledFunction` needs no module, so it can run on any thread. The result holds no addresses: each call carries a relocation (`Reloc`). `Module::install(id, &compiled)` checks the declaration, the signature and the callees, copies the code into the pending batch and patches its calls. `finalize` puts the batch into executable memory. `define_function` is `compile` and `install` in one, reusing the module's buffers. `Module::relocated(&compiled, base)` gives the code as it runs at `base`, for listings.

**Listings.** Every instruction carries a `SourceLoc` (`FunctionBuilder::set_srcloc`). `CompiledFunction::srclocs()` gives byte spans by source location, `data_ranges()` the jump tables a disassembler must not decode, `cold_start` where the cold code starts. `cargo run -p thinjit-ref --bin listing` shows a random function's IR with its machine code.

**Calls of module functions go through a cell**, `movabs rax, cell; call [rax]` on x86-64 and `ldr x16, lit; ldapr/ldar x16, [x16]; blr x16` on AArch64, so that a function can be defined again and callers pick up the new code. External functions are called by address.

**Near calls.** `Module::with_code_near(anchor)` reserves address space within reach of an address in the host's code: 1 GiB on x86-64, where `call rel32` reaches 2 GiB, and 64 MiB on AArch64, where `bl` reaches 128 MiB. It tries random aligned addresses in that window first, so the code's address stays random, then every reservation-sized step from the ends inward. External functions within the window are called with one `call rel32` or `bl` (`Module::near_calls`, `Compiler::set_near_calls`). When the window is full, code without near calls goes anywhere. On x86-64 code with near calls then fails to finalize; on AArch64 it goes anywhere too, its calls through stubs added after it (`reach_from_afar`).

**Links.** `declare_link(name, sig)` declares a function that stands for another, set and changed later with `set_link`: for calls of functions not compiled yet. `is_linked` tests whether one is set. With near code, an `is_linked` read only by the `brif` right after it is one 5-byte instruction (4 on AArch64): a jump while the link is not set, a `nop` once it is; the call is a direct call. `set_link` rewrites both in place at every use. Elsewhere the test and the call read the link's cell. `set_link_to_entry` has a link stand for an entry that `add_entry` added to a function: a host can so call past the checks of arguments that a function starts with, where the caller knows they pass. When a linked target is defined again, the link keeps pointing to the old code until `set_link` (or `set_link_to_entry`) is called again. Rewriting makes the page writable for a moment, so a host must not set links while other threads run the module's code.

**Frames.** Each `finalize` adds its functions' frames to a list, in address order, and one entry for the batch to a map by address. `frame_at` finds the batch and then the function in it.

**Threads.** `Module` is `Send` and `Sync`. Changing it (`declare_*`, `define_function`, `install`, `finalize`, `set_link`, `set_link_to_entry`) takes `&mut`; calling its code, `get_function`, `landing_pad` and `frame_at` take `&`. Redefinition is safe while other threads call: new code goes into fresh memory, made executable (and on AArch64 Linux synchronized across cores with `membarrier(MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE)`) before the cell is set with a release store, and a call reads the cell once (with an acquire `ldapr`/`ldar` on AArch64), so it runs either the old code or the new. Old code stays mapped until the module is dropped, and no thread may run it then.

## Platforms

- **x86-64 Linux:** System V.
- **x86-64 Windows:** experimental (2027-01-01), tested on GitHub's runners (`.github/workflows/windows.yml`, with MSVC's toolchain) and under Wine (`x86_64-pc-windows-gnullvm`). `CallConv::SystemV` is System V there too, not Windows' convention. Rust declares what compiled code calls, and the types it calls compiled code by, with the macro `system_v!`, which gives `extern "sysv64"` there and `extern "C"` elsewhere; rustc then saves the registers that Windows has a callee keep and System V does not. C functions are called with `CallConv::Win64`. Each page of a frame of one or more is touched before `rsp` moves (`make_frame`), and no function uses the memory under `rsp`. Windows is told how each function's prologue made its frame (`unwind.rs`), a table for each `finalize`, taken back when the module goes: so a fault in compiled code, or a Rust panic in a function it calls (`extern "sysv64-unwind"`), finds the handlers further up the stack, and debuggers see past it. A panic does not stop at landing pads, which are the host's unwinder's. Later entries have the first one's information, which does not describe the instructions of their own prologues. Wine passes the test of large frames without the probes too, so the workflow also checks that the test fails without them on Windows itself.
- **AArch64 Linux:** ARMv8.0-A baseline (with runtime detection of ARMv8.3-A RCPC and ARMv8.4-A RCPC2 for atomics and cell loads), AAPCS64.
- **macOS on Apple Silicon:** the AArch64 backend unchanged, tested on GitHub's runners (`.github/workflows/macos.yml`, started by hand). Open: `Module::with_code_near` gets no address space near the anchor there, so calls go through their addresses, and the three tests in `run.rs` that expect near calls fail, at times a fourth (see the FIXME in `module.rs`). Open: memory is mapped without `MAP_JIT`, which a signed application with the hardened runtime would need, with `pthread_jit_write_protect_np`. Apple's convention extends `i8` and `i16` arguments to 32 bits in the caller, which a callee may rely on; as everywhere, that is the front end's to do (above).
- **Windows on Arm:** experimental, not maintained.

## Testing

- `crates/thinjit/tests/run.rs` runs every instruction against Rust's semantics, edge cases included, and each merge the code generators make with the cases its conditions turn on. It also unwinds through real frames with a small unwinder, and runs atomics on several threads. `threads.rs` exercises concurrent compilation, redefinition and execution; `windows_unwind.rs` checks Windows unwind tables and exceptions; `review_repros.rs` and `gap_repros.rs` hold regression tests from audits.
- `crates/thinjit-ref/tests/differential.rs` compiles random functions (`generate.rs`) with thinjit and Cranelift and compares their results. The generator makes what the optimizations look for: loops, calls on slow paths, layouts where a block comes before its dominator, pinned and internal conventions, several entries, joined comparisons, loops that a `try_call` or a jump table closes, and more. Each function returns a mix of every value its last block can see. Direct `try_call`s land at their pads one time in four: the helper they call unwinds to the pad when its result is a multiple of 4, clobbering the callee-saved registers as an unwinder does, and Cranelift's translation branches to the pad then.
- `crates/thinjit-ref/tests/pairs.rs` tries every instruction that makes a value before every one that can read it, against Cranelift, with the constants and block boundaries that the merges care about.
- `crates/thinjit-ref/tests/memory.rs` makes random chains of loads and stores through addresses that may be the same, for the loads of what was just stored.
- `x64/asm.rs` and `aarch64/asm.rs` test their encodings against the bytes an assembler gives, and `aarch64/mod.rs` tests baseline and RCPC/RCPC2 atomic codegen modes.

A change to code generation is checked by planting bugs in it: a test that cannot tell the broken code from the right one is missing a case, and the generator is made to reach it.

## What is missing

- More than 6 integer (8 on AArch64) or 8 float parameters, and more than one result: `Error::Unsupported`.
- `f32`, `i128` and vectors: not planned.
- Large frames are not probed, but for Windows: elsewhere a frame larger than the guard page can step over it.
- Optimizations across blocks beyond those above: no common subexpressions, loop optimizations or inlining.
- On x86-64, floats that live across a call get no register, as System V keeps no `xmm` register; they are in the frame.
- On x86-64, `rax` is given only to what leads straight to a `return` (`place_returned`), so a call's result, or most values returned from another block, are moved through it.
