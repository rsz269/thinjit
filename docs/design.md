# thinjit design

**Status:** started 2026-12-08. Tier 0 works for the instruction set below. Sections marked *proposal* are not decided.

## Goal

A JIT compiler that turns a low-level IR into x86-64 machine code as fast as possible, for use as the JIT backend of a dynamic-language runtime. Its first user, called *the host* below, is a bytecode VM for a Python-like language that also has a Cranelift backend. Compile speed comes first and code quality second. The baseline is the current Cranelift: its latest release, now 0.138.2, with `main` checked as well. thinjit has to be competitive with it, both at `opt_level` `speed` and with Cranelift's fastest settings (`none`, `regalloc_algorithm=single_pass`).

Non-goals:

- WebAssembly or any other standard input format. The IR is our own and fits what a JIT front end for a dynamic language emits.
- Abstractions over memory, objects, allocation, dispatch or garbage collection. The front end writes these out as loads, stores and calls. thinjit knows nothing about the host's values.
- Heavy optimisation. Optimisations that pay for themselves in compile time on JIT workloads (folding a compare into a branch, immediates, a fast register allocator) are in scope; global value numbering, loop optimisation and instruction scheduling are not.

## The IR (`crates/thinjit/src/ir.rs`)

SSA with block parameters, as in Cranelift:

- **Types:** `i8`, `i16`, `i32`, `i64`, `f64`. Pointers are `i64`. Comparisons give `i8` 0 or 1.
- **Instructions:** constants; integer `iadd isub imul sdiv udiv srem urem band bor bxor ishl sshr ushr ineg bnot`; `sadd_overflow`, `ssub_overflow` and `smul_overflow` on `i32`/`i64`, giving the value and an `i8` flag; float `fadd fsub fmul fdiv fneg fabs sqrt trunc nearest floor ceil`; `icmp`, `fcmp`, `select`; `uextend sextend ireduce fcvt_from_sint fcvt_to_sint bitcast`; `load` and `store`, also 8-, 16- and 32-bit accesses with zero or sign extension; `stack_addr`, `stack_load`, `stack_store`; `get_frame_pointer`, `get_stack_pointer`; `atomic_load`, `atomic_store`, `atomic_rmw` (add, sub, and, or, xor, xchg), `atomic_cas`, `fence`; `call` (a module function), `call_indirect` (an address); and the terminators `jump`, `brif`, `br_table`, `try_call`, `try_call_indirect`, `return`, `trap`.
- **Semantics** follow Cranelift's where both have the instruction, so the differential test can compare them. There is one deliberate difference: `fcvt_to_sint` does not trap, and gives x86's result for NaN and out-of-range values.
- **Storage:** flat vectors and `u32` handles, with operand lists in one pool. A `Function` can be cleared and reused, so building one allocates little.
- **Variables** (`declare_var`, `def_var`, `use_var`), as in `cranelift_frontend`, for values simpler to treat as mutable. See "Variables" below.
- **Builder** (`builder.rs`): `b.ins().iadd(x, y)`, `create_block`, `switch_to_block`, `append_block_param`, named as in `cranelift_frontend`. Porting an emitter written for Cranelift is then mostly a matter of renaming. Blocks are laid out in the order they are first switched to.
- **Entries besides the first** (`Function::add_entry`, `FunctionBuilder::create_entry_block`; 2026-12-14, x86-64 only): a block that callers may enter by, with a signature of its own in the function's calling convention. See "Entries besides the first" below.
- **Verifier** (`verify.rs`): types, block structure, and that each definition dominates its uses. It runs by default and can be turned off (`Module::set_verify(false)`). It costs about as much again as tier-0 code generation (see the measurements).

### Decision: SSA, not mutable variables (decided 2026-12-08)

The IR is already in SSA form. The front end passes values between blocks as block arguments, and thinjit does no SSA construction. The alternative was mutable virtual registers, with SSA built inside thinjit or no SSA at all. The reasons for SSA:

1. The host's emitter was written against Cranelift's builder, so the closer the IR is, the cheaper the port.
2. A register allocator needs each value's single definition and its last use. SSA gives both without a dataflow pass.
3. The host's front end already knows which bytecode register holds what. Where it does use `cranelift_frontend::Variable`, a small `Variable` helper can be added later, if the port shows that one is needed.

### Calls, exceptions and unwinding (2026-12-08)

Calls between functions are plain `call` and `ret`. That was decided 2026-12-08, following the host's calling design. There are no tail calls.

`try_call` and `try_call_indirect` end a block and have two destinations:

- **On return:** the call's result (at most one), followed by the normal edge's arguments, goes to the normal block's parameters.
- **On unwinding:** execution goes on at the landing pad block, with the pad edge's arguments. Those are values from before the call.

The unwinder is the runtime's; thinjit's part is the contract:

- **Finding the pad:** `Module::landing_pad(return_address)` gives the landing pad of a `try_call` whose call returns to `return_address`, or `None`.
- **Walking frames:** a walker goes from return address to return address. `Module::frame_at(return_address)` gives the caller's `Frame`: its size, which is how far the caller's own return address is above the callee's, and how far its frame pointer is under that (`return_at`). `get_frame_pointer` gives the raising frame's frame pointer to start from; its return address is `return_at` above it, which is `RETURN_ADDRESS_AT`, 0, in an internal function (until 2026-12-17 it was 8 on AArch64) and 8 in others. A host with a table of its own takes the same from `CompiledFunction::frame`. (Until 2026-12-16 the caller's frame pointer was also kept at `fp`; an internal function no longer keeps it, on AArch64 since 2026-12-17.)
- **Resuming:** set `rbp` to the frame being resumed and jump to the pad. The pad resets `rsp` itself from `rbp`. Every other register is clobbered. A function with a `try_call` therefore saves the callee-saved registers (`rbx`, `r12`–`r15`) in its prologue and restores them before it returns, so that its caller gets them back as the System V convention promises even after a landing pad (2026-12-08; found integrating with the host, whose trampoline from Rust into compiled code catches exceptions). Functions without a `try_call` save the ones they use (register allocation, below).

This works because no value live across a `try_call`, or passed to its edges, is in a register: those values are in the frame. Values in callee-saved registers across plain calls belong to frames that unwinding abandons, and the catching frame restores its caller's registers when it returns.

`br_table index, jt` takes the index as unsigned, of its type's width. An index in range jumps through a table of 32-bit offsets placed in the code; any other index goes to the default. Edges with arguments go through a short stub that moves them.

Atomics are sequentially consistent and act on integers at naturally aligned addresses, with no offset. As in Cranelift:

- **`atomic_load`** is a plain `mov`.
- **`atomic_store`** is `xchg`.
- **add, sub and xchg** are `lock xadd` or `xchg`.
- **and, or and xor** are a `lock cmpxchg` loop.
- **`fence`** is `mfence`.

## Code generation

See the [x86-64 optimization review](x86-64-optimization-review.md) (2026-12-15) for profiles and compilation measurements from 64 of the host’s 65 benchmarks, the excluded case and proposed experiments under a 2× compile-time limit.

### Tier 0 (now): a slot for every value (`crates/thinjit/src/x64/mod.rs`)

One pass over the blocks in layout order. At first every SSA value had an 8-byte slot in the frame (shared with other values since step 4 below; integers have registers since "Register allocation" below). Each instruction loads its operands into fixed scratch registers (`rax`, `rcx`, `rdx`, `xmm0`), computes, and stores the result. Branch arguments are copied into the destination's parameter slots as a parallel move, through a scratch area only when an argument is one of those parameters. There was no liveness analysis, no register allocation, and there is only one fix-up pass, which patches jumps.

Properties that matter to the host:

- **Frame pointer kept** (`push rbp; mov rbp, rsp`) by `SystemV` functions. Internal functions keep none and address their frame from the stack pointer (x86-64 2026-12-16, AArch64 2026-12-17, below).
- **No callee-saved registers used, and no value is ever held only in a register across a call.** At any call site, every live value is in the frame. A landing pad therefore needs no register state restored, which makes `try_call` simple to add (see the gaps below).
- **Calls to module functions go through a cell.** A function can be defined again and callers pick up the new code at the next `finalize`. The host recompiles functions that keep leaving compiled code, so it needs this.

### Tier 0 improvements (2026-12-08)

Cheap changes that keep tier 0 a single pass, measured with `compare` against the commit before each (same machine, same random functions):

1. **Constants as immediates.** An `iconst` whose value fits in 32 bits gets no slot and no code. Each use takes it as an immediate (`add rax, 31`, `imul rax, rax, 31`, `cmp rax, 7`, `shl rax, 3`, `mov qword ptr [slot], 5`) or moves it into a register. A prepass over the function finds these constants, since a use can come before its definition in layout order. Code: 10–15% smaller. Run time: 2–6% faster. Compile time: about 10% slower (the prepass, about 4 ns per instruction).
2. **The result stays in `rax`.** Most instructions compute their result in `rax` and store it to its slot. The code generator remembers that, and the next instruction takes the value from `rax` (or `mov rcx, rax`) instead of loading the slot again. Every result is still stored, so slots are always current and nothing else changes; what `rax` holds is forgotten at block starts, calls, and as soon as an instruction writes `rax`. Run time: 16–29% faster than after step 1. Code: 6–13% smaller. Compile time: unchanged (less code to emit pays for the bookkeeping).
3. **Branches take the comparison's flags.** A `brif` or `select` right after the `icmp` or `fcmp` it tests uses the flags the comparison left, since `setcc`, `movzx` and the store keep them: `cmp; setl; movzx; mov [slot]; jge` instead of also reloading the bool and testing it. (`fcmp eq` and `ne` combine two flags, so they are not reused.) The bool is still made, so no use counts are needed; counting uses to drop the bool too cost 20% of compile time and gained nothing measurable. Run time: no measurable change, on the benchmark or on a counted loop (1.32 ns per iteration either way). A predicted branch does not wait for its condition; what limits the loop is its block parameters going through memory every iteration, which only register allocation (tier 1) removes. Compile time: within noise. The random generator now makes comparisons used only by the next `brif` or `select`, so the differential test covers this.

4. **Slots are shared** (2026-12-08, for the host's deep recursion). A prepass notes, for each value, the instruction that last uses it and whether it is defined or used in more than one block. A value of one block only gets a slot that values of other blocks also use, and that values of its own block reuse after its last use. Block parameters and values used across blocks keep slots of their own. The results of an instruction get their slots before its operands' slots are freed, so writing a result can never overwrite an operand still to be read. The host's emitter makes functions with hundreds of short-lived values, and the host's compiled code recurses natively (50,000 deep in its tests): with a slot for every value, fib's frame was 3.3 KB against Cranelift's 1.2 KB, and four of its recursion tests overflowed the stack. Now frames are 0x110–0x2e0 bytes for those programs, about 2.5 times smaller, and they pass on a 64 MB stack, as the host's test harness runs them. They still need more than the 16 MB main thread has; Cranelift's frames there are 0x10–0x40 bytes plus saved registers, which only register allocation matches. Code: 9% smaller (more slot offsets fit in a byte). Run time: 2–4% faster. Compile time: 40% slower (12.2 to 17.4 ms on `small`), the cost of two more walks over every operand. That is a lot for a single-pass tier, and the walks are the first thing to profile; the stack depth made it necessary. `temporaries_share_slots` in `tests/run.rs` recurses 1,000 deep, with 1,000 temporaries a frame, in a 256 KiB stack.

5. **Results read once, at once, are not stored** (2026-12-08). The prepass of step 4 already gives each value's last use. A value used only in its block, by the next instruction that makes code, once, which reads it from `rax` before writing `rax` (or from the flags), is never stored; nor is a value used nowhere. Which instructions read an operand first from `rax` is a short table (`unread`): the first operand of integer arithmetic and comparisons, the address or value of a store, a call's integer arguments, and so on; `fcvt_to_sint`, float arithmetic and float returns read the slot, so they are not in it. Constants without a slot make no code, so they do not count as the next instruction, and they keep the flags: The host's emitter puts one between most values and their use (`iadd_imm`, `icmp_imm`).
6. **More flags reused.** `sadd/ssub/smul_overflow` leave their flag in the flags for the next `brif` or `select` (`jo`, `cmovo`), and `icmp eq/ne` of a bool just made from the flags with 0 sets no flags of its own. With step 5, the overflow check the host makes after each arithmetic instruction went from `seto; movzx; mov; movzx; cmp; sete; movzx; mov; jne; jmp` to one `jno`.
7. **A `brif` whose else block comes next** is one `jcc` to the then block, not `jcc` to the else block and `jmp` to the then block.

Measured with `compare` against the commit before, with the same random functions: code 16–21% smaller (9.9, 12.8 and 13.2 bytes per instruction), run time 7–13% faster (now 1.15–1.46 times slower than Cranelift `none` and 1.33–1.65 times slower than `speed`), compile time 0–7% slower. Built without 6 or without 7, the random functions run within noise of all three: the gain there is step 5's. They rarely branch on overflow or fall through to the else block, which the host's code does at every check. The generator now makes those cases, along with operands made just before a `select`, a call and a `try_call`'s normal edge, so the differential test checks the table of step 5: each entry, made wrong on purpose, failed it.

On the host (same day, built with thinjit before and after steps 5–7, release, median of 3 runs of its 64 benchmarks): thinjit's code got 15% faster (geometric mean), faster on 60 benchmarks and slower on none beyond noise; most on loops and calls (`xorshift` 0.022 to 0.013 s, `nested_loops` 0.039 to 0.024, `fib` 0.157 to 0.106, `ackermann` 0.247 to 0.178). Against Cranelift it went from 1.55 to 1.32 times slower. Compiling did not get slower: the eval programs compiled at once took 7.72 s before and 7.68 s after (Cranelift 27.2 s).

**Callee-saved registers only where Rust calls (measured 2026-12-08; done as `CallConv::Internal` on 2026-12-11, see below).** Every function with a `try_call` saves and restores `rbx` and `r12`–`r15` (`CALLEE_SAVED`). In the host, only the trampoline is called from Rust, so only it needs to: compiled code never uses those registers, so a clobbering resume matters only on the way back to Rust, which goes through the trampoline. Measured on the host with saves in the trampoline alone: 0.3% faster (geometric mean), within noise; the recursion benchmarks, where calls are densest, did not move. Five stores and five loads per call are cheap next to the rest of a call. If it is wanted later, the way to do it is a calling convention on `Signature`: System V (the default; functions with a landing pad save the registers) and an internal one for code only thinjit code calls, which keeps no register across a call. That is also what tier 1 wants, and Cranelift's `tail` convention, which the host uses with it, is the same idea.

After the first three, on the benchmark's functions: code 16–26% smaller than before them, run time 20–31% faster, compile time 9–16% slower per instruction (the constants prepass is most of it). The generated code is now 1.3–1.7 times slower than Cranelift `none` and 1.5–1.9 times slower than `speed`.

### Register allocation (2026-12-08)

**Done: registers within blocks.** Linear scan over each block, in the same pass that gives slots (`place_values`), so it costs one walk over the operands, which the stores step 5 skips already paid for. A value's interval runs from its definition to its last use (`last`, from the prepass). An integer used in one block only takes a free register at its definition and gives it back after its last use; when none is free, it gets a slot, and nothing is ever evicted. A value whose interval contains a call (`call`, `call_indirect`) takes a register the callee keeps (`rbx`, `r12`–`r15`), which the function saves in its prologue and restores before returning; others take `r10` or `r11` first. Instructions still load operands into `rax`, `rcx` and `rdx`, compute there, and move the result to its register, so those three stay scratch. The argument registers stay out too, so that setting up a call never overwrites a value it still has to read. So 7 of the 14 usable registers hold values. Floats, block parameters, values used in more than one block, and the arguments of a `try_call`'s edges (read after the call or at the landing pad, where registers are clobbered) keep slots.

Measured:
- `compare`, against the commit before, same functions, quiet machine (best of 3 runs): code 12–13% smaller; run time 8% faster on small functions, 15% on medium, 20% on large (large ones now run level with Cranelift `none` and 4% behind `speed`); compile time 9–12% slower.
- The host, all 64 benchmarks (thinjit before and after, median of 3): code 8% faster (geometric mean), faster on 40, slower on none beyond noise (the three that looked slower were level in 15 runs each); thinjit's code went from 1.35 to 1.25 times slower than Cranelift's. Compiling the eval programs at once took 6.45 s before and 6.50 s after (Cranelift 26.2 s).
- How often a value misses a register: in the host's code, never (184,907 block-local integers, all in registers; the host makes one small block per bytecode instruction). On the random functions, 17% of block-local integers got a slot for lack of a register. What the host keeps in memory is the 17% of its integers that cross blocks.

**Done: registers across blocks.** Linear scan (Poletto and Sarkar) over the whole function, still one walk over the operands plus one over the values:

- *Intervals.* The prepass numbers positions in layout order: each block's start has a position of its own, then one per instruction. A value's interval runs from the first to the last position that defines, reads or (for a block parameter) writes it: a parameter is written by each branch to its block, and lives from the block's start. That is liveness without dataflow: it is exact for a value used in one block, and for others it is right except around loops.
- *Loops.* A branch to a block laid out at or before it closes a loop, the range from the target's start to the branch. Overlapping ranges are merged (sorted once; there are few). A value met in several blocks has its interval widened to every loop range it overlaps: it may be live all around the loop, and in layout order a value can even be live before its definition (in a block laid out earlier, reached from it). A value used in one block only is not widened: it lives from its definition to its last use, wherever its block is. Widening those too, which was the first version, held a register for a whole loop for every temporary in it; on large random functions that made the code bigger than with registers within blocks only.
- *Order.* Values are taken in the order the prepass first met them, which is the order of their starts before widening, so no sort is needed. That is sound: two values that overlap the same loop both get its end, so they never share a register; the widened start only matters for which calls an interval contains. (Wrong, found 2026-12-09: a value met only in blocks laid out before its loop's start can still clash with one local to such a block. Values whose intervals start early are now taken by their starts; see "Closing the run-time gap".)
- *Choice.* Calls are found with a cursor that moves forward as values do. A value whose interval contains a call takes a callee-saved register (`rbx`, `r12`–`r15`), others `r10` and `r11` first. When none is free, the interval that ends last gives up its register, if it ends after the new one, and goes to a slot for its whole life; there is no splitting. A value live across a `try_call` gets a slot, as do the arguments of a `try_call`'s edges (floats too, until 2026-12-10). Slots are given in a second scan over the values without a register, each reused once its interval ends.
- *Code.* Block arguments move straight into their parameter's register or slot (the existing parallel move, through the scratch area when an argument is itself a parameter). A function's parameters move from the argument registers to their places in the prologue.

**Done: variables never read, and zeroing the entry block makes needless (2026-12-10).** A variable slot (or any slot used only whole) that is never read (`slot_reads`, `StackAddr` counting as a read) now has no code at all: its stores are dropped, it is not zeroed, and it gets no register. A zeroed slot the entry block writes whole before reading it (`set_first`) is not zeroed either: the entry block runs first, before any other read. And the pinned parameter is written to its slot only in a function with landing pads, the slot's only readers. The host's functions all declare a variable for the module slots that many never read, and zeroed two variables at every call only to write them at once: instructions on its call-heavy benchmarks −2.9 to −3.1%, −0.4% over all 65. Cycles were even overall, and showed how much code placement weighs on this machine: the host's `fib` took 15% more cycles without the pinned parameter's store in its prologue, and as many as before with a 4-byte filler in its place. thinjit aligns nothing but function starts. Tried the same day and not kept: loop heads (blocks reached from at or after them) padded with no-ops to 16 bytes. Over the host's 65 benchmarks, cycles were even (−0.24%, best of three alternating runs), single ones moving ±5–12% both ways; the host's `fib`, which has no loop, gained 12% from its code moving alone.

**Done: innermost loops start at a multiple of 64 bytes (2026-12-16, x86-64).** Asked for by the host's author. A block that a later one, or itself, jumps back to, with no other such block within that loop, gets no-ops before it (`heads_innermost_loop`, `align_code`), and a function that has one starts at a multiple of 64 too (`CompiledFunction::loops_aligned`); other functions keep 16. Blocks laid out as cold are left out. The host's code grew by 0.5%. Measured with one binary of the host holding all variants, on 62 of its benchmarks, best of five runs, with all functions at 64 and 0, 16, 32 or 48 bytes of padding in each, as an unrelated change might add:

| Loops | Mean cycles, no padding | Mean spread over the four paddings | Programs with a spread over 5% |
|---|---|---|---|
| not aligned | −0.0% | 1.66% | 5 |
| at 32 bytes | −0.2% | 1.53% | 4 |
| at 64 bytes | −0.3% | 1.17% | 2 |

`gcd` takes 7 to 8% fewer cycles, `generators` 4 to 6%. Aligning functions alone changed nothing. Not helped: `tak`, recursive and without a loop, 23% between paddings in all three. Comparing two builds of the host instead showed single benchmarks 3 to 7% slower with the same instructions, in the host's own code, which had moved.

**Done: a pinned parameter, and the argument registers for values (2026-12-10).** The host's context pointer is its functions' first parameter, read through for nearly every field the code touches. It was in a slot: live across `try_call`s, it could have no register, and elsewhere it was evicted first, its interval being the longest. Reloading it was 8.3% of all the host's code. `Function::pin_param(n)` now keeps parameter `n` in `rbx` for the whole function, outside the scan; the prologue also writes it to a slot of its own, and landing stubs read it back from there (the unwinder restores no callee-saved register). It must not be written, which SSA parameters are not.

Alone, pinning gained little: the host's 65 benchmarks ran 0.3% fewer cycles, as calls gained about 5% of their instructions and tight loops lost up to 7.5% to the register they no longer had. So `rsi`, `rdi`, `r8` and `r9` were added for values at the same time: values whose interval, its end included, meets no call, `try_call` or atomic read-modify-write (which uses `rsi` as scratch), and that are not the entry's parameters (which arrive in them), so setting up a call never overwrites one and needs no parallel move. Values that cross no call take `r10`, `r11` or one of these before a callee-saved register, which the prologue would have to save. `rdx` and `rcx` stay out: they are fixed scratch in about 40 places each (division, shifts, addresses). Tried earlier the same day without pinning, these registers took a third of the frame reads and writes away but no cycles: the spills they removed are slots in the L1 cache, which store-to-load forwarding makes cheap.

Together, over the host's 65 benchmarks: 1.8% fewer instructions, none more than 0.3% worse; frame reads and writes over all the host's test programs 1.72M → about 1.0M; cycles 1.5% and 2.5% fewer in two runs (geometric mean of the best of three alternating runs), call-heavy ones 7–12% (`tak`, `fib`, `ackermann`, generators), `nested_loops` 8–10%. The differential test pins a random parameter in half its functions; 50,000 cases pass. Compile time did not change (large functions 13.2 → 13.4 ms).

**Done: registers taken over, and variables read in place (2026-12-11).** Asked whether interval splitting or lifetime holes would help the host, we first counted what its 65 benchmarks run: of all instructions, 38% are compiled code's; reads and writes of the frame, all a better split could remove, are 1.3%, and moves between registers 13%. So moves were the thing to remove:

- *Variables read in place* (`alias_variables`). A `stack_load` of a variable that lives in a register was a `mov` to another: `mov rax, r15; mov r11, [rax+8]`. Now the result has the variable's own register and the load makes no code, if the result is used only in its block and the variable is not written before its last use.
- *Dying operands* (`dying`). An interval ends at its last use, and a register could go only to one starting after it, so the result of `x | y` never shared `x`'s: `mov rdi, rsi; or rdi, r10`. Now a result takes over the register of its first operand if that ends there (of the second, if the two may be swapped); likewise a load's that of its address, and a block parameter's that of the argument of the first branch to it (a jump, or a `brif` to two blocks). The register cannot be evicted again at that same position (`taken`), where the operand may still be read.

Measured: the host's benchmarks run 7.4% fewer instructions, all 65 fewer (`nested_loops` −26%, `lcg` and `xorshift` −22%), and take 3.1% fewer cycles (geometric mean, best of three). `fib` takes 11% more cycles for 10% fewer instructions, which is where its code falls: 3 to 24 bytes of filler in the prologue move it between 8% fewer and 11% more than before. Our random functions run 2–3% faster, with code 1% smaller. Compiling them takes 1%, 5% and 6% longer (small, medium, large). The generator's 150,000 cases pass.

The same run of 100,000 cases found an older bug: `x & c` compared with 0, with `x` a constant defined in a block laid out later, read a place `x` does not have.

**Done: integers past calls on other ways (2026-12-15).** An interval is one range in layout order, so it may hold calls the value is not live across: those of a slow path that goes elsewhere, or that comes back with another value for a block parameter. An integer with such an interval took a callee-saved register, or a slot where the calls have the internal convention, which keeps no register. For doubles `live_across_calls` already looked: from each call in the interval, it searches the blocks reached for a use. Now integers are asked the same. The search leaves out blocks outside the value's interval, where it cannot be live; without that, a shared exit used up its budget (128 instructions a value), and the answer was "live". (Since 2026-12-20 it goes to the value's last use first: see "Compile time won back".)

Measured: the host's 65 benchmarks run 0.75% fewer instructions (the best −8.5%, the worst +0.2%), with 1.7% less code; one whose loop gets its values back in registers takes 17% fewer cycles. Compiling our random functions takes 5 to 8% longer. The generator's 50,000 cases pass; with the search answering "not live" always, seven tests of `run.rs` fail. The generator now also makes functions whose dominators come first in the layout half of the time, and loops closed by a block of their own.

Tried first and not kept: not counting a jump back to a block as a write of its parameters. It is sound, but the host's cold blocks are laid out before the block they go to, so it changed nothing there.

**Done: unused results, and results in their registers (2026-12-11).** Asked for after the step above left 64-bit constants and moves through `rax`. The constants proved to be 0.8% of the instructions the host's benchmarks run, nearly all in the host's own float conversions, so they were left alone. What was done instead:

- A result with a register is always computed in it. Before, one that only the next instruction read went to `rax`, which saved writing a slot but cost a move back when the next result had a register. Only values without a register go through `rax` now.
- The prepass counts each value's uses. Walking the values backwards, an instruction that does nothing but make a result nobody uses is marked as making no code, and its operands lose a use each; a value without uses has no place. Not divisions, which may trap, nor loads (until `notrap`, below). The host makes many: a bool's word that only a failed check would store, a quotient beside the remainder it wants, block parameters a slow path fills in.
- Flags live on over loads, stores and constants, as these are all moves. So `cmp; mov [mem]; jl` needs no `test`.
- A `select` between constants 1, 2, 4 or 8 apart, by a comparison's bool that is also in a register, is `movzx; lea [r*8+c]`. The host's `True` and `False` are 8 apart.
- Smaller: int to float converts straight into the result's register, with `xorps` first (the conversion keeps the register's upper half, and so waits for whatever wrote it last); a float 0 is `xorps`; a call through a register calls it there.

Over the host's 65 benchmarks: 4.4% fewer instructions (`primes` −17%, `collatz` −15%), only one more (+0.8%, noise). Compile time of the random functions fell 6%, 19% and 32% (small, medium, large) and their code by up to half, because most of what they compute is unused, so these figures say little about real code. 150,000 differential cases pass. Of ten planted bugs the tests catch eight; the two missed are a guard for a value left only in `rax`, and dropping an unused division that should trap.

**Done: unused `notrap` loads, and stores nothing reads (2026-12-14).** Asked for by the host, whose functions read a pointer from their context at entry and after every call back into the host, whether or not anything uses it. A load can trap, so it was never dropped. `load_notrap` (printed `load.i64 notrap`) is a load of memory the front end promises is there: like any pure instruction, it makes no code when nothing uses its result. Cranelift gets it with `MemFlags::notrap`, so the differential test compares both. The host keeps the pointer in a variable, a stack slot, so the load had a use, its store. A store into a slot nothing reads already made no code (`write_only`). Now it also takes a use off its value. Dropping a read of one slot may leave another unread, so the two steps alternate until nothing changes. Unused loads are dropped before addresses are folded into loads and stores, so a load that makes no code is not given an address. Two bugs found on the way: the use counts went below zero when a dropped load's address had been folded into `[rbp + disp]` (that address was never counted as a use), and when a dropped load still had an address folded into it. The random functions make some loads `notrap`. 20,000 differential cases pass in debug and release builds. Two planted bugs (dropping every load but the `notrap` ones; no dropping of unread stores) are both caught by `an_unused_notrap_load_makes_no_code`. Cost: about 1% more compile time (instructions counted, as wall time on the busy machine varied by half). On the host: −0.11% instructions (geometric mean), `tak` −1.4%, `fib` and `ackermann` −1.1%, `generators` −0.8%.

Found meanwhile (2026-12-14), not fixed: `cargo test --release -p thinjit --test run` crashes in `unwinding::try_call_lands_at_its_pad` with SIGSEGV, also at the commit before 9b9f322; debug builds pass.

**Done: further instruction selection, `rdx` allocation, and call-argument hints (2026-12-11).** A series of cheap code-quality improvements:

- `rdx` is allocated for values whose interval does not meet `rdx`-clobbering instructions (calls, division/remainder, `select`), giving 12 allocatable integer registers (`rax` and `rcx` stay scratch).
- Values passed to calls are hinted toward their argument registers (`rdi`, `rsi`, `r8`, `r9`) in `place_values`.
- `stack_addr`, constant offsets, and scaled-index sums (`base + index * scale + offset`) fold directly into `load` and `store` memory operands.
- Three-operand `lea` for `iadd` and three-operand `imul`/`lea`/`shl` for constant multiplies; algebraic identities (`x + 0`, `x * 1`, `x & 0`, `x ^ x`, etc.); direct 8- and 16-bit `cmp` for narrow comparisons; direct `movsd` for `f64` loads and stores in `xmm` registers; `fneg` and `fabs` in `xmm` registers via RIP-relative sign-bit masks; skipping the `ret_disp` round-trip after `try_call` when the normal edge has no extra arguments; dropping redundant `movzx` after `setcc`.

Over the host's 65 benchmarks (`perf stat` instructions): −0.71% geometric mean (`typed_particles` −6.9%, `heapq_dijkstra` −2.6%, `abstract_shapes` −2.5%, `binary_tree` −2.4%, `mandelbrot` and `newton_sqrt` −2.2%). On `compare`, code size dropped from 6.1 / 5.5 / 5.0 to 5.8 / 4.9 / 4.6 bytes per instruction, while compile time stayed level.

**Done: `CallConv::Internal` (2026-12-11).** `Signature::with_call_conv(CallConv::Internal)` adds an internal calling convention for JIT-to-JIT calls. An `Internal` callee saves no callee-saved registers in its prologue or epilogue, even when it contains a `try_call`. A `SystemV` function that makes any `Internal` call saves all five System V callee-saved registers, and any call (`call`, `call_indirect`, `try_call`, `try_call_indirect`) targeting an `Internal` callee treats callee-saved registers as clobbered: live values across it are placed in the frame, register-resident variables are synced around the call, and a pinned parameter is reloaded afterwards. Switching the host's compiled-code signature to `Internal` (keeping its Rust entry trampoline `SystemV`) cut instructions by −0.41% geometric mean across its 65 benchmarks, with call-heavy recursion down 4.7–4.9% (`tak` −4.9%, `ackermann` −4.8%, `fib` −4.7%).

**Done: a prologue without needless moves and stores, on x86-64 (2026-12-15).** Two things the host's listings showed. A parameter whose last use is a store to a variable that lives in a register, in the entry block, went through a register of its own (`mov r10, rdx; mov r15, r10`); `compute_into_vars` now places it in the variable's register, as it did results of instructions. And the pinned parameter is saved to its slot in the prologue only where hot code reads it back: in a function without landing pads whose internal calls are all in cold blocks, it is saved before each of those calls that it outlives (`pinned_late`). Over the host's 65 benchmarks: instructions −0.16% (`ackermann` −1.4%, `fib` −1.3%), cycles even (+0.14%, single ones ±5% both ways). Kept for the smaller code. AArch64 still saves it in the prologue.

**Done: blocks that only jump on make no code, on x86-64 too (2026-12-15).** The AArch64 backend did this already. The host often ends a chain of tests with a block holding only a jump to its slow path. Laid out between the last test and the code that follows, it made `je next; jmp slow; next:`. Now `thread_jumps` gives such a block the label of the block it leads to and leaves it out, so the branch before it falls through: `jne slow`. A `br_table` of one entry falls through to the block laid out next as well. Over the host's 65 benchmarks: instructions −0.64%, none more than 0.1% up; cycles −0.39% (best of five), about what two builds differ by anyway; 357 such pairs in their code became 44. Compile time did not change (`compare`). Open: the 44 are branches whose edge passes an argument that is already in its place, which needs no code but is not known when the branch is written.

`CompiledFunction::cold_start` says where the code of the cold blocks starts, for listings.

**Done: the place of `rbp` is gone from internal frames (2026-12-16, x86-64).** Asked for by the host's author. The slots of an internal function start right under its return address, which is where its frame pointer now is; the 8 bytes where `rbp` was kept are no longer left unused. A frame is its slots, 8 bytes for the return address, and what makes that a multiple of 16: 16 bytes less in half the functions. In the host, one build with a switch: a recursive function of one int −10%, −10% and −17% cycles at 200, 400 and 1,500 calls deep, others of two and three parameters within 2%, its 65 benchmarks the same (the best of 11 runs of each within 1%).

**Done: internal functions keep no frame pointer (2026-12-16, x86-64).** Asked for by the host's author. An internal function starts with `sub rsp, N + 8` alone and ends with `add rsp, N + 8; ret`; its slots are addressed from `rsp`, a byte more each, and its caller makes no `rbp` again. The frame was as before, with 8 unused bytes where `rbp` was (gone since, above). That leaves out three instructions a call. A stack walker goes by frame sizes (`Module::frame_size_at`), and tools that walk by `rbp`, such as `perf record --call-graph fp`, no longer see through these frames. In the host, cycles, one build with a switch, medians over stack positions: `fib` −4.5%, a recursive function of one int −2%, +4%, −15% and −11% at 12, 50, 200 and 400 calls deep, of four lists within 3% either way, `tak` and `ackermann` the same; −0.13% geometric mean over its 65 benchmarks. Instructions −7 to −9% where calls are most of the work.

**Done: an internal call does not read `rbp` back (2026-12-15).** (Its `lea` after each call went on 2026-12-16, above.) Asked for by the host's author. `push rbp` … `leave` saves the caller's frame pointer and reads it straight back, so in call-heavy code each return waits for a store just made, and everything addressed from `rbp` after it waits too. On x86-64 a `CallConv::Internal` function now returns with `add rsp, N + 8; ret`, and its caller, whose `rsp` is where it was before the call, makes its own frame pointer again with `lea rbp, [rsp + N]`. The save stays, so stack walkers and the landing-pad contract are unchanged; `SystemV` functions still `leave`. It is one instruction more per call, and faster: a loop of such calls alone takes 2.6 cycles a call instead of 5.2. In the host, cycles: `fib` −14 to −15%, two recursive walks −7 to −12%, `ackermann` −1 to −4%, but `tak` +7 to +9%; −0.35% geometric mean over its 65 benchmarks, instructions +1.2% at most. `tak` loses because the processor, no longer held up, more often runs a load before the store it depends on and has to start again (twice the `machine_clears.memory_ordering`); `nop`s before the return turn its loss into a gain of 16%, but how many is a matter of the processor, so there are none. Also tried, and not kept: leaving out the read of the pinned parameter after a call to a function that pins the same one (`tak` +41%, the others even).

Tests: the differential test's internal helper returns with another `rbp`, and a test calls through frames of several sizes and compares the caller's frame pointer before and after.

**Done: floats in `xmm` registers (2026-12-10).** Asked for by the host's author, after the host's float benchmarks proved to wait on stores and loads: every float had a slot, and each float operation loaded `xmm0`, computed and stored. Now the same scan (`place_values`) gives floats `xmm8`–`xmm15` over a second set of registers, as integers get theirs, when no call comes inside a float's interval: every `xmm` register is the caller's to save, so a float live across a call keeps its slot. `xmm0`–`xmm7` stay scratch and carry arguments, so setting up a call never overwrites a float it still has to read. The code reads and writes a float's place through three functions (`fload` into an `xmm`, `fsrc` as an SSE operand, `fdef` from an `xmm`); float arithmetic computes straight into the result's register, which is neither operand's. Paths that move a value's bits through a general register (`ld`, `def`, a `select` of floats, a store of one) use `movq` for a float in an `xmm`; `slot!` asserts, in debug builds, that it is not asked for one. Float variables (`declare_var` of `f64`) were stack slots: now the three used most live in `xmm15`–`xmm13` for the whole function, written to their slots before every call and read back after it (after a `try_call`, once the return address the landing pad is found by is recorded; at a landing pad too). The differential test found one bug on the way, a float read from its `xmm` where the instruction before had left it only in `rax` (`unread`); 100,000 cases pass. Compile time and the random functions' run time did not change measurably (`compare`, large functions 13.6 → 13.0 ms); the host's float benchmarks take 15–38% fewer cycles (an n-body step −37%, Newton's square roots −36%).

Tests: bounded loops in the random generator (a back edge to an earlier block, taken at most twice per call, counted in a variable), and the last block leaves a quarter of the entry block's values out of its result, so that some values made before a loop are last used inside it. Both were needed: planted bugs in the widening went unnoticed by 20,000 differential cases until the second change. A unit test covers a value live across a call in a block laid out before its definition, which needed the block-start positions (without them the call was the first position of the widened interval, not inside it). Seven planted bugs (no end widening, no start widening, no block-start positions, evicted values kept in registers, calls or `try_call`s ignored, parameters not written at branches) are all caught.

Measured (2026-12-08, quiet machine, best of 3 alternating runs, the random functions now with loops, so not comparable with earlier rows):

| | small | medium | large |
|---|---|---|---|
| compile, registers within blocks | 19.5 ms | 16.7 ms | 12.7 ms |
| compile, across blocks | 21.3 ms (+9%) | 18.3 ms (+9%) | 14.0 ms (+10%) |
| code, bytes per instruction | 8.7 → 8.4 | 10.8 → 9.8 | 11.3 → 10.9 |
| run time | 5.27 → 5.18 ms (−2%) | 1.79 → 1.60 ms (−11%) | 0.412 → 0.378 ms (−8%) |
| run time against Cranelift `none` / `speed` | 1.07× / 1.24× | 1.11× / 1.26× | 0.85× / 0.90× |

Compiling is still 15–18 times faster than Cranelift on small functions, 12–14 on medium, 8–10 on large. The first version cost +22–31% compile time: a sort of all intervals, a scan of all registers for ended intervals at every value, and widening temporaries. Taking values in the prepass's order, scanning only when the interval that ends first has ended, cursors for calls and loops, and walking branch targets once per block (only a block's last instruction branches) brought it to +9–10%.

On the host it gains about nothing. Its 64 benchmarks (median of 3) are 1.2% faster (geometric mean), 1.26 times slower than Cranelift (was 1.28); the ones that moved by more than 5% moved either way when rerun 16 times. Compiling the eval programs at once took 6.67 s before and 6.90 s after, on average over three noisy runs (Cranelift 26.8 s). The reason: the host's loops call runtime helpers, so nearly every value live around a loop lives across a call and needs one of the five callee-saved registers. In xorshift 14 of its 34 cross-block integers get a register; of the 20 that do not, 16 found no callee-saved register free and 4 were evicted; in mandelbrot 22 of 212, in sieve, word_count and threads_cpu similar (threads_cpu also has 296 values live across a `try_call`). Random functions call less, so they gain.

**Done: computing in place** (2026-12-08). An instruction whose result has a register computes there: `mov r13, r12; add r13, rbx` instead of `mov rax, r12; add rax, rbx; mov r13, rax`, and `lea r13, [r12 + 8]` for adding a constant to a value in a register. Operands that are in registers are read from there: the base of a load or store, a stored value, the left side of a compare, the condition of a `brif` or `select`. When the result goes to `rax` instead (it has no register, or the next instruction takes it from `rax` without a store, step 5), nothing changes. `rax` then still holds what it held before, so the next instruction can take that from there. This is safe because a result's register is never an operand's: an interval ends at its last use, and a register is reused only by an interval that starts after that. Two cases had to keep `rax` free: a store whose address is in `rax` and whose value is about to be loaded there, and a `select` whose condition is in `rax` and whose result goes there. Planting four bugs (those two, `rax` taken as still valid after computing in it, and the `rax` hand-off ignored) made the tests fail each time. Division and shifts by a variable amount still go through `rax`, `rcx` and `rdx`, so those three stay scratch.

Measured, against the commit before (best of 3 alternating runs):

| | small | medium | large |
|---|---|---|---|
| compile | 21.4 → 21.6 ms (+1%) | 18.3 → 18.6 ms (+2%) | 14.3 → 14.5 ms (+1%) |
| code, bytes per instruction | 8.4 → 7.9 | 9.8 → 9.4 | 10.9 → 10.6 |
| run time | 5.11 → 4.88 ms (−5%) | 1.60 → 1.60 ms | 0.379 → 0.374 ms (−1%) |

On the host, counting cycles and instructions with `perf stat` over its 64 benchmarks (geometric mean): 8% fewer instructions, 2% fewer cycles. matrix, mandelbrot and abstract_shapes take 9–15% fewer cycles. gcd takes 4% more cycles while running 13% fewer instructions (its loop is two `idiv`s). Wall time over the median of 3 runs is level (0.998), within noise. The eval programs compiled at once took 6.5 s against 7.4 s before, over two noisy runs, with all 340 passing. The host's 315 tests pass.

**Tried, not kept: values across calls in `r10`/`r11`** (2026-12-08, branch `save-around-calls`). A value live across a call could take `r10` or `r11` when no callee-saved register was free. It was stored to a slot before each call it crosses and loaded back after, so it also needed a slot. At first any such value could do that. boxed_ints then ran 12–22% slower: values used once around a loop paid a store and a load at each call to save one load at their use. With the rule changed so only values read at least twice per call they cross qualify, it gained nothing over computing in place alone. On the host the cycles were the same with and without it (0.975 of the base either way), and the random functions' code came out the same size. It cost 1–2% more compile time. The host's hot values cross helper calls about as often as they are read, which is the case where a slot is just as good.

What is left is in "Closing the run-time gap" below.

### Closing the run-time gap (2026-12-08, done 2026-12-09)

On the host's 64 benchmarks Cranelift's code is about 1.22–1.25 times as fast as thinjit's (geometric mean). The gap is concentrated: in CPU cycles (`perf stat`, the host built against thinjit at f77438d) ackermann takes 2.9 times Cranelift's, collatz 2.6, fib 2.1, tak 1.6, gcd 1.25, xorshift 1.8. thinjit also runs about twice as many instructions on each of them. Reading the two backends' listings of the same functions shows four causes.

**A. Division by a constant is an `idiv`.** collatz's loop does `n % 2` and `n // 2`. The host computes floor division and modulo from `sdiv` and `srem` together, so thinjit runs four 64-bit `idiv`s per iteration. Cranelift turns all of them into shifts (`sar`, `shr`). This is most of collatz's gap. Where the divisor is a variable (gcd), both backends do two `idiv`s for the pair, though one gives both quotient and remainder.

**B. Calls cost about 20 more instructions at each end.** fib's prologue is about 30 instructions against Cranelift's 12:
- it saves all five callee-saved registers (Cranelift saves two);
- it zeroes seven variable slots;
- it copies the host's register-file and module-slot pointers from the context into variable slots;
- it enters through a bounds-checked jump table with one entry, where Cranelift does `test; jne`.

At each call site, thinjit reloads the context pointer from its slot (`mov rcx, [rbp-8]`) about eight times, and after the call stores the reloaded pointers back into variable slots. Cranelift keeps the context in `r13` and the two pointers in `rcx` and `rdx`. The frame is 0x1d0 bytes against 0x10. In ackermann, fib and tak, calls are most of the work.

**C. Values that should be in registers are in memory.** This has two parts:
- *Variables are always stack slots* (`declare_var`, see "Variables"). The host keeps its register-file pointer in one and reads it at almost every bytecode instruction: `mov rax, [rbp-0x50]; mov rcx, rax` before each access, where Cranelift uses `[r8+off]` directly.
- *Liveness is approximate.* The host's exit block, which calls the VM's `leave` helper and jumps back to the dispatcher, is laid out before the function body. Every failed check branches to it, and the allocator takes each such branch as closing a loop. The merged loop covers the whole function and contains the `leave` call. So every value used in more than one block looks live across a call, competes for the five callee-saved registers, and mostly loses. gcd's `a` and `b` and the context pointer end up in slots, though its loop makes no calls.

**D. Single-instruction selection.** Patterns Cranelift folds and thinjit emits in full:
- a tag check `and rax, 1; cmp rax, 0; je` that could be `test rax, 1; je`;
- two comparisons combined through `setcc; movzx; setcc; movzx; and; test`, where Cranelift does `setcc; setcc; test`;
- a tagged bool made with `cmov` from two constants and then compared against both constants again, where Cranelift branches on the original condition;
- a constant stored through `rax` (`mov rax, 0; mov [rcx+0x18], rax`) instead of as an immediate.

#### What was done (2026-12-09)

Every step of the plan was built, each behind a switch so it could be timed alone and left out, then kept or dropped on the numbers. Run time is CPU cycles over the host's 64 benchmarks (`perf stat`, geometric mean). "Alone" is the step on top of none of the others, "left out" is everything but it, both against everything at once; ±1% is noise. Compile time is `compare`, the step alone, small / medium / large functions.

| Step | Run time alone | Run time left out | Compile time | Kept |
|---|---|---|---|---|
| Folding `iadd`, `icmp` and the like of two constants | 1.000 | 1.023 | +1% | yes: the host's divisors are untagged constants, so division by constants needs it |
| Division by constants (shifts, or a multiply by a magic number) | 1.000 (needs folding) | 1.016 | +0–1% | yes; collatz 0.51 with folding |
| An `sdiv` and `srem` of the same operands share one division | 0.978 | 1.014 | 0 | yes; collatz 0.73 alone, gcd 0.85 |
| A `br_table` with 0 or 1 entries as a compare | 1.001 | 0.994, 1.006 (two runs) | 0 | yes, within noise; ackermann, fib and tak lose 3–7% without it |
| No zeroing of a variable the entry block sets first | 0.992 | 0.999, 0.998 | +0.5% | no: nothing when the others are in |
| `x & c` then compare with 0 as `test` | 0.995 | 1.009 | 0 | yes |
| Constants stored as immediates; a store's address stays in `rax` | 0.996 | 1.013 | 0 | yes |
| A bool read only by its low byte skips the `movzx` | 0.992 | 1.015 | +1–3% | yes |
| A `select` of two constants compared with one of them is the condition | 1.002 | 1.007, 1.000 | 0 | no |
| Cold blocks laid out last (`set_cold_block`, the host's exit and slow paths marked) | 1.004 | 0.995 | +0–2% | no: see below |
| Exact liveness (walking back from each use to the definition) | 0.937 | 1.070 | +5–12% after tuning, +15–25% on the host | no: dominance-order widening below does as well |
| Variables in registers | 0.978 | 1.012 | 0 | yes |

The steps that pay together are folding with division by constants (collatz), the division pair, liveness and variables in registers (the recursive benchmarks and the loops), and the small selections (`test`, immediates, `movzx`), which each give about 1%.

**Liveness: exact, then cheap.** Exact liveness found, for each value used in several blocks, the blocks it is live in, by walking back over predecessors from each use to the definition. It gave the biggest single gain (7% left out), from the host's exit block: it calls the VM and jumps back to the dispatcher, so loop widening saw one loop around the whole function, containing a call, and every value in it competed for the five callee-saved registers. The walk itself is cheap on random functions, but the host's functions have many values used across blocks, and it cost 15–25% of the host's compile time even after tuning: walking only values in a loop, uses threaded into per-value lists, the first and last call of each block instead of searching the call list, a budget on the walk, and sorting only the values whose intervals start early.

What replaced it is the cheap version the plan named as a fallback: when every block comes after its dominators in the layout, a value defined inside a loop is not live around that loop, because from the loop's header every path to a use passes the definition. So a value is widened only over the loops that start after it is first met, one per back edge, unmerged. Whether the layout puts dominators first is checked in one pass over the edges: it does if every block entered from a later block (or itself) is also entered from an earlier one, by induction over the layout. When the check fails, values are widened over every loop they overlap, as before. (2026-12-11: the check first ignored blocks nothing enters, which is wrong: an unreachable block that branches to a later one makes that block look entered from before. It then required every block to be entered from an earlier one, so that one unreachable block turned the check off for the whole function. A host that leaves unreachable blocks in, as front ends written for Cranelift do, ran 8% more instructions with that. 2026-12-12: only blocks entered from the entry through earlier blocks mark the blocks they branch to; a block nothing marks is unreachable and does not count. Test: `an_unreachable_block_costs_no_registers`.) On the host's benchmarks this ran as fast as exact liveness: 0.998 of the cycles of exact liveness used where the check fails, and exact liveness everywhere took 1.001, in the same run. Its compile time is within noise on both `compare` and the host, against 15–25% on the host for exact liveness.

**Cold blocks.** Laying cold blocks out last made no difference to the host's run time, and it broke the dominance order in most of the host's functions (a slow path's continuation, reached only from it, moved before it). With it, cheap widening fell back to loop widening almost everywhere. So it went, and `set_cold_block` with it.

Back on 2026-12-14, in another form: the layout stays as built, and only the code goes in another order (`Function::code_order`, made by `FunctionBuilder::finalize`). The blocks marked cold, and those reached from the entry only through them, go after the rest, each group in its order. Values are placed by the layout as before, and code generation gives each block the positions the layout gives it (`block_start`), so the allocation is the same as without cold blocks; only where the code goes changes. Laying them out last in the layout itself, as first tried, also made every cold block's jump back to the code after its hot block look like a loop round all the hot code in between: the host's loops ran up to 35% more instructions (values held over those "loops"). With the code order apart, the host's benchmarks ran 0.53% fewer instructions and 4.0% fewer cycles (recursive calls 15-20% fewer, as their hot code now runs without jumping over slow paths; the worst +2.9%), the host's exit, slow paths and failed checks marked. Compile time is within noise on `compare` (143-153 ns an instruction with and without). The random generator marks a quarter of its blocks cold. Its blocks are too short for a wrong position in a cold block to change the code, so `a_cold_block_laid_out_before_hot_ones` covers that: emitting with positions counted in code order fails it.

**Variables in registers.** Up to three variables live in `r13`–`r15` for the whole function: zeroed 8-byte slots read and written only whole, at one integer type, never addressed, used at least four times; the most used first. They are kept from the value allocator. A `stack_load` becomes a `mov` from the register, a `stack_store` a `mov` into it. Before a `try_call` they are stored to their slots, and the landing stub loads them back, as unwinding clobbers registers. In the host these are the register-file and module-slot pointers, which almost every bytecode instruction reads.

**A bug found on the way.** Loop widening can move an interval's start before the value is first met (in a block laid out earlier, when the layout does not put dominators first). Values were taken in the order of first meetings, so such a value could take a register or slot freed by a value that was still live in that stretch. It was there since registers went across blocks (see "Order" above, where the argument for soundness was wrong). Values are now taken by where their intervals start: the few that start early are sorted and merged into the rest. The random generator now makes such layouts (a detour block, entered only from the block before it, laid out before that block), the Cranelift translation goes in reverse postorder so that definitions come first, and the differential test catches the bug when it is put back.

**Tests.** Each step has run-time tests (`division_by_constants`, `folded_constants`, `bit_tests`, `variables_in_registers_survive_unwinding`, `a_value_used_in_a_block_laid_out_before_its_definition` and others) and generator cases: constant divisors with div and rem side by side, bit tests, detour blocks. Planted bugs, each caught by `run.rs` or the 20,000-case differential test: wrong magic numbers for negative divisors, the quotient and remainder defined in the wrong order, a 32-bit `test` for an `i64`, a variable's register not zeroed, not saved, not stored before a `try_call` or not reloaded at its pad, a value given a variable's register, no widening, too little widening, no layout check, and values taken by first meeting.

**Result**, against master before this work (f77438d), the host at a4f4322:

| | before | after |
|---|---|---|
| The host's 64 benchmarks, cycles | 1 | 0.861 |
| … against Cranelift | 1.194× | 1.028× (faster on 32 of 64) |
| ackermann, fib, tak against Cranelift | 3.42×, 2.13×, 1.57× | 2.05×, 1.56×, 1.35× |
| collatz, gcd, xorshift against Cranelift | 2.60×, 1.29×, 1.34× | 1.30×, 0.91×, 0.95× |
| The host compiling all its eval programs at once (16.9 M instructions) | 1,561 ms | 1,678 ms (+7.5%) |
| `compare` compile time, small / medium / large | 21.9 / 18.8 / 14.5 ms | 24.1 / 20.9 / 15.9 ms (+10%, +11%, +10%) |
| `compare` run time against Cranelift `speed` | 1.22× / 1.28× / 0.94× | 1.19× / 1.24× / 0.92× |
| `compare` code, bytes per instruction | 8.0 / 9.6 / 10.7 | 7.6 / 9.4 / 10.7 |

Only one benchmark got slower by more than 2% (slicing, 3%, string work that thinjit's code hardly touches). The calls in ackermann, fib and tak are still the largest gap: the prologue saves every callee-saved register the function uses, and the context pointer is reloaded around each call.

### AArch64 (2026-12-12)

`crates/thinjit/src/aarch64/` follows the x86-64 backend: one prepass, linear scan, one emitting pass. The first version's code ran 1.6–3.1 times as long as Cranelift's optimized code on random functions, and the host's benchmarks took 6% more time than with Cranelift. Measured on a Cortex-A76 (one core pinned, cycles from the PMU; perf did not work there), with the host's 65 benchmarks as the deciding measure. What brought it ahead, roughly in order of effect:

- Variables (`def_var`/`use_var` slots) in callee-saved registers, chosen by use count, and stored only where a call or a landing pad needs them in memory. A value stored to a variable is computed in its register.
- Branching on a compare's flags; reusing flags of an earlier compare; small `br_table`s as compare chains; jump threading, and blocks that only jump on left out of the layout.
- Folds: address arithmetic into loads and stores, `band` with a constant into `tst`, constant shifts into `add`/`sub`/logical operations (`lsl`/`lsr`/`asr`/`ror` operand forms, `ubfx`), 64-bit constants made where they are used when that takes two instructions or fewer, others from a literal pool.
- Parallel moves on edges done in order, a cycle through a scratch register (they first went through a staging area in the frame: leibniz and mandelbrot ran 16% faster without it). A `brif` branches straight to a block whose edge needs no moves.
- A value stored to a slot forwarded to the loads after it in the same block or a block with one predecessor laid out earlier; when all of a slot's loads are forwarded, its stores go. Slots used 4 times or more are left alone: they may be variables in registers, which forwarding made worse (newton_sqrt +5.7%).
- Calls: a value read last by a call may be in an argument register and asks for its argument's; a callee in its own register is called through it. A block parameter of a loop head is not live across a call after its last read, since each back edge writes it again (`use_hi`).

Cranelift's code takes 1.10–1.12 times as long as thinjit's on the host's benchmarks (geomean of cycles). The ones Cranelift still wins: sieve and sort_keys, by about 4–5%. Several benchmarks move 5–10% from one build to the next with the same instruction count, from where the code lands in memory; the geomean over all 65 is steady to about 0.5%.

Compile time paid for it: 220 / 201 / 215 ns per instruction before (small / medium / large random functions, same functions), 238 / 255 / 322 after. The analyses per loop (variables' liveness at block boundaries, forwarding, the widening of intervals) cost most on large functions. A difference of 1–2% between two builds of `compare` can come from where the compiler's own code lands; building both with `RUSTFLAGS="-C llvm-args=-align-all-functions=6 -C llvm-args=-align-all-nofallthru-blocks=6"` removes most of that.

**Compile time, afterwards (2026-12-12).** Work aimed at compile time alone, measured on aligned builds (ns per instruction for small / medium / large functions, then the compiler's own instructions per IR instruction from the PMU, which do not move with placement):

| Change | ns/inst | instructions/IR inst |
|---|---|---|
| after the run-time work (070bfbd) | 239 / 252 / 307 | 849 / 763 / 660 |
| linear scan with forward cursors instead of a binary search per value | 241 / 244 / 297 | 834 / 716 / 605 |
| calls' signatures checked in the numbering pass; cursors in `alias_vars` | 236 / 239 / 291 | 815 / 698 / 587 |
| variables' liveness from the recorded loads, stores and calls, not a walk over every instruction | 240 / 239 / 283 | 818 / 683 / 567 |
| use counts in the walk that defers constants | 247 / 237 / 275 | 812 / 677 / 563 |

Small functions do not get faster in time with fewer instructions: their cost is mostly per function (clearing and sizing buffers), and the last row's small figure moves by 2% between builds of the same code.

### AArch64 brought up to x86-64 (2026-12-17)

The x86-64 backend had got ahead with near calls, cold blocks and frames without a frame pointer. The 26 workloads of [thinjit-bench](host-benchmarks.md) decided what to do here. Cycles, geometric mean over them, against commit c1fdf49:

| | Google Axion | Cortex-A76 |
|---|---:|---:|
| run time | 0.70 | 0.73 |
| compile time | 1.10 | 1.08 |

What was done:

- **Loops.** A short test at a loop's head is copied to its back jump (`small_head`). A value passed for a block's parameter is computed in the parameter's register when nothing reads the parameter after that (`join_params`). Every instruction therefore reads its operands before it writes a result. Innermost loops start at a multiple of 32 bytes: on Axion loops that start 6, 7, 14 or 15 instructions past a multiple of 64 took up to 50% longer.
- **Instructions.** `madd` and `msub`; `tbz` and `tbnz`, for which a function is compiled again without them if one does not reach; a remainder from the quotient of the same operands; division traps out of line; constants made where they go.
- **Layout.** Cold blocks go last, and landing pads after them.
- **Internal functions keep no frame pointer**, and leaf functions save no return address. `RETURN_ADDRESS_AT` is 0 here too. `SystemV` functions make `x29` again after an internal call.
- **Reloads.** Registers that nothing is allocated to keep what was last read from or written to a slot (`kept_regs`). A branch hands them on to blocks reached from it alone.
- **`try_call` of a C function.** Values no landing pad leads to may stay in the registers it keeps (`pad_reads`).
- **Near calls and links** with `bl` (see "Near calls"). `helper` took 0.38 of the time on the A76, and no less on Axion.

Compiling first took 1.19 times as long. Keeping the buffers of the analysis between functions, and sorting the values by start in place, brought that to 1.10 and 1.08.

`flags` runs 2.2 times as long as before on the A76. Its branch is mispredicted more or less depending on where it is in memory, as a sweep over positions showed (36,000 to 107,000 cycles). No general rule came out of that.

x86-64 has had the loop changes since 2026-12-18 ("x86-64: values for the next round, loops with one branch"), and keeps slots' values for doubles only.

Corrected on 2026-12-18: a loop was aligned after its head whenever some jump went back to it. Where another branch went to the head itself, each round ran through the padding. Now that is done only if every way back is a jump. This was seen in the code for the new case `poll-last`. Measured on Google Axion on 2026-12-19, it gains no time there: `poll-last` runs 0.923× the instructions in 0.998× the cycles, as that CPU runs a `nop` at almost no cost. The other 26 cases have the same times (0.976 to 1.006×), and compiling takes 1.006× the instructions. The Cortex-A76 is not measured. All tests and 20,000 differential cases pass on Axion, with the tests and the generator of 2026-12-19.

Tests: `values_passed_on_to_the_next_round`, `products_added_and_remainders_of_quotients`, `branches_on_bits`, `divisions_that_trap`, `near_code_past_all_that_is_near`, and the tests of near calls, links and frame sizes, which now run on both. The generator of the differential test makes counted loops, loops with their test at the end, calls in loops, products in sums and conditions on single bits. 20,000 cases pass on both machines. Bugs planted in the new code were caught, but for one that only weakened a check that other code makes unneeded. The new loops also found an old bug on x86-64: a cycle of moves through an xmm register and stack slots lost a value.

### macOS on Apple Silicon (2026-12-13)

The AArch64 backend ran on macOS unchanged: it never allocates `x18`, and its executable memory and cache flush already had macOS branches. What needed changing was the test code: `thinjit-ref`'s assembly helpers now name themselves through `sym` operands, which give them the leading underscore of Mach-O names. `.github/workflows/macos.yml` runs the build, the tests, clippy and the differential test (20,000 cases by default) on GitHub's `macos-26` (macOS 26.7) or `xcode-27` (macOS 27.0) runner, an Apple M1 VM with 3 cores; it is started by hand only. Both passed on 2026-12-13.

Open questions:
- Apple's convention differs from AAPCS64 in two places. Stack arguments are packed by their size, which does not arise while thinjit refuses more than 8 integer or float arguments. And a caller extends `i8`/`i16` arguments to 32 bits, which a callee may rely on. Whether thinjit does that when it calls a C function with narrow arguments, and whether the differential test makes such calls, is not checked yet.
- Executable memory is mapped without `MAP_JIT`. That works for a process without the hardened runtime, as the tests are; a signed application with the hardened runtime would need `MAP_JIT` and `pthread_jit_write_protect_np`.
- No compile-time or run-time figures yet: the runners are shared VMs.
- The AArch64 changes of 2026-12-17, near calls among them, have not run there yet.

### x86-64: the AArch64 techniques (2026-12-12)

Before this, the host's benchmarks already ran 1.12 times as fast with thinjit's x86-64 code as with Cranelift's (geomean of cycles, an i7-13620H, one P-core). The losers were ackermann and fib (0.90), the call-heavy ones. Of the AArch64 list, the x86-64 backend already had variables in registers, address folds and argument hints. Ported:

- Variables' liveness: around a call that clobbers their registers, only variables live after it are stored and loaded (internal calls for `r13`–`r15`, every call for `xmm13`–`xmm15`; before a `try_call`, those live into its pad). In fib, a store and a reload of `r15` per recursive call go: 2% fewer instructions on fib, ackermann and tak.
- A value stored to a variable is computed in its register: up to 1.6% fewer instructions on float benchmarks.
- New on x86-64: `base + constant` folded into every load and store that uses it, not only when it has one use. The host's call sequence addresses a frame as `p - 40` twice. 1% fewer instructions on fib, ackermann, tak.

After them: Cranelift's code takes 1.130 times as long as thinjit's (geomean of cycles), 1.070 times as many instructions. Cycles barely moved with the instruction counts: fib ran 10% slower with 2% fewer instructions after the first change, its time going into the front end (delivery from the decoded-instruction cache). Padding the removed instructions with NOPs of the same size brought the time back. So where the hot code falls in 32- and 64-byte windows decides more than these instructions do. Compile time stayed within 1–2% (instructions per IR instruction 700 / 629 / 566 before the address fold, 700 / 626 / 572 after).

Not done, and open: doubles live across a call get no register on x86-64 (System V keeps no `xmm` register), even when the call is on a cold path inside a loop. In newton_sqrt, the loop's doubles go through stack slots and `rax`. Saving them around the call instead would need a slot for each and liveness at each call. Not ported yet: forwarding stores to loads, jump threading with blocks left out of the layout, recognizing when a `brif` edge with arguments needs no moves, edge moves in order, `use_hi`, and values ending at a call kept in argument registers.

The differential test did not reach several of these before: its only callee, a Rust function, preserved more registers than the conventions require, and no generated load or store had a computed address. The helper is now reached through an assembly stub that overwrites every register a callee may (and, for an internal-convention extern, the callee-saved ones too), and loads and stores go through `slot + constant` and `slot + index * 8` addresses. Planted bugs in variables' liveness and in the address folds now fail it, on both platforms.

### Entries besides the first (2026-12-14)

Asked for by the host, whose compiled functions are all entered as `(ctx, start, regs)`: a dispatch on `start` picks where the code begins, and the arguments are read from memory. A caller that is compiled code itself always starts at the beginning and may know things about the arguments, so it wants a second way in that skips the dispatch and takes the arguments in registers.

`create_entry_block(sig)` makes a block that is an entry of its own: its parameters are `sig`'s, less the pinned parameter (`pin_param`), which it shares with the first entry. In the IR the pinned value is then defined at every entry: the verifier computes dominators from a root above all entries, and takes the pinned value as defined there. Nothing may branch to an entry, and its signature returns what the function does, in the same calling convention. `CompiledFunction::entries` gives each one's offset in the code. Printed as `entry block3 = (i64, i64, f64) -> (i64)` among the declarations.

Each entry block gets the whole prologue at its start: the frame (the same size for every entry, so the epilogue and the unwinder need nothing new), the callee-saved registers, the zeroed slots, and the parameters moved from the registers they arrive in, the pinned one into `rbx`. Its parameters, like the first entry's, never get an argument register as their place, so those moves never overwrite one still to be read. A zeroed slot that an entry block writes whole before reading it is not zeroed by that entry's prologue (`set_first` is a bit per entry). An entry is laid out wherever the builder switched to it first; values live across its position in the layout are ones it cannot reach (the verifier sees to that), and its prologue writes only its own parameters' places. `set_cold_block` lays an entry out last only if it is marked cold itself: `finalize` looks for the hot blocks from every entry not marked cold, not from the first alone, which put an extra entry, and the blocks only it leads to, among the cold ones (fixed 2026-12-14, `an_entry_not_marked_cold_is_laid_out_with_the_hot_code`). In `srclocs` the prologue has the location of the entry block's first instruction, so that a host's listing shows it under that instruction's heading (`an_entry_prologue_has_its_first_instructions_location`).

The host tried taking arguments in registers through such an entry and did not keep it: its arguments live in a register file in memory that the callee reads anyway, so a parameter saved one cached load and cost moves and a register held across slow paths. It calls its entry with the context and the register file only, to skip the dispatch and checks it has proved.

Tests: `entries_besides_the_first` (two entries with different signatures, a float among the arguments, the pinned pointer and a variable read in the block all three reach), and `verifier_checks_entries`. In the differential test a quarter of the random functions have a second entry, laid out before or after the rest, which jumps to the block the first entry jumps to with its own arguments, some changed; Cranelift, which has one entry a function, gets a function of its own for it, whose entry block jumps to the translated block. 20,000 cases pass in release and debug builds. Three planted bugs are caught: no variables zeroed by a second entry, its parameters allowed the argument registers, and the pinned register not set by it. Compile time, by instructions with `compare` (the random functions of before, without entries): small −0.03%, medium +0.04%, large +0.14%. A first version built a list of every entry's parameters for each function and cost +0.5%. Not yet: AArch64, where `compile` says so.

### Compiling apart from installing (2026-12-08)

`Compiler::compile(&Function) -> CompiledFunction` needs no module. The result holds no addresses: each call of a module function is `movabs rax, 0; call [rax]`, with a relocation (`Reloc { offset, func }`) at the immediate. `Module::install(id, &compiled)` checks the declaration, the signature and that every callee is declared, copies the code into the pending batch, and patches each call: for a function of the module, the address of its cell, called through (`call [rax]`, `FF 10`); for an external function, its address, called directly (`call rax`, `FF D0`, by changing the ModRM byte). `define_function` is `compile` and `install` in one, reusing the module's buffers, and returns the `CompiledFunction` it made. `Module::relocated(&compiled, base)` gives the code with the calls patched as it runs at `base`, without reading executable memory; the host's listings use it. A call can also be near (next section).

For listings, every instruction carries a `SourceLoc` (a `u32` the front end chooses, set with `FunctionBuilder::set_srcloc`; none by default). The code generator records where each instruction's code starts; `CompiledFunction::srclocs()` gives spans `start..end → loc` that cover the whole code, in order, with neighbours of the same location merged and the prologue under no location. `data_ranges()` marks jump tables, which a disassembler must not decode. `cargo run -p thinjit-ref --bin listing [--color|--no-color] [SEED [BLOCKS [INSTS]]]` shows a random function's IR with each instruction's machine code under it, using `iced-x86` as the host does: offsets from the function's start, hex as `0x…`, spaces after commas and around `+`, `-` and `*`, and colours on a terminal (off with `NO_COLOR`). The IR printer also spaces offsets: `load.i64 v4 + 8`. Recording the spans costs one push per instruction; the benchmark shows no difference above noise.

### Near calls (2026-12-14)

On x86-64 a call of an absolute address took two instructions, `movabs rax, imm64` and `call rax`, 12 bytes. A direct `call rel32` (`E8`, 5 bytes) reaches only ±2 GiB, and a plain `mmap` puts code terabytes from the host's own. Asked for by the host, whose compiled code calls its runtime functions everywhere.

- `Module::with_code_near(anchor)` reserves address space (64 MiB at a time, inaccessible, `MAP_NORESERVE`; `MEM_RESERVE` on Windows) within 1 GiB of `anchor`, an address in the host's code. It tries 32 random 64 KiB-aligned addresses in that window first, as LuaJIT does (`lj_mcode.c`), so the code's address stays random rather than a fixed distance from the host's; then every multiple of 64 MiB in it from the ends inward, below the anchor first, since the `brk` heap grows up from just above a program's code. If none can be had, the module is one made with `new`.
- An external function declared within 1 GiB of the anchor (less a page) is near (`Module::near_calls`): any two addresses in the window are less than 2 GiB apart. `define_function` tells its compiler which (`Compiler::set_near_calls`), and calls of those compile to `call rel32`, with a relocation marked `near` at the displacement. A host compiling with a `Compiler` of its own does the same; `install` refuses near calls a module cannot reach.
- `finalize` takes whole pages from the reservation, fills in the displacements now that the code's address is known, then makes the pages writable, copies the code and makes them executable (`commit`), as before with fresh memory. When the window has no space left, code without near calls goes to fresh memory anywhere; code with them fails to finalize.
- Calls of the module's own functions still go through their cells (`movabs rax, cell; call [rax]`), so that redefinition keeps working. `call_indirect` of a constant address still loads it.
- AArch64 has it since 2026-12-17, with `bl`, which reaches 128 MiB: the window is 64 MiB each way, reserved 4 MiB at a time. It can fill up, so code with near calls then goes to fresh memory too, and calls through stubs added after it (`reach_from_afar`).

The differential test compiles each random function twice, with and without near calls. In the host: instructions −0.10% over its 65 benchmarks (one per call); cycles −0.48% (best of three alternating runs), single benchmarks moving −12% to +14% with the same instruction counts: where the code falls.

### The pinned convention (2026-12-15)

Nearly every compiled function of the host takes the same two things: a context, the same in every call, and a pointer into an array it uses as a stack, which a call moves on by a constant. With `CallConv::Internal` both were moved into argument registers for each call, moved to their own registers by the callee, and read back from the caller's frame after it.

`CallConv::Pinned` is `Internal` but for its first two parameters, which must be integers (the verifier checks). They are in `rbx` and `r15` (`x19` and `x20` on AArch64) in every function of the convention, for the whole function, as `pin_param` would keep one; they are passed there, and the callee gives them back as it got them. A call that passes on the caller's own first one has nothing to do for it. One that passes its own second one plus a constant makes one addition before the call and one subtraction after it (`Function::pinned_step`); the `iadd` in the IR then has no code of its own. A call that passes other values loses the caller's (`Function::pins_lost`), which are read back from the frame after it, as after an `Internal` call. A landing pad reads both back. Entries besides the first share both.

A function of another convention that calls a pinned one keeps nothing in the two registers (`sets_pins`). On AArch64 the arguments that go there are part of the call's parallel move.

Tests: `pinned_parameters_survive_calls_and_unwinding`, `the_pinned_convention_takes_two_integers_first`. In the differential test a third of the functions are pinned; assembly in `generate.rs` enters them and checks that both registers come back, and a pinned helper overwrites all the others. 20,000 cases pass on x86-64, and 10,000 on AArch64 under qemu (there without entries besides the first, which it does not have).

### Links (2026-12-15)

A host that compiles functions one by one as they get hot has calls of functions not compiled yet. It had to read the callee's address from memory, test it and call through it, each time.

`Module::declare_link(name, sig)` declares a function that stands for another: `set_link(id, Some(function))` says which, and `None` again for none. `is_linked` in the IR is nonzero where it stands for one, and only then may the link be called. In a module with code near the host's, where `is_linked` is used only by the `brif` right after it, whose edges have no arguments, the two are one 5-byte instruction (4 bytes on AArch64): `jmp` to the other way while the link is not set, and `nop` once it is. The call is one `call rel32`. `set_link` rewrites both in place, at every use. Elsewhere the test and the call read the link's cell, which is 0 while it is not set.

Rewriting makes the page writable and then executable again, so no other thread may be running the module's code at the time: a host that shares a module between threads must not set links while they run. `CompiledFunction::link_tests` gives the places, and `Module::relocated` shows the tests as `nop`.

Test: `links_stand_for_what_they_were_last_set_to`.

### Notes for a host that walks frames (2026-12-15)

`create_frame_slot(size)` makes the stack slot right under the frame pointer, at `[fp - size]`, for what the host keeps in each frame. `CompiledFunction::internal_calls()` gives, for each call with an internal convention, the offset it returns to and its source location, by which the host can tell from a return address which call a frame made. A callee with an internal convention returns without giving `rbp` back; the caller makes it from `rsp`.

### Functions without frames: tried, not kept (2026-12-15)

On x86-64 a function of an internal convention can return without having made its frame on the ways through it that make no call. What has a place in the frame is then in the red zone, at the same address. The code that makes calls builds the frame on its way in; cold code also drops it on its way back. Built (the local branch `no-frames-tried`) and correct: 20,000 differential cases passed.

It saved 5–8% of the instructions of small recursive functions (0.4% over the host's benchmarks), and no time. Cycles over eight placements of the code, with frames and without: 60.2 and 60.6 M in the host's `fib`, 20.6 and 20.6 in `tak`, 74.7 and 78.6 in `ackermann`, 91.9 and 92.1 in `closures`, 280 and 278 in `generators`. A `push`, a `mov` and a `sub` whose results nothing waits for cost next to nothing there. In `fib`, single placements said anything from −19% to +14%.

### Threads (2026-12-08)

- `Module` is `Send` and `Sync`. Changing it (`declare_*`, `define_function`, `install`, `finalize`) takes `&mut`; calling its code, `get_function` and `landing_pad` work through `&`, from any number of threads.
- Compiling is the expensive part and needs no module, so it can run on any thread: build IR on the VM thread, compile on a background thread, install on the VM thread. That is the shape of the host's background compile thread for Cranelift.
- Redefinition is safe while other threads call. New code goes into fresh memory, made executable before the callee's cell is set with a release store; executable memory is never written again. A call reads the cell once, so it runs either the old code or the new, whole. Old code stays mapped until the module drops.
- Dropping a module unmaps its code: no thread may be running it then. That is the owner's to ensure.
- The host currently gives each OS thread its own JIT, so it needs `Send` (made inside the thread is enough today) and, for a background compiler, `Send` compiled code. Sharing one module between threads works but the host does not need it yet.

## Measurements

### Standalone host patterns (2026-12-15)

[`thinjit-bench`](host-benchmarks.md) builds 26 functions directly with the IR builder. Use `cargo run --release -p thinjit-bench` to time compilation, compilation through publication and execution separately. Each function is checked against Rust. The suite needs neither the host nor Cranelift.

Before the guard changes, on an i7-13620H, CPU 2, the release binary compared with itself in three alternating rounds under Linux `perf stat` gave geometric mean cycle ratios of 0.996 for execution and 1.003 for compilation. Both instruction ratios rounded to 1.000. Individual cycle ratios varied more. In the first column, `float-exit` took 31,064 user cycles per call and `float-middle` took 100,172 for the same 8,192 iterations with the cold call earlier in the IR. The counters include amortized process setup. Use these cases to diagnose changes, then check the [whole host workload](x86-64-optimization-review.md) and `compare` before drawing conclusions about performance.

### x86-64 loop polls and guards (2026-12-15)

The first experiment in the [x86-64 review](x86-64-optimization-review.md) uses [thinjit-bench](host-benchmarks.md) as the primary development benchmark. Four changes work together.

- An unsigned byte load used only by the next emitted `brif` becomes `cmp byte ptr [base + offset], 0` at the load's source location. This covers simple and stack addresses. Scaled-index loads still use the ordinary path. No read moves across another instruction. If the branch also passes the value to a block parameter, it still needs the byte in a register or slot.
- A register masked with 0 through 255 and tested only for zero can use a low-byte test such as `test r10b, 1`. Memory operands keep their original width.
- An integer comparison can pass flags through one empty jump when its only use is the first instruction of the next emitted block, a `brif`. Count all incoming edges separately from the reachability check used for loop widening. A second predecessor, even a back edge, rules this out.
- If the true edge has no arguments and the false edge needs arguments, branch straight to the true block and emit the false edge's copies inline. Previously the true path took an extra jump.

Release builds before and after, i7-13620H, CPU 4. Five alternating rounds of `compare.py --phase both`, median hardware counts per case. Ratios are after ÷ before. The suite row is the geometric mean for cycles and instructions, and the sum for bytes.

| Case | Execution cycles | Retired instructions | Bytes before → after |
|---|---:|---:|---:|
| poll | 0.999 | 0.909 | 82 → 79 |
| collatz | 0.888 | 0.939 | 163 → 160 |
| flags | 0.895 | 0.849 | 104 → 92 |
| mixed | 0.935 | 0.989 | 652 → 604 |
| resume | 0.997 | 0.975 | 179 → 175 |
| large | 1.001 | 1.000 | 14,814 → 13,278 |
| All 26 | 0.990 | 0.979 | 20,053 → 18,327 |

The poll fold alone took 0.977× the cycles and 0.942× the instructions on the six cases it affected. Most of the cycle gain came from `collatz`. Shortening masks mainly saved space. The large case alone accounts for 1,536 of the 1,726 bytes saved. Passing flags alone removed instructions but took 1.056× the cycles in one run of `flags`. Removing the extra jump as well made this case faster.

Compiling the 26 cases took 1.011× the cycles and 0.998× the instructions. In a separate five-round wall-clock check, summing the median per case, compilation took 363.1 → 365.1 µs and compilation through publication took 526.8 → 524.5 µs. The release `compare` check with `COMPARE_ONLY` took 45.62 → 45.39 ms small, 35.56 → 35.53 ms medium and 25.66 → 25.65 ms large. These are medians of five alternating runs on the same random IR, before extending the generator. Compare within each pair because CPU frequency varied between sessions.

The generator now emits byte polls and conditional branches across empty jumps. Tests cover all byte values, multiple uses, source locations, mask width, low-byte register encodings and a second incoming edge. The 20,000-case release differential test passes.

The largest standalone cycle increases were `indexed` (+1.9%), `constant` (+1.5%) and `tagged` (+1.2%). Their instruction counts barely moved.

**Whole-program check.** Host `ac384b6`, CPU 2, fixed hash seed, warmup and three alternating rounds, taking each build's lowest user-cycle count per program. All 64 successful programs produced matching output. Both builds rejected `context_managers`. Cycles were flat at 1.0003× geometric mean and 11.250 → 11.260 billion summed, including compilation. Retired instructions fell to 0.985×. Cycle ratios were 0.943 for `gcd`, 0.980 for `lcg`, 0.992 for `nested_loops` and 0.986 for `fizzbuzz`. Unpinning the worker cases changed `threads_cpu` from 0.989 to 0.917 and `pool_map` from 0.950 to 1.026.

A seven-round follow-up on selected regressions used median cycles on CPU 2. Slowdowns persisted in `string_index` (+12.4%), `set_membership` (+10.9%), `fib` (+6.6%), `collatz` (+4.2%) and `star_args` (+2.2%). Both `csv_parse` and `list_build` were within 1% on repeat. The host's `collatz` retired 17.3% fewer instructions. The standalone win does not predict its whole-program speed. The [follow-up](#regression-checks-2026-12-15) separates machine load from code placement.

A separate timed build measured the host's backend work on CPU 2. Both versions compiled 273 definitions and 291,119 IR instructions. Summing per-program medians over three alternating rounds gave **60.01 → 59.93 ms** (0.999×), well within the 2× limit. Generated code totaled 1,351,887 → 1,334,573 bytes (−1.3%). Use the paired baseline here. Absolute times differed substantially from the earlier profiling session.

### Regression checks (2026-12-15)

Machine load does not explain the slowdowns in the original pair of host executables. The size of a slowdown in two separately linked programs can still mislead us about the cost of the generated code.

I reran the original release executables on two different physical P-cores, CPUs 2 and 6, one at a time. For each program and core I discarded one warmup block, then ran ten four-process blocks. Each block used either ABBA or BAAB in random order, with A the old executable and B the new one. The order of programs also varied. The host revision, hash seed, input and cache directory stayed fixed. Outputs matched within each block.

Each cell for CPU 2 or 6 is the median change in user cycles, comparing the two B runs with the two A runs in each block. The last three columns pool both cores. The repeat difference is the median absolute percentage difference between the two middle runs of the **same executable**. It measures typical variation, without giving a confidence interval.

| Program | CPU 2 | CPU 6 | Slower blocks | Task CPU time | Repeat difference |
|---|---:|---:|---:|---:|---:|
| string_index | +12.4% | +11.1% | 20/20 | +11.7% | 0.9% |
| set_membership | +10.6% | +9.8% | 20/20 | +9.6% | 0.3% |
| fib | +6.3% | +4.3% | 16/20 | +6.1% | 3.3% |
| collatz | +3.9% | +4.6% | 20/20 | +3.8% | 1.1% |
| star_args | +2.1% | +2.0% | 19/20 | +1.9% | 0.3% |

Linux `perf stat` recorded no CPU migrations across 400 measured processes. The median ratio of user cycles to reference cycles differed by less than 0.5% between builds for each case. The sibling hardware thread accumulated no busy ticks in `/proc/stat` during 396 runs. Excluding the four affected blocks moved `string_index` on CPU 6 from +11.1% to +12.3%. Other medians changed by less than 0.2 percentage points. Tick sampling can miss brief interference. The result for `fib` is the noisiest.

Repeating on CPU 2 with a second pair of release builds containing backend timers changed `string_index` to −4.2% and `set_membership` to +0.1% over five blocks. Relinking and instrumentation both changed in this check. It motivated an experiment holding the entire host binary fixed.

#### Holding the host executable fixed

I built one temporary release executable with four independent switches in a scratch copy of the backend. The switches choose between the old and new instruction sequences for byte polls, short mask tests, flags across jumps and direct branches. I checked the seven function listings across these five programs. With switches off or on, they matched the corresponding original executables after normalizing relocated addresses. I compared whole-process cycles with the same native helpers and runtime in both arms. These switches and the diagnostic padding below are absent from production code.

At normal placement I repeated the ten-block ABBA/BAAB test on CPU 6 with this single executable. The clock speed had changed since the original experiment. Within this comparison the ratio of cycles to reference cycles matched within 0.1% between arms for each program.

| Program | Original pair, CPU 6 | Single executable, CPU 6 | Single executable repeat difference |
|---|---:|---:|---:|
| string_index | +11.1% | +3.3% | 1.2% |
| set_membership | +9.8% | +0.4% | 0.7% |
| fib | +4.3% | +3.6% | 2.1% |
| collatz | +4.6% | +3.4% | 1.7% |
| star_args | +2.0% | −0.2% | 0.2% |

The large loss in `set_membership` and the smaller loss in `star_args` disappeared within repeat variation. The original host builds differed in more than the instructions executed in JIT code. Native code layout is one possible contributor. The tests do not isolate a particular helper. The other three cases still warrant attention.

The clearest case is `collatz`. I shuffled the four individual changes, four leave-one-out variants, all off and all on in each of seven rounds on CPU 2. At the normal entry address, median counts relative to all off were as follows.

| Changes | Cycles | Instructions | Branch misses |
|---|---:|---:|---:|
| Pass flags only | −8.8% | −13.8% | −1.4% |
| Short mask tests only | +0.8% | 0.0% | −1.3% |
| All except short mask tests | −9.3% | −17.3% | −1.6% |
| All except passing flags | +2.3% | −3.5% | −1.0% |
| All | +5.3% | −17.3% | +38.4% |

In `chain_length`, two shorter tests move the parity branch from offset `0xcb` to `0xc5` when passing flags. The two versions with and without short tests do the same dynamic work to the precision of the instruction counts. The difference in misses is large enough to investigate code placement directly.

I repeated the comparison at four entry offsets. A temporary change inserted unused bytes before the first function in each publication batch. The CPU never executes that padding. I verified the offsets in the host's perf maps. Both arms used the same offset, with all eight combinations shuffled in each of five rounds on CPU 2. Each cell compares median cycles with all changes enabled against all disabled.

| Program | Page start | +16 bytes | +32 bytes | +48 bytes |
|---|---:|---:|---:|---:|
| string_index | +3.3% | −2.0% | −1.9% | +6.7% |
| set_membership | +0.8% | +0.4% | +2.9% | +0.1% |
| fib | +3.0% | +4.4% | −1.1% | +2.8% |
| collatz | +6.5% | −21.0% | +6.1% | −15.1% |
| star_args | −0.5% | −0.2% | −0.9% | +0.3% |

For `collatz` at page start, branch misses rose from 995,000 to 1,378,000. At +16 they fell from 1,352,000 to 982,000. Both the baseline and the candidate are sensitive to placement. These are whole-process counters. They cannot identify the exact branch responsible or establish a specific predictor mechanism.

A finer sweep on CPU 2 varied the entry offset from 0 through 31 bytes. I shuffled all 96 combinations of offset and code shape in each of three rounds. The candidate took fewer median cycles than the old code at 29 of 32 offsets. It lost at 0, 24 and 28. Only offsets 0 and 16 in this sweep preserve the usual 16-byte alignment, so the win count does not predict production performance.

| Code shape | Parity branch in function | Entry offsets with over 1.2 million median branch misses |
|---|---:|---|
| Original | `0xd9` | 4, 8, 12, 16 |
| All except short mask tests | `0xcb` | 18, 22, 26, 30 |
| All | `0xc5` | 0, 4, 24, 28 |

Adding each offset to the branch address gives the **same four residues modulo 32** in all three rows, 1, 5, 9 and 29. This makes the parity branch a useful landmark for reproducing the effect. Other nearby instructions move with it. Reverting short tests moves the high-miss offsets elsewhere.

**Recommendation.** Keep the four folds for now. Check repeatable regressions with a single executable and vary placement before changing instruction selection. Keep the normal entry placement as the production result. The offset sweep is a diagnostic. Avoid padding for a particular benchmark or predicting speed from code size alone. For `fib` and `string_index`, the contribution of individual branches and native calls remains open.

### x86-64 calls, divisions and explicit load folding (2026-12-15)

The second experiment in the [x86-64 review](x86-64-optimization-review.md) (Phase B) builds on the loop-poll and guard folds above with four changes:

- **Direct divisors and remainder zero-tests.** `divide` divides directly by a 32- or 64-bit register or stack-slot operand (`idiv r/m`) when it is not a constant, `rax`, `rdx` or `only_rax`, avoiding the copy to `rcx`. When a remainder has no quotient paired with it and is only tested for zero by the next `icmp` or `brif`, `def_quotient_remainder` emits `test rdx, rdx` (or `edx`) directly.
- **Zero-compare flags.** `int_compare` emits `test reg, reg` for 32- and 64-bit comparisons with zero. `binary` records live zero-comparison flags from `and`/`or`/`xor` (all conditions, since `OF` and `CF` are cleared) and `add`/`sub` (`eq`/`ne` only, since signed overflow sets `OF`), letting a following zero comparison skip `cmp`/`test`.
- **Call and return moves.** `after_call` skips reloading the pinned parameter (`rbx`) after an internal call when its widened interval has ended. `unread` accepts the second operand of a commutative integer op so a call result in `rax` need not be copied first, and `target` computes a single-use value directly in `rax` when the next instruction returns it (gated on a per-block field, `returned`, so loop bodies pay one branch). Since 2026-12-16 this also holds where the `return` is in a block of its own that the block jumps to and that is next in the code, and for the instruction before the one whose result is returned, if that reads it from `rax`: `mov rsi, [m]; shl rsi, 1; mov rax, rsi` became `mov rax, [m]; shl rax, 1`. Compile time did not change; neither did the instructions the host's benchmarks run (+0.01%), so the gain is a `mov` in small functions.
- **Explicit load folding.** A single-use, exact-width 32- or 64-bit `Load` from a base-plus-offset or stack-slot address folds directly into an immediately following `icmp` (`cmp reg, [m]`, swapping the condition when the load is on the left), integer `add`/`sub`/`and`/`or`/`xor`/`imul`, or scalar `fadd`/`fsub`/`fmul`/`fdiv` (second operand only, preserving NaN payload order).

**Negative result (`cmp [mem], imm`).** Folding a spilled or loaded operand with an immediate into `cmp [mem], imm` before a branch retired fewer instructions but regressed cycles by +7.0% on `recursive` and +9.1% on `fields` on the i7-13620H, because `cmp [mem], imm; jcc` does not macro-fuse while `cmp reg, imm; jcc` does. Both `int_compare` and `fold_load` leave immediate comparisons on registers.

Release builds before (after experiment 1) and after, i7-13620H, CPU 2. Five alternating rounds of `compare.py --phase both`, median hardware counts per case. Ratios are after ÷ before.

| Case | Execution cycles | Retired instructions | Bytes before → after |
|---|---:|---:|---:|
| indexed | 0.920 | 0.957 | 137 → 134 |
| particles | 0.974 | 0.958 | 148 → 140 |
| resume | 0.991 | 0.974 | 175 → 172 |
| recursive | 0.997 | 0.922 | 140 → 127 |
| gcd | 0.998 | 0.940 | 115 → 111 |
| remainder | 1.001 | 0.917 | 131 → 123 |
| divisible | 1.001 | 0.926 | 143 → 134 |
| All 26 | 0.995 | 0.984 | 18,327 → 18,260 |

Compiling the 26 cases took 1.011× the cycles and 1.029× the instructions. On random IR (`compare` on CPU 2, best of five), thinjit compiled at 93.4 ns/inst small (25.70 ms), 95.9 ns/inst medium (19.77 ms) and 94.4 ns/inst large (14.09 ms), well within the 115 ns/inst Phase B target. Focused tests cover direct divisors, remainder zero-tests, ALU zero-flags with signed overflow, folded loads and call-result/pinned-register handling. The 20,000-case release differential test passes. Whole-program host validation (with placement checks) remains to be run.

### x86-64 parallel moves, selective call liveness and stack forwarding (2026-12-15)

The third experiment in the [x86-64 review](x86-64-optimization-review.md) (Phase C) builds on Phase B with three changes:

- **Parallel edge-copy resolution.** When a branch's arguments overlap its destination's parameters (up to 16 arguments), `moves` resolves copies by physical location in registers instead of staging every argument through frame scratch, breaking cycles with `rcx` (GPR/slot) or `xmm0` (XMM) and copying slot-to-slot via `xmm0`.
- **Selective call liveness for `F64` values.** When a floating-point interval contains a normal `call`/`call_indirect`, `place_values` checks whether the value is actually live strictly after each call inside `[lo, hi]` using a bounded forward walk (128-instruction budget per value, stopping at the value's defining block). Values whose only covered calls lie in disjoint cold exits (such as `float-middle`) stay in `xmm8..xmm15`.
- **Private stack-slot load forwarding.** For private whole-width, single-type stack slots with fewer than 4 uses (leaving hotter slots to `choose_var_regs`), `forward_loads` forwards `stack_store` values to `stack_load`s within a block and across single-predecessor `jump`/`brif` chains, lets `dying` reuse the stored register, and drops the stores and prologue zeroing once all reads of a slot are forwarded.

**Negative result (`movsd` for spilled `F64` edge copies).** Switching `move_to` from `movq rax, xmm; mov [rbp+d], rax` to `movsd [rbp+d], xmm` sped up `float-middle` before selective call liveness, but regressed `float-rejoin` by +18.4% (and +38.2% with `movsd` slot-to-slot) due to back-to-back XMM store-forwarding latency on the i7-13620H. `move_to` was kept on the GPR path.

**Compile-time bound.** Without an instruction cap on `live_across_calls`, large random functions in `compare` regressed from 14.09 ms (94.4 ns/inst) to 32.08 ms (214.8 ns/inst). Capping the walk at 128 instructions per value brought `large` back to 14.72 ms (98.6 ns/inst) with no change to `float-middle`.

Release builds before (Phase B) and after, i7-13620H, CPU 2. Five alternating rounds of `compare.py --phase both`, median hardware counts per case. Ratios are after ÷ before.

| Case | Execution cycles | Retired instructions | Bytes before → after |
|---|---:|---:|---:|
| float-middle | 0.186 | 0.917 | 136 → 131 |
| rotate | 0.543 | 0.551 | 126 → 89 |
| gcd | 1.001 | 0.745 | 111 → 95 |
| float-slots | 0.999 | 0.858 | 109 → 89 |
| float-rejoin | 0.998 | 0.867 | 159 → 146 |
| All 26 | 0.916 | 0.952 | 18,260 → 18,169 |

`float-middle` dropped from 90,506 to 16,807 cycles (matching `float-exit`'s 16,813 cycles, eliminating the 5.4× layout regression). Compiling the 26 cases took 1.031× the cycles and 1.007× the instructions. On random IR (`compare` on CPU 2, best of five), thinjit compiled at 97.5 ns/inst small (26.82 ms), 103.6 ns/inst medium (21.35 ms) and 98.6 ns/inst large (14.72 ms), well within the 140 ns/inst Phase C target. Focused tests cover mixed parallel copy cycles, cold-exit vs rejoining float calls, and stack-slot forwarding with join invalidation. The 20,000-case release differential test passes. Whole-program host validation remains to be run.

### x86-64 spill weights and short backward branches (2026-12-15)

The fourth experiment in the [x86-64 review](x86-64-optimization-review.md) (Phase D) builds on Phase C with two changes:

- **Loop- and use-weighted spill eviction.** When `place_values` has no free register, it scores `v` and each held value with `uses.min(64) * (if in_loop { 8 } else { 1 })` (using `self.loops` via binary search) and evicts the lowest-weight held register, breaking ties by furthest end. Functions without spills pay nothing.
- **Short backward branches.** `Asm::jmp` and `Asm::jcc` emit the 2-byte `rel8` forms (`eb` / `70+cc`) directly when jumping to an already-bound label within signed-byte range, avoiding `fixups` entries and `finish()` patching on short loop back-edges.

**Negative result (forward branch compaction pass).** A single-pass in-place compaction pass over `fixups` to shorten forward `jmp rel32`/`jcc rel32` branches cost +4.2% compile cycles (+6.3% on `large`) and regressed execution cycles by +1.3% across the 8 tested cases (`collatz` +4.8%, `fields` +3.2%, `indexed` +1.4%, `rotate` +1.3%). Only zero-overhead short backward branches were kept.

Release builds before (Phase C) and after, i7-13620H, CPU 2. Five alternating rounds of `compare.py --phase both`, median hardware counts per case. Ratios are after ÷ before.

| Case | Execution cycles | Retired instructions | Bytes before → after |
|---|---:|---:|---:|
| pressure | 0.847 | 1.070 | 743 → 637 |
| mixed | 0.950 | 0.910 | 604 → 558 |
| rotate | 0.988 | 1.000 | 89 → 86 |
| gcd | 1.003 | 1.000 | 95 → 89 |
| collatz | 0.995 | 1.000 | 160 → 151 |
| All 26 | 0.993 | 0.999 | 18,169 → 17,942 |

Compiling the 26 cases took 1.009× the cycles and 1.011× the instructions (`large` compile dropped to 0.991×). On random IR (`compare` on CPU 2, best of five), thinjit compiled at 99.0 ns/inst small (27.24 ms), 104.4 ns/inst medium (21.53 ms) and 98.5 ns/inst large (14.70 ms), well within the 160 ns/inst Phase D target. Unit tests cover backward short-branch boundaries (`-128` vs `-129`). The 20,000-case release differential test passes.

**Whole-program check (Phases A–D combined vs `f5a8936`).** Host `ac384b6` built in an isolated archive, CPU 2, fixed hash seed (`0`), warmup and three alternating rounds, taking each build's lowest user-cycle count per program. All 64 successful programs produced matching output; both builds rejected `context_managers`.

- **All 64 programs:** geometric mean **0.9922× cycles** and **0.9750× retired instructions**; summed cycles fell from 11.478 to 11.417 billion (0.9947×), including startup and compilation.
- **26 programs with ≥50% samples in generated code:** geometric mean **0.9819× cycles** and **0.9477× retired instructions**.
- **Notable wins:** `pool_map` (0.887× cycles), `defaultdict_graph` (0.898×), `gcd` (0.911× cycles, 0.882× instructions), `nested_loops` (0.918×), `objects` (0.947×), `binary_tree` (0.952×), `typed_particles` (0.961× cycles, 0.928× instructions), `lcg` (0.963× cycles, 0.925× instructions) and `mandelbrot` (0.971×). `primes` and `collatz` retired 18.0% and 17.5% fewer instructions (0.994× and 1.009× cycles). The largest whole-process slowdowns in this separate-executable pair were `generator_pipeline` (+6.9%, 0.991× instructions) and `tak` (+6.8%, 0.953× instructions).
- **Host backend compilation:** in a separate paired timed build over three alternating rounds on CPU 2 (273 definitions, 291,119 IR instructions), summing per-program medians gave **32.63 → 34.61 ms (1.061×)** (`datetime_math` 4.71 → 4.95 ms, `regex` 2.54 → 2.82 ms, `operator_methods` 2.43 → 2.55 ms), well within the 2× limit. Generated code totaled **1,351,887 → 1,320,016 bytes (−2.36%)**.

### x86-64 branches on float equality, doubles kept from slots (2026-12-17)

A profile of the host's benchmarks showed two small leftovers in float code:

- **`fcmp eq` and `ne` before a branch.** `ucomisd` reports "equal" in two flags, as an unordered pair sets `ZF` too. The bool was made with two `setcc` and an `or` or `and`, then tested. Now, when only a branch reads the bool, there are two jumps: `jne` and `jp` to one side, or `jp` past a `je`. Other uses of the bool still make it.
- **Doubles just stored to or loaded from a stack slot.** For `xmm8` to `xmm15`, the code generator remembers which private slot's double the register holds too (`xmm_slot`). A load of that slot takes it from the register, with no instruction if it is the same one. A store of what the slot holds already makes no code, and neither does a store followed at once by another to the same slot. The note goes when the register or the slot is written, at calls, and at blocks that are not entered only by falling through an edge without arguments.

Measured on an i7-13620H, the host at a fixed commit with each version of thinjit, lowest of 15 alternating runs, whole process. Ratios are after ÷ before.

| Host benchmark | Cycles | Instructions |
|---|---:|---:|
| leibniz | 0.954 | 0.975 |
| newton_sqrt | 0.973 | 0.979 |
| typed_particles | 0.992 | 0.986 |
| builtins_mix | 1.007 | 0.987 |
| mandelbrot | 1.004 | 0.989 |

So two programs gain time, and three only run fewer instructions. Of the host's other 60 benchmarks, none changed its instruction count by more than 0.3%, apart from defaultdict_graph, whose count varies by itself from run to run. All gave the same output as before. Over all 65, instructions are 0.999×. Cycles of that run are not quoted, as the machine was busy.

Of the 26 `thinjit-bench` cases, only `newton` got different code: 0.88× the cycles, 0.95× the instructions.

Compiling takes 1.010× the instructions over the 26 cases, 1.017× on `large`. Cycles, over five of the cases: 1.014×, and 1.034× on `large`. Functions without floats pay most of this too.

The differential test did not reach the new cases at first. The generator now makes functions with more doubles than registers for variables, stores values used nowhere else, passes doubles on edges right after such stores, and compares doubles that are equal or NaN more often. Twelve planted bugs all fail the tests. 60,000 cases pass.

### x86-64: values for the next round, loops with one branch (2026-12-18)

The loop changes AArch64 got on 2026-12-17, brought over:

- **Values computed where they go** (`join_params`). The `i + 1` of a loop is computed in the register of `i`, if `i` is not read after it. An x86-64 instruction often writes its destination before it has read its second operand, so the parameter may be an operand only where a result could take its register over (`dying`), or of a division. A value stays out of it if a call comes between it and the branch, or if the parameter has no register.
- **A conditional branch goes straight to its target** when its arguments are all in place already (`no_moves`).
- **One branch a round** (`small_head`). A loop's head of up to three instructions and a branch is emitted again in place of a jump back to it, but not from cold blocks.
- **Alignment.** A loop whose ways back are all such jumps is aligned after its head. Any other is aligned at its head.
- `x + c` in the register of `x` is `add`, not `lea`.

On `thinjit-bench`, an i7-13620H, lowest of 51 alternating runs, after ÷ before:

| Case | Cycles | Instructions |
|---|---:|---:|
| poll | 0.684 | 0.708 |
| rotate | 0.738 | 0.733 |
| pressure | 0.773 | 0.751 |
| helper | 0.801 | 0.754 |
| dispatch | 0.814 | 0.816 |
| tagged | 0.828 | 0.850 |
| fields | 0.836 | 0.804 |
| flags | 1.072 | 0.790 |
| collatz | 1.083 | 0.845 |
| All 27 | 0.926 | 0.843 |

`flags` and `collatz` run fewer instructions and gain nothing. Looked into on 2026-12-18, with separate launches on a core whose other thread was idle:

- **`collatz`** takes about the same time: the median is 1.005× the cycles over 353 launches of 100 calls each, and 1.015× over about 200 launches of 800. The table compares the lowest runs. Those are 6–8% apart because the old code's times vary more between launches, so its luckiest ones are lower. The cause of that spread was not found.
- **`flags`** is slower, by 10% at the median. Both versions take two jumps a round, and fetching code is the limit, so fewer instructions save nothing. The same two loops were assembled by hand and moved a byte at a time. Where a loop touches two 64-byte lines, a round takes 3.0 to 3.7 cycles. One byte on, where it touches a third, it takes 4.8. Both versions are in the good range. The old one starts at one of its best places, and the new one would have to start 4 to 10 bytes later. No general rule for that was found, so the alignment stays at 64.

Open: a `cmov` in place of the inner branch of `flags` took 2.0 to 2.2 cycles a round, by hand. It can lose where the branch is predicted well and its operands are slow to compute. Not evaluated further.

**Compiling** takes 1.114 times the cycles and 1.097 times the instructions, geometric mean over the cases. Most of them are one small loop, which pays the most. `large`, which has almost no loops, takes 1.03 times as long.

**The host gains next to nothing**, as expected: it keeps loop state in memory, and most of its loops already end in a conditional branch. Over its 65 benchmarks, cycles are 0.998× and instructions 0.999×, with the same output. closures (0.974×) and boxed_ints (0.986×) run fewer instructions. generator_pipeline took 1.10 times the cycles with the same number of instructions. The added time is in the host's own code, not in compiled code.

The first version ran 1.6% *more* instructions on the host, up to 20% on tuple_unpack. The host's loops end in a branch to the head, and jump there only from a cold path. That jump was enough to have them aligned after the head, so each round ran through the padding. The suite had no such loop. It has one now, `poll-last`.

Tests: `next_values_from_either_operand`, `counters_read_after_the_next_is_made`. The generator makes next values with the parameter as either operand, reads counters after the next one is made, and passes variables on. Of 16 planted bugs, 14 fail the tests. The other two each drop a check that is kept for safety or to save time: whether blocks come after their dominators, and whether the parameter has its place yet.

### x86-64: bit tests (2026-12-19)

In the code the host gets for its 65 benchmarks, 993 of 149,500 instructions were a `test` of a register the instruction before had just set the flags for. Nearly all were one thing: after each call, the host tests a single high bit of the result. That took a 10-byte constant, an `and` and a `test`.

- `x & y` read only by the next branch, `select` or comparison with 0 is now a `test` for two registers or a 32-bit constant, also where the branch reads it directly.
- If `y` has one bit set, too high for a 32-bit constant, it is `bt x, bit`, and the constant makes no code unless something else uses it (`fold_bit_tests`).
- A branch on the result of an `add`, `sub`, `or` or `xor` uses the flags that left.

`thinjit-bench`, lowest of 457 alternating runs: `mixed` takes 0.859× the cycles and 0.824× the instructions, `collatz` 0.899× and 0.848×. The other cases have the same code. Compiling takes 0.989× the cycles and 0.996× the instructions.

On the host, the code is 1.6% smaller (775,613 to 763,463 bytes). Run time does not change: 0.9999× the instructions, as these tests are run rarely. 13 of the 993 are left.

Tests: `bits_tested_for_the_next_instruction`, `bits_tested_of_constants`. The generator makes such tests with the bit as either operand, and uses the constant again at times. It found a miscompile while this was written: for `5 & (1 << 40)`, the constant was dropped but still read.

Fixed the same day, after the first commit: where `x` was loaded by the instruction before, the load was folded into the `and`, which then read the dropped constant. The generator hardly ever tested a bit of a word just loaded. Now it does, and finds the bug within 1,000 functions. Debug builds also check that no dropped value is read (`ld`).

### x86-64: no jump over a jump (2026-12-19)

In the code the host gets, 213 conditional branches only went around a `jmp`: `jne +5; jmp X` where `je X` does. The branch had an argument that was in its parameter's register already, but only values put there by `join_params` were known to need no move. So room was made for moves, and none came. Now any argument in its parameter's register counts (`same_place`). One of the 213 is left.

The code is 0.13% smaller. Run time does not change, as nearly all of these are on slow paths. Compiling takes 1.003× the instructions, and 1.02× the cycles.

**Tried, not kept:** where neither target of a branch comes next, making the conditional jump the one that goes back to the loop, so that a round takes one jump less. In `collatz` that saved 3% of the instructions, but took 1.033× the cycles at the median of 500 launches, with 12% more mispredicted branches. The host's code has no such place.

### x86-64: masked bits compared, one bit changed (2026-12-19)

**Masked bits compared** (`masked_equal`). The host asks `(x & 7) == 1` of nearly every object it uses: is this a pointer? `(x & 5) == 5` asks for a float. `x` is needed afterwards, so that was a copy, an `and` and a `cmp`. If the mask `m` has all the bits of `c`, then `(x & m) == c` exactly if `((x - c) & m) == 0`: a `lea` and a `test`. It is done where `x` would have to be copied. First it was only for masks of the low bits, as I took others not to work. A planted bug that let every mask through passed all tests, and turned out to be right.

**One bit changed** (`changed_bit`). The host clears one high bit of a word after each call, with a 10-byte constant and an `and`. A constant with one bit set or clear, too high for an immediate, is now a `btr`, `bts` or `btc`, and makes no code itself unless something else uses it. A constant that fits 32 bits unsigned is loaded with a 5 or 6 byte `mov`.

**A branch with both ways to one place**, through blocks that only jump on, is no branch. The host's code had 56, each to the next instruction.

On the host's 65 benchmarks, all together: 0.993× the instructions, with the same output, and the same cycles (1.001×). Programs that use objects most gain: matrix takes 0.960× the cycles and 0.956× the instructions, abstract_shapes 0.962× and 0.972×, match_classes 0.973× and 0.969×. A few take 2 to 4% more cycles for the same instructions; where the code lies changes with every build. The code is 2.1% smaller (762,694 to 746,485 bytes). Compiling takes 1.01× the instructions.

**Looked at, not done:**

- *`cmov` for a small if/else.* In the host's code no branch skips only plain arithmetic: each also skips a load, a store, a call or another branch. There is nothing to replace.
- *The other large constants.* Of the 9,200 left, 4,400 are addresses of types and helpers, and 2,000 say where to go on after an exit. Loading them from memory is no faster.

**Tried, not kept: short jumps forward.** Jumps back are already short (2 bytes, not 5 or 6) where they reach. A jump ahead was made short if its target was at most 12 instructions on, and the function compiled again with long ones if one did not reach: 5 of the host's 254 functions. The host's code got 2.0% smaller, but ran no faster (1.001× the cycles), and compiling took 1.008× the instructions. `remainder` and `divisible` took 2.7× the cycles for the same instructions: in its new place, their branch on the data was mispredicted 3,733 times a call, not 21.

Fixed the same day, after the first commit: for a 64-bit `x` and a mask below 0, only the low 32 bits were tested, so `(x & -8) == -8` held for `0xffffffff`. The new test of pairs found it (`crates/thinjit-ref/tests/pairs.rs`).

Tests: `masked_bits_compared`, `masked_bits_used_again`, `one_bit_changed`, `branch_to_one_place`.

### x86-64: what the host's benchmarks run (2026-12-19)

The host's 65 benchmarks, sampled precisely. Each benchmark counts alike. Compiled code is 42.5% of the cycles (47.9% of the instructions), and compiling is 3.0%. The rest is the host's own runtime.

How much some ideas could save at most, in instructions of the whole run:

| Idea | Share of the run |
|---|---|
| Addresses of types in 32 bits, so that a comparison needs no `movabs` | 0.5% |
| A bool made and then tested | 0.4% |
| `and`, `or` or `setcc`, then a `test` of the same, where a block starts between | 0.5% |
| Reading a slot just written | 0.25% |
| A test that is always true (`or x, 1`) | 0.03% |

None is worth building for the average. Single benchmarks have more: the `and` before a `test` is 4.6% of `collatz`, whose hot loop written by hand without it takes 0.97× the cycles. The same loop with its variables in registers takes 0.86×, but the host tried that and gained nothing over all its benchmarks.

### x86-64: compiling the host's functions faster (2026-12-20)

The benchmark for compile time compiles one function thousands of times, so caches and branch predictors know it. The host compiles each function once. All 278 functions the host compiles in its 65 benchmarks (210,884 IR instructions) were therefore captured and replayed, each compiled once per round. They cost about 400 cycles per IR instruction. They also have many more calls, blocks and variables than the benchmark's functions, and the profile showed costs the benchmark hides: 11% went to binary searches in lists of calls, and 7% to the liveness of variables.

Each change against the one before it, over all the functions. The code made is the same to the byte, there and for 30,000 random functions:

| Change | Cycles | Instructions | Kept |
|---|---:|---:|---|
| A pinned call's own step counted where the call is met, not asked of every instruction | 0.992 | 0.993 | yes |
| Positions kept in the lists of `try_call`s and clobbers while placing values, which come in order, instead of three binary searches for each value | 0.954 | 0.948 | yes |
| The last reader looked at first for whether a value lives on after a call; another round of variable liveness only if a block that is branched back to changed; loops looked up only for blocks that are branched back to | 0.987 | 0.988 | yes |
| What is known of each value (uses, hints, join) in one record | 0.987 | 0.985 | yes |
| Each value's slot and register in that record too | 1.003 | 0.997 | no |
| Each block's successors kept in a list | 0.998 | 1.017 | no |
| Instructions put together in a 64-bit word instead of an array of bytes | 1.009 | 1.016 | no |
| Variable liveness checked only at the branches back, after each round | 0.998 | 1.003 | no |

Together 0.922 in cycles and 0.915 in instructions. The benchmark, whose functions have few calls, shows no change (1.005).

The work on loops (2026-12-18 and 2026-12-19) had cost 11–15% on the benchmark, but only 6% on the host's functions. They now compile in 0.980 of the cycles they took before it.

One more thing showed when the same was done for AArch64 (below): the list of the functions a function calls, which the module checks, was searched from its start for each call and filled with newly allocated signatures. It now remembers where each function was put and uses its buffers again. That saves 0.4% of the instructions here, and 8.4% on AArch64, where every function imported into the IR is listed, called or not.

### x86-64: results made where they live (2026-12-20)

The profile of the host's benchmarks shows register moves whose source is not needed afterwards: 1.5% of the instructions. They are there because `div`, `mul`, `setcc` pairs and `ret` want fixed registers. What was done about the largest group, divisions by constants, without any change to the allocation of registers:

- The dividend is read from its own register. It used to be copied to `rcx` first.
- A quotient or a remainder asked for alone is made in its own register, not in `rax` or `rdx` and then moved. The remainder is `x - q * c` with one `sub`, instead of a `neg` and an `add`.
- A remainder that is only compared with 0 is not made: `cmp x, q * c`, or `test x, 2^k - 1` for a power of two.
- A bool from comparing doubles is made in its own register, as one from integers already was.

`x % 3` for a signed `x` in `rsi`, result in `rdi`:

```
before: mov rcx, rsi; movabs rax, M; imul rcx; mov rax, rdx; shr rax, 63; add rax, rdx
        imul rdx, rax, 3; neg rdx; add rdx, rcx; mov rdi, rdx
after:  movabs rax, M; imul rsi; mov rax, rdx; shr rax, 63; add rax, rdx
        imul rax, rax, 3; mov rdi, rsi; sub rdi, rax
```

The host's 65 benchmarks, lowest of 15 runs: 0.994× the instructions. `fizzbuzz` 0.924×, `tuple_unpack` 0.943×, `threads_cpu` 0.949×. In cycles 0.997× without `sieve`, which ran the same instructions in 0.60× the cycles, so that was not this change. Single benchmarks with equal instruction counts differed by up to 7% both ways. `fizzbuzz` took 0.936× and `tuple_unpack` 0.950×. Compiling costs the same number of instructions, and 1% more cycles.

Not done, as each would need `rax` to be given to values, which nearly every instruction uses as scratch: the result of a call moved out of `rax` (0.2%), a value from an earlier block moved to `rax` to return it (0.3%), and the dividend of a real `idiv` (0.2%).

The random functions always divided by a constant for the quotient and the remainder together. They now also ask for one of them, and for whether the remainder is 0.

### x86-64: flags kept into the next block (2026-12-20)

A block used to start with nothing known of the flags. If the only way into it is to fall out of the block before, they still say what they did there (`falls_into`, which doubles kept from slots use already). So `and rdi, 3`, a jump to the next block and there `test rdi, rdi; jne` needs no `test`. The same holds after a branch, for both a bool and the value an `and`, `or`, `xor`, `add` or `sub` made.

- The flags are kept only where their value is also used in another block. That is one check at each branch, instead of a walk at the start of nearly every block.
- `and`, `or` and `xor` of bools and other 8-bit integers work on the low byte, so that their flags say whether it is 0.
- `x & c` read only by the next block's first instruction, which compares it with 0, is a `test x, c` without a copy (`tested_next`).

The host's 65 benchmarks, lowest of 11 runs: 0.992× the instructions (`collatz` 0.910×, `pool_map` 0.930×, `fizzbuzz` 0.959×) and 0.996× the cycles. `collatz` is not faster (1.01×): its time goes to branches predicted wrongly. Compiling the host's functions takes 1.009× the instructions, 0.02% of the host's time.

Tried and not kept: passing on what `rax` holds too. It saved 200 of 1,009,000 bytes of code and made compiling 0.3% slower.

The test of pairs now also puts a branch between the two instructions, at times with a second way into the block, from code that changes the flags. Of 12 bugs planted in this, the tests catch 11. The other leaves out a check that is made a second time elsewhere.

### x86-64: loads of what was just stored (2026-12-20)

A load of 8 bytes takes the value the function itself has just stored there, or loaded from there, and reads no memory (`Known`, `take_known`). The host writes a register of its VM and reads it again in the next of its operations.

- **Where.** Only across blocks with one way in, each falling out of the one before. The host's front end gives each operation blocks of its own, so within one block there was nothing to find: the first version, which stopped at the block's end, changed no code at all.
- **The same place** is the same address value and offset; or both addresses were read from the same stack slot, with no write to it between, and no one has the slot's address. The host reads its base pointer from a variable again for each operation.
- **What ends it.** A store through any other address, as that may be the same memory; a store that overlaps; a call, an atomic access or a fence. A load never takes a value of another type or size. At most 8 places are known at a time.
- **How.** Candidates are noted in the prepass and decided after it, when all branches to each block have been seen. The value then counts as read at the load, so its register or slot is kept until there. The store stays.

The host's 65 benchmarks, lowest of 11 runs: 0.995× the instructions and 0.995× the cycles (`builtins_mix` 0.970× the instructions, `pool_map` 0.972×). Compiling takes 1.027× the instructions and 1.033× the cycles. That is 0.06% of the host's time, and is included in the figures before.

`crates/thinjit-ref/tests/memory.rs` is a new test: random chains of loads and stores through addresses that may be the same, against Cranelift. It found a miscompile in the first version, after 200,000 functions. An address read from a variable before a loop was taken for the variable's value in a later round, and so a store through it was thought to miss a place it wrote. What a known value rests on now includes the addresses of the stores it has outlived.

**Together.** Results made where they live, flags kept into the next block and these loads take the host's 65 benchmarks to 0.981× the instructions and 0.985× the cycles (lowest of 9 runs). Compiling the host's functions takes 0.971× the cycles it did the day before: the work on compile time that came first pays for all three.

### The four x86-64 changes on server processors (2026-12-20)

The sections above were measured on the laptop. The same builds on Google Cloud, pinned to one vCPU, builds in turn. Run time is the host's 65 benchmarks, lowest of 9 runs, geometric mean; compile time is the host's 278 functions replayed. Below 1 is better. All four together, against the code before them:

| Processor | Run time: cycles | Instructions | Compile time: cycles | Instructions |
|---|---:|---:|---:|---:|
| Xeon 6985P-C (Granite Rapids) | 0.982 | 0.982 | 0.971 | 0.949 |
| Xeon 8581C (Emerald Rapids) | 0.984 | 0.982 | 0.970 | 0.949 |
| EPYC 9B45 (Zen 5) | 0.976 | 0.982 | 0.970 | 0.949 |
| i7-13620H, the laptop | 0.985 | 0.981 | 0.971 | 0.949 |

Each change against the one before it, in cycles, run time / compile time:

| Change | Xeon 6985P-C | Xeon 8581C | EPYC 9B45 |
|---|---:|---:|---:|
| Compiling faster | 1.003 / 0.922 | 0.999 / 0.921 | 0.998 / 0.928 |
| Results made where they live | 0.994 / 1.008 | 0.993 / 1.006 | 0.996 / 1.005 |
| Flags kept into the next block | 0.991 / 1.006 | 0.997 / 1.008 | 0.984 / 1.009 |
| Loads of what was just stored | 0.994 / 1.038 | 0.995 / 1.039 | 0.998 / 1.032 |

- The first change makes the same code, so its run times show the noise: 0.3%.
- Each of the others helps on each processor, though some by little more than the noise. The EPYC gains most from the flags: `collatz` takes 0.76× the cycles there with all four, `newton_sqrt` 0.79× and `set_membership` 0.81×.
- Single benchmarks move by up to 7% the other way, with fewer instructions: where the code lies in memory matters as much.

### AArch64: the four x86-64 changes (2026-12-20)

What the sections above describe for x86-64, done for AArch64 as far as it applies there. Found with a count of the instructions the host's 65 benchmarks run, as for x86-64.

- **Loads of what was just stored** (`Known`, `take_known`), with the same rules. The first walk over the function finds them. The ways into each block are counted before that walk now, so only whether a slot's address is taken is left to check after it.
- **Results made where they live.** Most already were, as instructions here name their result's register. Left were two. A 64-bit product checked for overflow was made in a scratch register and then moved. A 32-bit division by a constant took one instruction to extend the dividend and one or two more to shift: `smull` or `umull` and one shift now do it.
- **Flags kept into the next block.** The flags already held on into a block that only the one before falls through to. But a comparison was joined with its branch or `select` only within a block, and the host's comparisons are in a block of their own: `cmp; cset; b.ne`. They are now joined across a jump that makes no code (`follows`, `runs_on`). `cset` fell from 2.6% of the instructions run to 1.6%.
- **Compiling faster.** The list of called functions (above); slots' reads found in a list of the instructions that name slots, not by walking the function again, up to three times; another round of variable liveness only if a block that is branched back to changed; a shorter test for whether a constant fits in a logical instruction; the known stores not copied from a block to the one right after it.

All together, against the code before them. Run time is the host's 65 benchmarks, lowest of 9 runs on Axion and 7 on the A76, geometric mean; compile time is the 270 functions the host compiles in 64 of them, replayed (`threads_cpu`, left out, compiles on several threads). Below 1 is better:

| Processor | Run time: cycles | Instructions | Compile time: cycles | Instructions |
|---|---:|---:|---:|---:|
| Google Axion (Neoverse V2) | 0.993 | 0.983 | 0.905 | 0.893 |
| Cortex-A76 | 0.993 | 0.983 | 0.938 | 0.893 |

Each change against the one before it, in the order they were made:

| Change | Run time: cycles, Axion | Cortex-A76 | Instructions | Compile time: cycles, Axion | Cortex-A76 |
|---|---:|---:|---:|---:|---:|
| List of called functions | same code | same code | 1 | 0.946 | 0.958 |
| Loads of what was just stored | 1.001 | 0.997 | 0.997 | 1.009 | 1.019 |
| Products and quotients in place | 0.995 | 1.001 | 0.998 | 0.967 | 0.990 |
| Comparisons joined across blocks | 0.999 | 0.996 | 0.988 | 1.042 | 1.025 |
| The rest of compiling faster | same code | same code | 1 | 0.942 | 0.947 |

- The gain at run time is smaller than on x86-64, where the same four give 0.976–0.985× the cycles. Part of them was in place here already. The other instructions saved seem to have cost little: these processors run several at once.
- `primes` runs 0.875× the instructions, `pool_map` 0.89×, `collatz` and `fizzbuzz` 0.90×. In cycles `collatz` takes 0.92× on Axion and 0.97× on the A76, `leibniz` 0.93× and 0.95×.
- `fizzbuzz` takes 1.06× the cycles on Axion and 1.00× on the A76. Where the code lies in memory moves single benchmarks by more than any of these changes: `list_build` took 1.22× the cycles on Axion after the second one, and the usual number after the third, with nearly the same instructions.
- The products in place changed no instruction count of compiling, but its cycles on Axion by 3%: that much of the compile times, too, is placement.

The product has its low half computed first. With the high half first, `collatz` took 1.10× the cycles it does now on the A76: the multiplier is busy for longer with that one, and the next round waits for the low half.

**Two old bugs found.** The test of memory, new since the change to x86-64, had not run on AArch64 with many cases:

- A value needed after a loop's start could lose its register in a block of the loop that is laid out after the loop and jumps back into its middle. This was so since the backend's first version (`live_in_a_loop_block_laid_out_after_it`).
- `atomic_rmw` with an operand that a call had just returned, still in `x0` though its place is in the frame, and with an address in the frame too: the address was moved to `x0` first. This was so since 2026-12-17 (`atomics_on_what_a_call_returned`). Found by 1,000,000 cases; 200,000 had passed.

Of 16 bugs planted in the new code the tests catch 15. The other leaves out a check that the one next to it implies. Three went unseen at first, so the tests got new cases: products checked for overflow made in an operand's register, in loops; the second of two instructions in a cold block; and steps in the test of memory that a branch may go past.

### Joined comparisons, loops that end with one branch (2026-12-20)

From a count of what the host's 65 benchmarks run on AArch64. The first two are on x86-64 too. A fourth idea, pairs of loads and stores, was not kept (below).

- **One branch back.** A branch at the end of a loop, where neither target comes next, was a conditional branch out of the loop and a jump back. Now the conditional branch goes back, and only leaving the loop takes the jump too. Likewise, of a cold and a normal target, the normal one gets the conditional branch.
- **A comparison tested twice** (`split.rs`, on both). The host has many branches of the form `if t == 3 || t == 5 { if t == 3 { … } else { … } }`. Both comparisons were made into bools and joined, and the first was tested again in the block after. It is now two comparisons, each with a branch straight to where control goes in the end. The block that only tested again has no code. On x86-64 every `and` or `or` of two comparisons right before a branch becomes two jumps, also without such a block. On AArch64 the next one is better for those.
- **Comparisons joined in the flags**, only on AArch64. The second comparison is a `ccmp`, `ccmn` or `fccmp`: it compares only if the first leaves the answer open, and sets fixed flags otherwise. The result is read by a branch, a `select` or another join, so chains work. A bool that is not in the flags joins one that is with `ccmp w, #0`.

Each step against the one before it, on the Cortex-A76, 65 benchmarks, lowest of 5 runs, geometric mean (the last two steps with pairs in both builds). Below 1 is better:

| Change | Cycles | Instructions |
|---|---:|---:|
| One branch back | 1.001 | 0.992 |
| Comparisons joined in the flags | 0.996 | 0.991 |
| A comparison tested twice | 0.998 | 0.997 |

All together, run time and compile time:

| Processor | Run time: cycles | Instructions | Compile time: cycles | Instructions |
|---|---:|---:|---:|---:|
| Cortex-A76 | 0.989 | 0.981 | 1.019 | 0.998 |
| Google Axion (Neoverse V2) | 0.996 | 0.981 | 1.014 | 0.998 |
| i7-13620H, the laptop | 0.999 | 0.993 | 1.009 | 1.008 |
| Xeon 8581C (Emerald Rapids) | 0.994 | 0.993 | 1.015 | 1.008 |
| EPYC 9B45 (Zen 5) | 0.991 | 0.993 | 1.002 | 1.008 |

- **Less time is saved than instructions.** These processors run several instructions at once, and the ones saved were mostly not what they waited for.
- On x86-64, 24 benchmarks run fewer instructions: 0.981×, and 0.987× the cycles. The other 41 run the same number and take 1.007× the cycles, so that much comes from where the code lies in memory. `generator_pipeline` is the worst, 1.13× with the same instructions. Twice as many of them come from the decoders instead of the cache of decoded instructions. Another build that makes the same machine code takes 1.02×.
- Fewest instructions on x86-64: `match_classes` 0.93×, `binary_tree` 0.93×, `match_dispatch` 0.94×.
- On the A76 `abstract_shapes` runs 0.87× the instructions and takes 0.94× the cycles; `binary_tree` 0.91× and 0.95×; `string_scan` 0.95× for both. `generator_pipeline` takes 1.10×, but one and the same build of it varied from 324 to 385 million cycles between runs.
- The code of the host's functions is 0.978× the size on AArch64, 0.997× on x86-64.
- Compiling got 1% slower on x86-64 and about 2% on the A76, where it runs no more instructions. At first it took 1.6% and 2.5% more instructions, counted with callgrind. Looking for the pattern only where two bools are joined brought it down.
- On the server processors (lowest of 9 runs), the benchmarks that run fewer instructions take 0.979× the cycles on the EPYC, 0.988× on the Xeon and 0.996× on Axion. The others take 0.999×, 0.998× and 0.997×, so the slowdown of unchanged code seen on the laptop is not there.

The tests: `joined_bools` (`tests/run.rs`) compiles 5,700 functions that join comparisons of every two kinds, with their results known. The random generator now makes joins, chains of them and the form that tests a comparison twice.

Of 28 bugs planted in this, the tests catch 22. Four change nothing that a program can see, such as a mask that is not needed. Two took out checks that turned out not to be needed, and these are gone now. Five went unseen at first, so `joined_bools` got new cases: a comparison with a value in memory under register pressure, a constant other than 0 or 1 joined to a bool, a second way into the block that tests again, something else done in that block, and the second comparison tested again instead of the first.

**Pairs: tried, not kept.** On AArch64 the assembler made two loads or two stores of neighbouring 8-byte words, one right after the other, one `ldp` or `stp`. That saved 1% of the instructions and made the benchmarks slower on the Cortex-A76 (5 runs, against the same code without pairs):

| | Cycles | Instructions |
|---|---:|---:|
| Loads only | 1.005 | 0.993 |
| Stores only | 1.003 | 0.997 |
| Both | 1.007 | 0.990 |

`properties` took 1.08× the cycles, `tak` 1.03× with 0.95× the instructions. A small test on the board says why. On this core one `ldp` takes as long as two `ldr`, and one `stp` as long as two `str`. And what an `stp` stored can be read back only about 2 cycles later than after two `str`, which counts where arguments are stored and read again at once.

On Axion they make no difference on the whole (9 runs, against the same code without pairs):

| | Cycles | Instructions |
|---|---:|---:|
| Loads only | 1.001 | 0.993 |
| Stores only | 0.998 | 0.997 |
| Both | 0.998 | 0.990 |

With both, `sieve` takes 0.93× and `mandelbrot` 0.97×, but `list_build` 1.10× and `boxed_ints` 1.06×. So pairs stay out there too.

### Against current Cranelift (2026-12-20)

`thinjit-ref` is built against Cranelift 0.138.2, the latest release, and `compare` also runs Cranelift with `regalloc_algorithm=single_pass`, its register allocator for compile speed ("1pass" below). Cranelift `main` (0.140.0-dev, wasmtime `150776e`) was built in a separate worktree; the translation needed one argument less. The differential test passes 20,000 cases against both.

i7-13620H, one P-core, generic x86-64 builds, the two alternating, medians of 3 runs. Compile time: how many times thinjit's time Cranelift takes (small / medium / large functions):

| Cranelift setting | 0.138.2 | `main` |
|---|---|---|
| `speed` | 12.1 / 8.9 / 8.4 | 11.9 / 8.4 / 7.6 |
| `none` | 10.2 / 8.6 / 7.9 | 10.6 / 8.6 / 7.8 |
| `speed`, 1pass | 8.7 / 6.0 / 5.2 | 8.5 / 5.8 / 4.8 |
| `none`, 1pass | 5.2 / 3.8 / 3.4 | 5.4 / 3.9 / 3.4 |

thinjit took 129 / 145 / 135 ns per IR instruction. Run time of the random functions, thinjit's time ÷ Cranelift's (below 1: thinjit's code is faster):

| Cranelift setting | 0.138.2 | `main` |
|---|---|---|
| `speed` | 0.86 / 1.00 / 0.89 | 1.07 / 1.04 / 0.90 |
| `none` | 0.65 / 0.83 / 0.86 | 0.92 / 0.90 / 0.85 |
| `speed`, 1pass | 0.77 / 0.92 / 0.83 | 0.94 / 0.95 / 0.83 |
| `none`, 1pass | 0.59 / 0.78 / 0.80 | 0.81 / 0.84 / 0.80 |

- **These figures are lower than those of 2026-12-13** (17.7 / 14.3 / 9.1 times at `speed`). The random functions are longer and more varied now. Apart from that, thinjit itself compiled the same random functions 6–14% slower than on 2026-12-15, and the code for them has not become faster. [benchmarks.md](benchmarks.md#results-by-machine) has the two parts. Most of that is won back now (next section); the figures here are from before. With `3836e77` thinjit takes 118 / 134 / 124 ns per IR instruction, and Cranelift 0.138.2 takes 13.3 / 9.6 / 9.1 times as long at `speed`, 11.2 / 9.3 / 8.5 at `none`, 9.6 / 6.5 / 5.6 at `speed` with 1pass and 5.7 / 4.1 / 3.6 at `none` with 1pass.
- **Cranelift's `main` makes faster code than the release,** at every setting: the small functions take 0.80× the time at `speed`, the medium ones 0.96×. On the small ones it is now 7% faster than thinjit's. The cause was not looked into.
- `main` also compiles the large functions about 10% faster at `speed`.
- Cranelift's fastest setting, `none` with `single_pass`, still takes 3.4–5.2 times thinjit's time, and its code runs 1.25–1.7 times as long.
- Cranelift's `speed` code for large functions is half the size of thinjit's (3.5 bytes per IR instruction against 6.9), though it runs slower here.
- The random functions are programs no real front end writes. The 27 workloads and the host's 65 benchmarks are in [benchmarks.md](benchmarks.md), both against 0.138.2. The host's own Cranelift backend is on 0.131.3; it was moved to 0.138.2 in a copy, only to measure this.

### Compile time won back on functions that do not profit (2026-12-20)

The optimizations since 2026-12-15 were for patterns in the host's code. On the random functions of 2026-12-15 they made no code faster, but compiling took 11% / 13% / 5% more cycles (small / medium / large functions). To find out which cost what, the generator of 2026-12-15 was built with thinjit at each commit since then, and the instructions it runs counted (callgrind, per IR instruction). The largest steps:

| Commit | small | medium | large |
|---|---:|---:|---:|
| Integers kept in registers past calls on other ways (`912324f`) | +37.7 | +60.6 | +40.4 |
| One bit changed without a constant; any mask compared (`225f7c8`) | +15.5 | +9.6 | +6.9 |
| Values computed where they go (`a0d2538`) | +13.2 | +11.3 | +9.7 |
| A prologue without needless moves and stores (`0eb0d62`) | +7.7 | +7.8 | +8.0 |
| The frame pointer is `rbp` itself, not a copy (`b881844`) | +7.7 | +7.9 | +9.2 |
| `CallConv::Pinned` (`30ad9cc`) | +6.0 | +7.2 | +8.2 |
| Internal functions keep no frame pointer (`b93663b`) | +6.5 | +3.4 | +3.4 |
| Compile the host's functions faster (`6b89603`) | −34 | −51 | −85 |
| All, 2026-12-15 to `a812bdf` | +75 | +72 | +15 |

Five more added 1.5–4.7 each on small functions, the rest less. What changed:

- **`live_across_calls` goes to the last use first.** It looked at every instruction after a call, block by block, until it found a use or had looked at 128. On the random functions 98% of the answers are "live", and a value met in one block only is always live: its interval ends at a use after the call. That one is now answered at once. For the others the search goes breadth-first through the blocks reached from the call, and stops when it comes to the block of the value's last use and that instruction reads it. Only if it never does are the instructions it went past read. The budget is the same. On the host's functions 70% of the answers are "not live", and none is about a value in one block, so for them the search changed little.
- **Checks only where they can be true.** Whether a constant changes one bit is asked only if the function has such a constant, which `analyze` notes. Whether a result is best made in `rax` for a return is asked only from the instruction before the one that makes the returned value. The frame and stack pointers get their registers from a list of their instructions, not from a check of every value.
- **Instructions that make no code are skipped** in the block loop, before the source location, the flags and `inst`. The flags are kept for moves in their own arms of `inst`, not saved and restored around every instruction.
- **Tables refilled by one function, not inlined.** There are 23 `clear` and `resize` pairs. Inlined, each was its own code, and compiling a small function runs most of them once.
- **`Module`: frames in a list.** `finalize` put each function's frame into a `BTreeMap`, which cost 2 instructions per IR instruction on small functions. Now they go into a `Vec`, with one map entry per `finalize`. `frame_at` searches the map and then that call's part of the list.

Counted on the laptop's P-core (cycles and instructions per IR instruction, medians of 9 runs alternating; the code of 2026-12-15 is the base):

| thinjit | Cycles | Instructions | Branch misses |
|---|---|---|---|
| 2026-12-15 (`6f10534`) | 363 / 385 / 365 | 785 / 727 / 672 | 5.09 / 6.31 / 5.76 |
| `a812bdf` | 404 / 435 / 384 (1.11 / 1.13 / 1.05×) | 860 / 800 / 687 | 5.56 / 7.16 / 6.12 |
| now | 366 / 393 / 361 (1.01 / 1.02 / 0.99×) | 761 / 696 / 602 | 5.10 / 6.51 / 5.85 |

By the wall clock, with `compare` (medians of 3 runs, alternating): 97 / 103 / 97 ns per IR instruction on 2026-12-15, 109 / 116 / 103 at `a812bdf`, 99 / 106 / 97 now. On today's random functions, which use more of the new optimizations, 128 / 145 / 133 ns at `a812bdf` and 118 / 134 / 124 now (0.92 / 0.92 / 0.93×).

- **What is left is not in instructions.** It now runs fewer than on 2026-12-15, but takes as many cycles. The extra slots are nearly all in the front end. The code that compiling one small function touches grew from 64 KB to 82 KB with the new optimizations, and is 81 KB now. At `a812bdf` 16% more of the micro-ops came from the legacy decoders instead of the cache of decoded instructions. Two tries to use less memory per value (`Span` of 48 bytes instead of 52, and refilled with `fill`) gave nothing measurable, and were not kept.
- **The host's functions compile in 0.970× the cycles** (0.953× the instructions) than at `a812bdf`: the 278 functions that its 65 benchmarks compile, replayed, with the same code.
- **The code is the same,** byte for byte, for the host's functions and for 30,000 random functions but 47. In those 47 the search decides "defined here" by where the value is first met, which assumes that dominators come first in the layout. In code that never runs a use can come before its definition; then the search goes on further than it has to, or answers for a call that never runs. Without that shortcut all 30,000 are the same.
- `frames_by_address` (`tests/run.rs`) checks `frame_at` and the alignment over five `finalize`s. Of 14 bugs planted in the new search, checks and skips, the tests catch 9; the other 5 change no code that runs, or only lose an optimization (the same-code check sees those). Of 5 planted in `Module`, all are caught.

### Earlier measurements

The figures below were taken against the Cranelift release of their day, which was older.

`cargo run --release -p thinjit-ref --bin compare`: the same random functions compiled by thinjit and by Cranelift. The random functions mix integer and float arithmetic, narrow integers, branches, stack memory and calls. Compile time runs from finished IR to callable code, best of 5.

2026-12-08, tier 0, x86-64 Linux. This is the second run of the day: the random functions now also contain jump tables, `try_call`s and atomics, so they are not the same functions as in the first run.

| Workload | IR instructions | thinjit | Cranelift `none` | Cranelift `speed` |
|---|---:|---:|---:|---:|
| 2000 small functions | 135,131 | 6.9 ms (51 ns/inst) | 177 ms (26×) | 234 ms (34×) |
| 200 medium functions | 130,051 | 7.0 ms (54 ns/inst) | 173 ms (25×) | 193 ms (28×) |
| 10 large functions | 109,426 | 5.5 ms (51 ns/inst) | 92 ms (17×) | 106 ms (19×) |

The Cranelift figures include translating thinjit IR into Cranelift IR, about 8–11 ms of each. That stands in for a front end building Cranelift IR itself. Verifying first adds about 70–90% to thinjit's time.

- **Code size:** 17–20 bytes per IR instruction, against Cranelift's 3.5–5.8.
- **Run time:** the generated code ran 1.4–2.4 times slower than Cranelift's. In the first run, on functions without atomics, it was 2.5–5 times slower. Locked instructions cost the same whoever compiles them, so they hide part of the difference; the first run is the fairer measure of the gap.

That gap is what tier 1 is for.

2026-12-08, third run, after splitting `Compiler` from `Module` and recording source spans. The generator now mixes every value into the result, so the functions are bigger again (the instruction counts differ from the table above). The machine was loaded (load average 4–7), so expect ±30% noise:

| Workload | IR instructions | thinjit | Cranelift `none` | Cranelift `speed` |
|---|---:|---:|---:|---:|
| 2000 small functions | 260,479 | 11.6 ms (45 ns/inst) | 324 ms (28×) | 390 ms (34×) |
| 200 medium functions | 161,904 | 14.2 ms (88 ns/inst) | 438 ms (31×) | 326 ms (23×) |
| 10 large functions | 111,865 | 5.8 ms (52 ns/inst) | 100 ms (17×) | 113 ms (20×) |

The same benchmark built from the commit before the split ran in the same conditions at 11.6, 14.8 and 5.5 ms: no change above noise. Code ran 1.6–2.2 times slower than Cranelift `none` and 1.5–2.0 times slower than `speed`.

The 50 ns per instruction is itself slow for a one-pass emitter, and it hasn't been profiled yet. 10–20 ns should be reachable.

2026-12-09, after closing the run-time gap: compiling 24.1 / 20.9 / 15.9 ms against 21.9 / 18.8 / 14.5 ms before, on the same functions (best of 5, alternating runs); Cranelift `none` 7.3–12.8 times slower, `speed` 7.9–15.3. The run-time results are in "Closing the run-time gap".

2026-12-09, cheap compile-time fixes, from a profile of thinjit alone. The profile is flat: emitting code takes about 42%, `place_values` 31%, the prepass 17%, allocation and copying under 4%. Tried one at a time, each against the one before (best of 7 interleaved runs, noise 0.1%):

| Change | small | medium | large | Kept |
|---|---|---|---|---|
| Slots only for the values the register scan leaves out, instead of a second walk over all values | −0.7% | −1.8% | −2.1% | yes |
| `first`, `last`, `home`, `lo` and `hi` in one record per value (`Span`) | −2.0% | −1.0% | −1.2% | yes |
| `konst`, `disp` and `reg` in one record per value too | +0.8% | +0.5% | +0.9% | no: emission reads nearby values, so the separate arrays were already in cache |
| Generating code straight into the module's buffer | | | | not tried: the copy is 0.7%, and the growth seen in the profile comes from the benchmark making a new module for each run |
| Less setup per function | | | | not tried: buffers are already reused; memory operations are 3.6% of small functions in all, none above 0.6% |

`compare`, best of 5 alternating runs: 24.3 / 21.1 / 15.9 ms before, 23.4 / 20.4 / 15.5 ms after (−3.4%, −3.4%, −2.7%). The code is the same.

**Tried, not kept: the prepass while building** (2026-12-09, branch `prepass-in-builder`). The prepass is 17% of compile time, so the function kept it up to date as each instruction was appended, and code generation only copied it. That works while a function is built in layout order (every instruction appended to the block laid out last, no parameter added to a block once it is laid out or branched to), and the host builds all its functions so. Otherwise code generation walked the function as before; debug builds ran both and compared them. Compiling alone got 14–17% faster, but building got slower by more, so measured over both:

| | before | after |
|---|---|---|
| Random functions, build and compile, small / medium / large | 35.7 / 43.7 / 49.4 ms | 37.8 / 45.1 / 50.0 ms (+5.7%, +3.1%, +1.2%) |
| The host's eval programs: building the IR | 1,537 ms | 2,252 ms (+47%) |
| … compiling and installing | 1,884 ms | 1,700 ms (−10%) |
| … together | 3,421 ms | 3,952 ms (+15.5%) |

The same steps cost far more spread through a front end's own work than run in one tight loop over the finished function: the per-value tables and the prepass's code compete with the front end's for the caches. The separate walk over the instructions was never the expensive part; what each operand costs is.

2026-12-09, fast paths in emitting code. A profile counting inlined functions put the encoder (`Asm::op`) at 17% of compile time: it pushed each byte separately and was a call per instruction. Each change against the one before (best of 7 interleaved runs, thinjit alone, noise 0.1%):

| Change | small | medium | large | Kept |
|---|---|---|---|---|
| An instruction's bytes put together in a 16-byte array and appended at once | −5.1% | −5.2% | −4.6% | yes |
| The encoder inlined into its callers, which fold its constant opcode, prefix and width (+15 KB of code) | −4.0% | −2.9% | −2.9% | yes |
| A source span started only where the location changes, not per instruction | −3.5% | −3.1% | −2.6% | yes; the best case, as the random functions have one location |
| `unread` checks what reads a result before counting its uses | −0.8% | −1.0% | −0.8% | yes |
| The instruction built in a `u128` instead of an array | +0.7% | +0.7% | +0.9% | no |
| Immediates appended with their instruction | +0.3% | +0.6% | +0.4% | no |
| Writing into 16 bytes of room kept after the code instead of a local array | +2.6% | +2.3% | +1.6% | no |

The code is the same. `compare`, best of 5 alternating runs: 23.5 / 20.3 / 15.5 ms before, 20.3 / 18.0 / 14.7 ms after (−13.9%, −11.7%, −5.0%); Cranelift `none` now takes 7.9–15.9 times as long. The host, over its eval programs (best of 3): compiling and installing 2,124 ms before, 1,900 ms after (−10.5%); building its IR is unchanged (1,711 and 1,723 ms).

2026-12-09, register allocation. `place_values` was the largest phase, 29% of compile time, half of it the register scan. Each change against the one before (best of 7 interleaved runs, thinjit alone); the generated code is the same byte for byte (a hash of all code, with the helper's address blanked):

| Change | small | medium | large |
|---|---|---|---|
| Free and held registers as bitmasks: the first free register is a `trailing_zeros`, and only held registers are visited to take one back (ties to the highest, as before) | −4.8% | −4.8% | −4.8% |
| Constants left out of the order `place_values` walks: the prepass skips a value that is a constant when it first meets it, at its definition | −3.0% | −2.5% | −2.6% |

`compare`, best of 5 alternating runs: 20.3 / 17.8 / 14.7 ms before, 18.6 / 16.6 / 13.6 ms after (−8.5%, −6.6%, −7.4%). The host over its eval programs (best of 3): compiling and installing 1,887 ms before, 1,723 ms after (−8.7%), all 340 passing. Left as they are: the slot pass's heap (about 5% of compile time, the standard structure for it, where a list scanned like the registers could go quadratic on functions with many slots), and the per-value lookups of the register scan, each about 1%.

2026-12-09, smaller instructions. `InstData` was 48 bytes because of `try_call`'s two destinations, 12 bytes each; every other instruction fits in 32. They now live in a table of the function (`Function::try_dests`), and the instruction holds its index (`TryDests`), so every instruction is 32 bytes. The generated code is the same, byte for byte. Thinjit alone, best of 7 interleaved runs: building −0.8% / +0.2% / −0.8%, compiling −0.5% / −0.9% / −1.1% (small / medium / large). The host, which builds 16.9 million instructions over its eval programs, gains more (best of 5): building 1,740 ms before, 1,578 ms after (−9.3%); compiling and installing 1,766 ms before, 1,658 ms after (−6.1%); all 340 passing. Growing `InstData` to 64 bytes, the opposite test, slowed building by 2–8% and left compiling where it was.

Tried at the same time, not kept: the value table split into an array of types and one of definitions (compile −1.3% to +0.6%, building about 1% slower). Measured and not built: register allocation of block-local values while emitting code, which could save at most 8.4% of compile time (skipping those values in `place_values` altogether), less what the emitter would then spend on them, and with no way to evict a value whose code is already emitted; and one backward pass for liveness, allocation and emission. A walk over all instructions that only reads them costs about 9% of compile time, and emission has to read every instruction anyway, so merging passes could save about that much. Against it: a backward pass meets a value's last use before its definition, and widening intervals over loops needs the definition, so it would need liveness at block boundaries, which cost 15–25% of the host's compile time when it was tried.

2026-12-09, what the host spends around thinjit. A profile of the host over its eval programs (all its samples, startup included): compiling 25.6%, building IR in thinjit's builder 15.4%, of which about 10 points are allocation, and 4.3% in the host reading each function's frame size back from its machine code with a disassembler (most of it the disassembler building its tables, once per function). Two additions for it, which change nothing in the code generated:

- `CompiledFunction::frame_size`: the bytes of stack a call of the function takes, from the return address to the end of its prologue's reservation. It stays the same while the function runs, as nothing is pushed for calls.
- `Function::clear` keeps the emptied blocks, and `create_block` reuses their parameter and instruction lists. Before, a cleared function kept its own lists but allocated a new pair for every block, and the host makes one block per bytecode instruction or more.

Measured with the host changed to use both (it builds each function into the last one, cleared, instead of a new one), best of 5 over its eval programs, all 340 passing, same IR: building 1,585 ms before, 1,376 ms after (−13%); compiling and installing 1,511 ms before, 1,375 ms with the frame size alone (−9%); in total 3,096 ms before, 2,797 ms with both (−9.6%). These runs are noisy, about ±6% for one binary from run to run.

2026-12-11, after "unused results, and results in their registers", on a performance core (Cranelift's times include translating the IR for it, about 5% of them). Much of what the random functions compute is never used, and thinjit now gives that no code; real code gains less from it:

| | 2000 small functions | 200 medium | 10 large |
|---|---:|---:|---:|
| IR instructions | 248,357 | 172,184 | 121,386 |
| thinjit | 18.7 ms (75 ns/inst) | 14.1 ms (82 ns/inst) | 9.4 ms (77 ns/inst) |
| thinjit, verifying first | 26.7 ms | 20.9 ms | 14.1 ms |
| Cranelift `none` | 322 ms (17×) | 227 ms (16×) | 127 ms (13.5×) |
| Cranelift `speed` | 383 ms (20×) | 253 ms (18×) | 147 ms (16×) |
| Run time against `none` | 0.85× | 0.90× | 0.70× |
| Run time against `speed` | 0.99× | 1.03× | 0.75× |

2026-12-12, after the 2026-12-11 codegen improvements, `CallConv::Internal`, and the unreachable-block fix (`compare`, best of 5; the random generator also covers `f64` loads, direct stack accesses and unreachable blocks since 2026-12-11):

| | 2000 small functions | 200 medium | 10 large |
|---|---:|---:|---:|
| IR instructions | 248,371 | 170,448 | 120,353 |
| thinjit | 20.7 ms (83 ns/inst) | 15.9 ms (93 ns/inst) | 10.1 ms (84 ns/inst) |
| thinjit, verifying first | 27.8 ms | 21.4 ms | 14.0 ms |
| Cranelift `none` | 318 ms (15.3×) | 229 ms (14.4×) | 128 ms (12.7×) |
| Cranelift `speed` | 382 ms (18.4×) | 258 ms (16.2×) | 146 ms (14.5×) |
| Code, bytes/inst (thinjit / Cranelift `speed`) | 5.8 / 5.2 | 4.9 / 4.9 | 4.6 / 4.4 |
| Run time against `none` | 0.75× | 0.96× | 0.71× |
| Run time against `speed` | 0.92× | 1.09× | 0.76× |

2026-12-13, x86-64, after the ported AArch64 techniques (variables' liveness, values computed into variables, `base + constant` folded at every use). The generator now also makes helper calls with the internal convention and computed addresses, so the functions differ from the runs above:

| | 2000 small functions | 200 medium | 10 large |
|---|---:|---:|---:|
| IR instructions | 273,715 | 206,140 | 149,719 |
| thinjit | 23.2 ms (85 ns/inst) | 18.5 ms (90 ns/inst) | 13.0 ms (87 ns/inst) |
| thinjit, verifying first | 31.5 ms | 26.0 ms | 18.3 ms |
| Cranelift `none` | 352 ms (15.2×) | 258 ms (13.9×) | 148 ms (11.4×) |
| Cranelift `speed` | 419 ms (18.1×) | 289 ms (15.6×) | 165 ms (12.7×) |
| Code, bytes/inst (thinjit / Cranelift `speed`) | 5.7 / 5.0 | 4.8 / 4.6 | 4.8 / 4.0 |
| Run time against `none` | 0.82× | 0.87× | 0.73× |
| Run time against `speed` | 0.97× | 0.98× | 0.78× |

2026-12-12, AArch64 on a 2.0 GHz Cortex-A76 (`compare`, best of 5):

| | 2000 small functions | 200 medium | 10 large |
|---|---:|---:|---:|
| IR instructions | 267,214 | 194,337 | 138,856 |
| thinjit | 63.6 ms (238 ns/inst) | 49.6 ms (255 ns/inst) | 44.7 ms (322 ns/inst) |
| Cranelift `none` | 983 ms (15.5×) | 704 ms (14.2×) | 441 ms (9.9×) |
| Cranelift `speed` | 1,093 ms (17.2×) | 745 ms (15.0×) | 538 ms (12.1×) |
| Code, bytes/inst (thinjit / Cranelift `speed`) | 5.3 / 3.8 | 5.3 / 3.4 | 5.1 / 3.2 |
| Run time against `none` | 0.91× | 0.78× | 1.10× |
| Run time against `speed` | 2.29× | 1.27× | 1.24× |

## Correctness

- `crates/thinjit-ref/tests/pairs.rs` (2026-12-19) tries every instruction that makes a value before every one that can read it, against Cranelift. The code generators merge many such pairs, and each merge has conditions of its own; random functions seldom have a given pair with the constants that matter. The value is either operand, and the result is returned, branched on, selected by, compared with 0 or stored. Types, constants, loads, reuse and block boundaries are random. Each function also gets inputs made from its own constants. A round is about 10,000 functions. 20 rounds take 1 second and are the default; 300 take 15. It was written after a merge of a load and a bit test was pushed with a bug that 20,000 random functions had missed, and at once found another. At 300 rounds it finds all of 11 planted bugs, and both of those. 10.6 million functions pass on x86-64, 425,000 on AArch64 under qemu.
- `crates/thinjit/tests/run.rs` compiles and runs every instruction against Rust's semantics, including the edge cases: NaN comparisons, narrow integers, overflow flags, parallel moves on branches, recursion, and redefinition. It also covers:
  - jump tables, including out-of-range and wide indexes;
  - frame-pointer chains;
  - `try_call` and `try_call_indirect` through a real unwinder, a few lines of inline assembly unwinding through a frame without a pad, 4,000 times over;
  - every atomic operation at every width, against Rust's;
  - an atomic counter shared by four threads;
  - comparisons joined with `and`, `or` and `xor`, in every combination of kinds (`joined_bools`, 2026-12-20).
- `crates/thinjit-ref/tests/differential.rs` compiles 400 random functions with both compilers and compares their results on ten inputs each (`THINJIT_DIFF_CASES=20000` for more; 20,000 passed on 2026-12-08). The random functions include jump tables, `try_call` on its normal path, atomics on the stack, rounding, and variables set and read in any block. Each function returns a mix of every value its last block can see: integers widened, floats by their bits. Before 2026-12-08 only the last few 64-bit integers counted, and a planted bug in `nearest` went unseen. Planted bugs were each caught within the default 400 functions:
  - unsigned `<` compiled as `<=`;
  - a jump table's bounds check off by one;
  - atomic subtract compiled as add;
  - `nearest` compiled as `trunc`;
  - variables' slots not zeroed on entry.
- `crates/thinjit/src/x64/asm.rs` tests the encoder's bytes against the assembler.

## Coverage of what the host's JIT uses

Taken from the host's Cranelift emitter on 2026-12-08. It calls 53 different instruction-builder methods.

- **All 53 thinjit has**, under the same names, since `trunc` and `nearest` were added (2026-12-08). Ten are builder shorthands that emit a constant and the operation, or `bnot` and `band`, as two instructions: `iadd_imm band_imm bor_imm bxor_imm icmp_imm imul_imm ishl_imm sshr_imm ushr_imm band_not` (added 2026-12-08). Tier 1 is to fold such constants into the instruction.

Beyond single instructions:

| Feature | The host's use | Status |
|---|---|---|
| `try_call` / `try_call_indirect`, exception tables | Exceptions | **Done** (2026-12-08). |
| `br_table` | `Switch`: entering compiled code at an instruction | **Done**. `Switch` with sparse keys becomes a dense table with a default, or a small builder helper. |
| `get_frame_pointer`, `get_stack_pointer` | Unwinding, stack-depth check | **Done**. |
| `atomic_load`, `atomic_store` (and rmw, cas, fence) | The heap's "collection wanted" flag | **Done**. |
| Tail calls, `CallConv::Tail` | Calls between compiled functions (today) | Tail calls **not needed**: calls use `call`/`ret` (decided 2026-12-08). `CallConv::Internal` is **done** (2026-12-11) for JIT-to-JIT calls without callee-saved register saves. |
| Variables (`declare_var`, `def_var`, `use_var`) | Values the emitter keeps across its blocks (one per bytecode instruction): the register-file and module-slot pointers, reloaded after each call of the VM; unboxed doubles, one variable per bytecode register; and the length and items of a list or tuple, merged after a two-way branch | **Done** as stack slots, same names and meaning (see "Variables"). `seal_block` and `seal_all_blocks` are not needed and do not exist; the port drops those calls. |
| `set_cold_block` (29 uses) | Moving rarely run code out of the way | **Done** (2026-12-14; AArch64 2026-12-17): the code of cold blocks goes last, with `finalize`, the values placed as before; see "Cold blocks" under "Closing the run-time gap". |
| Machine-code listing | Listings of compiled code | **Done** (2026-12-08). `FunctionBuilder::set_srcloc` as in Cranelift; `CompiledFunction` gives the code, `srclocs()` (byte spans by source location), `relocs()` (call sites), `data_ranges()` (jump tables) and `landing_pads()`. See "Compiling apart from installing". |
| More than 6 integer / 8 float arguments; several return values | Not yet known | Fails with a clear error if the port needs it. |
| `Send` modules | Threads | **Done** (2026-12-08). `Module` is `Send + Sync`; `Compiler` and `CompiledFunction` are `Send`, so compiling can run on a background thread. See "Threads". |
| `f32`, `i128`, SIMD | Not used by the host | Not planned. |
| AArch64 | The host on ARM machines | **Done** (2026-12-12). ARMv8.0-A, AAPCS64 and the internal convention. See "AArch64 (2026-12-12)" and "AArch64 brought up to x86-64 (2026-12-17)". Missing: entries besides the first (`create_entry_block`). |

### Rounding (2026-12-08)

All four take an `f64` and give an `f64`. Each keeps infinities, NaNs and the sign of zero, and leaves values of 2^52 or more in magnitude alone, since those have no fractional part.

| Instruction | Rounds | Examples |
|---|---|---|
| `trunc` | toward zero | 2.7 → 2, -2.7 → -2, -0.5 → -0 |
| `nearest` | to the nearest integer, halves to the even one (IEEE 754's default, and banker's rounding) | 2.5 → 2, 3.5 → 4, -2.5 → -2, 0.5 → 0 |
| `floor` | down | -2.5 → -3 |
| `ceil` | up | 2.1 → 3, -0.5 → -0 |

Python's `round(x)` rounds halves to even, so it is `nearest`; `int(x)` truncates, so it is `trunc` followed by a conversion; `math.floor` and `math.ceil` are the other two.

Each is one SSE4.1 instruction, `roundsd`, with the rounding mode as an immediate. SSE4.1 has been in every x86-64 processor since about 2008 and 2011 (Intel and AMD). On a processor without it, compiling a rounding instruction fails with `Error::Unsupported`. A fallback without SSE4.1 is a few instructions, if one is ever needed: add and subtract 2^52, with the sign copied back.

### Variables (decided 2026-12-08: option 1 implemented)

Cranelift's `cranelift_frontend` lets the front end declare a variable, assign it anywhere (`def_var`) and read it anywhere (`use_var`). The builder then works out which definition reaches each use, inserting block parameters where control flow merges. That is SSA construction (Braun et al., 2013), and it needs blocks to be "sealed" once all their predecessors are known.

The host's emitter declares variables in 5 places:

- **`regs` and `globals`:** where the VM's register file and the module slots are. They are loaded from the `Ctx` at entry and again after every call into the VM, since the register file may move. They are read by almost every instruction.
- **`raws`:** one `f64` variable per bytecode register (`func.nregs` of them). Each holds the register's float unboxed while the next instructions can use it raw, so that chains of float arithmetic skip boxing.
- **`len` and `items`:** two variables local to indexing a list or a tuple. Each branch sets them and the join point reads them. That is an ordinary two-way merge, which `index` block parameters express directly.

There are three ways to support this:

1. **Variables as stack slots** (chosen, implemented 2026-12-08; since 2026-12-09 the three most used live in registers, see "Closing the run-time gap"). `declare_var` makes an 8-byte frame slot, `def_var` stores to it and `use_var` loads from it, behind the same names as Cranelift. That is about 40 lines and costs no compile time. In tier 0 it gives the same code that SSA construction would: tier 0 keeps every value in a frame slot anyway, and block parameters are copies between slots. The slots are zeroed in the prologue, as Cranelift gives zero for a variable read before it is defined.
2. **Real SSA construction behind the same API**, needed only once tier 1 wants these values in machine registers across blocks. The port does not change, since the names and meaning are the same. Its costs are compile time (a lookup through predecessors at each use, a few hundred lines) and the sealing protocol, which the host's emitter already follows (`seal_all_blocks`).
3. **Changing the port.** `len` and `items` become block parameters, which is easy. `regs` and `globals` could be reloaded from the `Ctx` at each use: one load, the same cost as reading a variable's slot in tier 0. The raw doubles have no simple replacement, since that optimisation depends on carrying values across blocks.

## Plugging into the host

The plan (2026-12-08): a thinjit backend next to the host's Cranelift one, taking the place of its hand-written baseline tier.

1. The host's JIT crate depends on `thinjit`.
2. Port the Cranelift emitter to thinjit's builder. Everything the emitter needs from the table above comes first.
3. Run the host's whole test suite with the new backend forced on. Then compare compile time, and run time against Cranelift and the baseline tier it replaces.

**Decided 2026-12-08:** thinjit replaces the baseline tier as soon as it runs the host's test suite. The host then has two backends, thinjit and Cranelift.

**Done 2026-12-08: steps 1–3.** The emitter is compiled twice: against Cranelift's builder, and against thinjit's, which a thin wrapper gives Cranelift's names. Two spots reached into Cranelift's data structures (the exception table of `try_call_indirect`, reading an `iconst` back) and now go through a small trait. Every one of the host's 653 test programs passes on thinjit, compiled at once and once hot. Its tests found one problem: frames were too big for its 50,000-deep recursion tests, so slots are now shared (tier 0, step 4); those tests still need more than a 16 MB stack.

Measured the same day (release, median of 3, all 64 of the host's benchmarks, each giving the interpreter's output everywhere):

| | Geometric-mean speed-up over the interpreter | Total |
|---|---:|---:|
| Interpreter | 1.00× | 11.3 s |
| Baseline tier | 1.17× | 10.9 s |
| thinjit | 1.49× | 7.9 s |
| Cranelift | 2.38× | 5.2 s |

thinjit beat the baseline on 51 of 64 benchmarks. It was 1.60× slower than Cranelift (geometric mean), up to 5.3× on recursion through calls (`ackermann`, `fib`, `tak`) and level on string and container work. On the host's 340 eval cases with every function compiled at once, where compile time dominates: Cranelift 25.7 s, thinjit 6.4 s, the baseline 2.4 s, the interpreter 2.3 s. Since then thinjit has become the host's default backend, and register allocation brought it to 1.25× slower than Cranelift.
