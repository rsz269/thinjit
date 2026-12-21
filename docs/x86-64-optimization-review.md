# x86-64 code generation and compilation speed

Review and proposals, 2026-12-15. x86-64 on an Intel Core i7-13620H. thinjit `f5a8936`, host `ac384b6`.

**Use the [26 standalone workloads](host-benchmarks.md) as the primary benchmark.** Compare generated-code cycles first. Measure compilation separately and keep it within **2× the baseline**. Start with the short sequences the host executes at loop back edges, calls and generator resumes. Retain the artificial floating-point loop with its 5.5× slowdown as a regression test.

Use the geometric mean of candidate ÷ baseline cycles, one vote per case. Lower is better. Check whole programs separately, including startup and compilation. Report the sum of cycles and individual regressions on the same successful programs. Check the compilation limit on the host's IR and the random workloads too.

The host baseline and assembly examples below predate experiment 1. [Design](design.md) describes the implementation. [Benchmarks](benchmarks.md) gives the earlier comparison across machines.

## Host baseline

The host has **65 benchmark files**. **64 ran unchanged**. The checker rejected `context_managers` at line 35 because it could not prove what the decorated function might store in `log: list[int]`. For a separate diagnostic, removing only the module-level annotation (`log = []`) in a temporary copy gave the original program's CPython output, `1799986 200000 0`. That variant took 184.1 million cycles, with 204 of 719 samples in JIT code. Exclude it from every aggregate below. Do not silently substitute it in future comparisons.

### Where a backend change can help

Across programs, the mean share of user-cycle samples in generated code was **39.4%** and the median was **31.2%**. The spread matters more than the mean. The following groups use unrounded fractions. Mapped bytes include every compiled version recorded by the host in the profiling run.

| Fraction in generated code | Cases | Mean fraction | Mapped bytes | Whole-program cycles, millions | Backend compile time, ms |
|---|---:|---:|---:|---:|---:|
| Under 25% | 28 | 9.9% | 969,817 | 7,893.1 | 21.87 |
| 25% to under 50% | 10 | 34.2% | 124,020 | 1,043.5 | 3.25 |
| 50% to under 75% | 14 | 64.3% | 177,939 | 918.2 | 4.91 |
| 75% or more | 12 | 83.6% | 71,711 | 1,306.2 | 2.20 |
| All | 64 | 39.4% | 1,343,487 | 11,161.0 | 32.23 |

A simple sensitivity calculation illustrates the scale. With fraction `f` in generated code, reducing only that portion by 10% gives a whole-program ratio of `1 − 0.1f`. The geometric mean over the 64 measured fractions is 0.960. Reducing that portion by 20% gives 0.919. These are scenarios. They assume unchanged compilation, helpers, memory behavior and call counts. They are neither forecasts nor upper bounds.

The 26 programs with at least half the samples in generated code account for only 249,650 mapped bytes, 18.6% of the total. The 28 below one quarter account for 969,817 bytes, 72.2%. This is why a compiler pass that scales with every emitted byte must earn its cost on the full suite. Measure compilation on `datetime_math`, `regex` and `operator_methods` even when tuning a loop in a much smaller function.

### What the executed listings show

The percentages below use **all samples for that program** as the denominator. A bytecode region includes the checks, moves and branches attributed to it by the host. Sampling can land on a neighboring instruction. Treat these as leads for experiments.

| Programs | Evidence from the profile | First experiment |
|---|---|---|
| `ackermann`, `fib`, `tak` | Entry, direct function call and return regions together received about 77%, 71% and 70% respectively | Measure argument copies, pinned-context restores and result moves separately from frame bookkeeping |
| `generators` | 88% in generated code. Two `ForIter` sites in `main` received 21% and 11%. `generator_pipeline` had only 33% in generated code | Keep the generator pointer available across checks, shorten the resume path |
| `gcd`, `primes` | Remainder regions received 52% and 48% | Keep the divisor in place, coalesce the remainder, specialize the zero-only case |
| `collatz`, `lcg` | 82% and 79% in generated code. The loop jump region in `lcg` received 21% | Fold byte polls and inspect the loop branch layout |
| `newton_sqrt`, `leibniz` | A comparison in `sqrt` received 34%. The running sum in `leibniz` received 40% | Inspect conversions and transfers between slots and XMM registers |
| `typed_particles`, `mandelbrot` | About 21% and 11% landed on instructions referring to negative frame offsets | Trace each hot frame location to its source. The count includes legitimate frame traffic |
| `matrix`, `sieve`, `binary_tree` | The matrix accumulation received 26%, a sieve item store 24%, two tree key reads about 17% together | Check indexed addressing, repeated guards and memory operands |
| `regex`, `csv_parse`, `word_count` | About 10%, 9% and 5% in generated code | Profile runtime helpers and compilation before changing the allocator for these cases |

In `typed_particles`, the multiply at bytecode 21 in `step` loads `dt` from the VM register file, stores the tagged word to `[rbp-0x30]`, then reloads it twice while reconstructing the double. This is integer register pressure during conversion. More XMM registers alone cannot remove those loads.

### Measurement procedure and limits

- Built an isolated archive of the host revision above with `cargo build --release --locked --offline`, its release profile and the local thinjit path dependency. The host working tree was changing during review. A preliminary build from it is excluded. No host files were edited in place.
- Ran the ordinary `--jit` policy with the host hash seed fixed at zero, a warmed cache and CPU 2 on the i7-13620H. This pins all workers of `threads_cpu` and `pool_map` to one P-core. These figures measure work on that core, not parallel throughput. All 64 outputs matched CPython 3.14.4 on the original files.
- Measured the whole process with `perf stat -e cycles:u,instructions:u,branches:u,branch-misses:u`. Keep the lowest-cycle run of three and its associated counters. The primary runs exclude listing generation and timing instrumentation. Startup, VM execution and compilation are included.
- In one separate run per case, used `perf record -e cycles:u -F 12000` and the host's `--perf-map`. Matched sampled instruction pointers to each installed address range and then to offsets in its listing. Counted 11,546 mapped samples out of 46,487 total, including 806 zero addresses in the denominator. The pooled share of 24.8% weights long runs more heavily than the equal-case mean. Host entry stubs outside the map, unknown addresses and runtime functions count outside. Listing creation adds work, especially for large modules. The profiles were collected while a separate build ran on other cores. Short runs such as `xorshift` had few samples. Repeat profiles before drawing conclusions about small differences.
- In a separate release build of the same archive, timed each call to the host's `thin.rs` function `define` with `Instant`. Start before `Module::define_function`. Stop after cloning the compiled result, finalizing, looking up the address and recording landing pads. Log elapsed nanoseconds and `func.num_insts()` after the timer stops. Include entry wrappers and recompilations. Exclude host IR construction and listing formatting. Sum within each process and take the median of three process totals per case. This is a different boundary from batched `compare`.

### Compilation budget on real host IR

The 64 programs made 273 definitions totaling 291,119 IR instructions. The sum of per-program median backend times was **32.23 ms**, or 110.7 ns per IR instruction in aggregate. The comparable 2× ceiling is **64.46 ms** for the same work. Use the ratio to a fresh baseline on the same machine. Check both elapsed time and IR counts if the emitter changes. Repeated definitions can erase savings per instruction.

Three programs account for 29.7% of compilation time. `datetime_math` took 4.62 ms, `regex` 2.54 ms and `operator_methods` 2.42 ms. The 28 cases with less than 25% of samples in generated code account for 67.8% of compilation time. Avoid running expensive global analyses unconditionally. Keep the remaining budget for changes with a demonstrated benefit.

## What to try first

The [standalone suite](host-benchmarks.md) implements focused versions of these experiments. For example, run `cargo run --release -p thinjit-bench -- poll mixed resume recursive` without building the host. Confirm improvements on the full programs below.

### 1. Fold the host's loop and guard checks

The host's `Emitter::poll` at a loop back edge loads a pointer from the context, reads a byte, and branches to a cold block if collection was requested. In `collatz` and `gcd` the loop ends like this, with symbolic targets.

```asm
mov     r10, [rbx+0xc0]
movzx   r10d, byte ptr [r10]
test    r10, r10
jne     collect
jmp     head
```

The new backend replaces the middle two instructions with `cmp byte ptr [r10], 0` for a single-use unsigned byte load immediately tested by a branch. The pointer load stays. The byte read keeps its width, source location and ordering.

**Experiment 1 (2026-12-15).** Together with passing flags through an empty edge, shortening register mask tests and removing redundant jumps, this reduced execution cycles by 1.0% across the standalone suite. Compilation cycles rose 1.1%. Whole-program cycles were flat. The standalone `collatz` saved 11.2% of cycles, while the host version took about 4% more despite retiring 17% fewer instructions. Follow-up measurements (`docs/design.md` up to commit `e70b56e`, "Regression checks") reproduced the slowdowns on two cores. In one executable with switchable folds, the losses in `set_membership` and `star_args` disappeared within repeat variation. The `collatz` result changed sign when the JIT entry moved by 16 bytes. Its high branch-miss counts tracked the location of the parity branch modulo 32. Include a placement check before extending these folds. The measurements and limitations are in the same version of `docs/design.md`.

### 2. Reduce the cost of entering, calling and resuming compiled code

Start with register moves and unnecessary stores around existing calls. Test the recursive cases together and include `generators`. Its hot `ForIter` sites inspect the iterator type, check whether a generator is running, find its compiled entry and prepare a frame. In the first such site in `main`, the listing stores the untagged object pointer to the frame, then reloads it before the state byte and function index reads. Check the allocator's live ranges on the fast path. Try keeping that pointer in a register or recomputing the displacement. Preserve the slow path and generator state checks.

Treat `generator_pipeline` as a separate control. Its name alone does not establish that the same code dominates. For `fib`, `ackermann` and `tak`, separate register shuffles from frame checks and host bookkeeping. Only change the host's internal calling convention after measuring what remains. A benchmark with many calls into a library can spend very little time inside compiled code.

**Experiment 2 (2026-12-15, Phase B).** Together with direct divisors, remainder zero-tests, ALU zero-compare flags and explicit load folding (excluding `cmp [mem], imm`, which broke macro-fusion and regressed `recursive` by +7.0% and `fields` by +9.1%), skipping dead pinned-parameter reloads after internal calls and keeping call/return values in `rax` reduced standalone execution cycles to 0.995× and retired instructions to 0.984× across all 26 cases (`indexed` 0.920×, `particles` 0.974×, `resume` 0.991×, `recursive` 0.922× instructions). Compilation took 1.011× cycles on `thinjit-bench` and 93.4 / 95.9 / 94.4 ns/inst on `compare` (within the 115 ns/inst Phase B target). See [measurements](design.md#x86-64-calls-divisions-and-explicit-load-folding-2026-12-15). Whole-program host checks with placement sweeps remain to be run.

**Experiment 3 (2026-12-15, Phase C).** Parallel edge-copy resolution in registers, bounded selective call liveness for `F64` values (128-instruction budget per value) and private stack-slot load forwarding reduced standalone execution cycles to 0.916× and retired instructions to 0.952× across all 26 cases (`float-middle` 0.186× cycles, matching `float-exit`; `rotate` 0.543× cycles; `gcd` 0.745× instructions; `float-slots` 0.858× instructions; `float-rejoin` 0.867× instructions). Compilation took 1.031× cycles (1.007× instructions) on `thinjit-bench` and 97.5 / 103.6 / 98.6 ns/inst on `compare` (within the 140 ns/inst Phase C target). See [measurements](design.md#x86-64-parallel-moves-selective-call-liveness-and-stack-forwarding-2026-12-15).

**Experiment 4 (2026-12-15, Phase D).** Loop- and use-weighted spill eviction in `place_values` and zero-overhead short backward branches in `Asm` reduced standalone execution cycles to 0.993× across all 26 cases (`pressure` 0.847×, `mixed` 0.950× cycles and 0.910× instructions, total code size 18,169 → 17,942 bytes). Full forward branch compaction was rejected after costing +4.2% compile cycles and +1.3% execution cycles. Compilation took 1.009× cycles on `thinjit-bench` (`large` 0.991×) and 99.0 / 104.4 / 98.5 ns/inst on `compare` (within the 160 ns/inst Phase D target). Across the 64 host programs (Phases A–D combined vs `f5a8936`), whole-program cycles fell to 0.9922× geometric mean (0.9819× on the 26 JIT-heavy cases; 0.9750× and 0.9477× retired instructions), host backend compile time rose only 1.061× (32.63 → 34.61 ms), and generated code shrank by 2.36% (1,351,887 → 1,320,016 bytes). See [measurements](design.md#x86-64-spill-weights-and-short-backward-branches-2026-12-15).

### 3. Shorten the path from integer remainder to a branch

The host's `Emitter::floor_div` adjusts a signed machine remainder to have the divisor's sign. In `primes`, `n % d == 0` pays for a sign check, adjustment path and merge before a second comparison. Zero is invariant under that adjustment. If the remainder has no other observable use, the host could branch on the raw remainder. Preserve the guards for the divisor, type, overflow and any interpreter exit that needs the value. Check negative divisors, negative dividends, exact division and guard failures.

The target after guards for a legal 64-bit division is roughly the following.

```asm
mov     rax, dividend
cqo
idiv    divisor
test    rdx, rdx
jne     next_candidate
```

In thinjit, [`divide`](../crates/thinjit/src/x64/mod.rs#L3059) currently copies a variable divisor to `rcx`. Use the existing register directly if the width is correct and preparing `rax:rdx` cannot overwrite it. Let a sole zero-test consumer use `rdx` while it is still valid. Keep the existing paired quotient and remainder optimization.

In `gcd`, the remainder becomes the next divisor. Its value matters. Optimize the moves around division and the common edge of the sign correction. Omit correction only with proof, for example known nonnegative inputs and a positive divisor. The host already specializes powers of two. Use `collatz` to check for regressions in that path.

### 4. Diagnose floating-point traffic before changing global liveness

Use `newton_sqrt`, `mandelbrot`, `leibniz`, `matrix` and `typed_particles`. Classify frame accesses by origin in the executed version. Distinguish private IR slots, allocator spills, variable saves and the host's materialization of tagged words. Count how many hot spills would disappear if an interval could ignore a disjoint call. Try forwarding eligible private slots first. If a spill recurs around a loop back edge, test selective call liveness and coalescing there.

The host already caches known register-file values, defers some writes, carries raw floats and flushes pending values when control returns to the VM. It can recompile after a failed check. A host-level change to the lifetime of a raw value must preserve every entry, resume and deoptimization path. The backend cannot infer those rules from arbitrary loads and stores.

### 5. Limit work on cold code and look beyond the backend

When few samples land in compiled code, inspect the host's helpers, allocation, interpreter and libraries before investing in more instruction selection. A low share cannot identify which one dominates. Use a symbolized host profile. Check whether a change to the emitter could avoid a costly helper call, which would also save time outside generated code.

Apply expensive allocation analysis only to functions with candidates. Gate it by loop structure, call crossings and actual spill decisions. Avoid specializing the compiler to benchmark names. Measure branch relaxation independently because its largest byte savings may lie in seldom-executed code.

## Secondary baseline on random IR

One release run of [compare](../crates/thinjit-ref/src/bin/compare.rs), best of five for each figure. This run was unpinned. Compile time covers finished IR through callable code, including finalization, with thinjit's verifier off. Cranelift 0.138.1 used `speed` and its default allocator, including translation. Size is bytes per input IR instruction.

| Workload | Functions | IR instructions | thinjit ms | thinjit ns/inst | 2× limit ns/inst | Cranelift ms | Size thinjit / Cranelift |
|---|---:|---:|---:|---:|---:|---:|---:|
| Small | 2,000 | 275,053 | 24.61 | 89.5 | 179.0 | 417.91 | 5.8 / 4.8 |
| Medium | 200 | 205,192 | 18.85 | 91.9 | 183.8 | 258.17 | 4.7 / 3.5 |
| Large | 10 | 149,636 | 13.33 | 89.1 | 178.2 | 109.20 | 4.7 / 2.1 |

| Workload | thinjit run time | Cranelift run time | thinjit ÷ Cranelift |
|---|---:|---:|---:|
| Small | 4.321 ms | 4.421 ms | 0.98 |
| Medium | 1.523 ms | 1.825 ms | 0.83 |
| Large | 0.272 ms | 0.344 ms | 0.79 |

Here a run-time ratio below one favors thinjit. At the compilation limit Cranelift would still take about 8.5, 6.9 and 4.1 times as long to compile. Use the ratio to a fresh baseline on the same machine for acceptance. The absolute numbers above are reference points.

Large random functions illustrate why code size alone is a poor target. Cranelift emits less than half the bytes, yet thinjit's code runs faster here. The random workload calls many unrelated functions. The host repeatedly runs particular loops and call sequences. Give the host's measured cycles the most weight.

## Where the backend makes its decisions

The main implementation is in [x64/mod.rs](../crates/thinjit/src/x64/mod.rs). The names below refer to the reviewed revision.

| Stage | What it decides | What a later stage cannot easily undo |
|---|---|---|
| `analyze`, `drop_unused`, `fold_addrs`, `forward_loads` | Count uses, find constants, calls, clobbers and loops, discard dead values and stores, fold addresses, forward private stack-slot loads across blocks | Values left in slots with ≥4 uses go to `choose_var_regs` |
| `choose_var_regs`, `alias_variables`, `compute_into_vars` | Reserve up to three GPRs and three XMM registers for eligible stack variables, reuse those registers for loads and producers | The general allocator loses these registers for the function |
| `place_values`, `live_across_calls`, `spill_weight` | Widen intervals over loops, check bounded forward call liveness for `F64`, scan by start, reuse dying operands, honor call hints, evict by loop/use weight then furthest end | Most values have one location for the whole interval |
| `layout_frame`, `var_liveness` | Lay out slots, scratch space and saved registers, determine which promoted variables need saving at calls | A frame can include scratch space that no edge uses |
| `compile`, `inst`, `fold_load`, `binary`, `divide`, `moves` | Emit directly with live flags (`flags`, `zero_flags`), `rax` tracking, explicit load folding, byte-poll/mask folds, direct divisors, dead pinned-reload skipping, and register-based parallel edge copies | Local decisions miss opportunities across multi-predecessor joins |
| [Assembler](../crates/thinjit/src/x64/asm.rs) and [module](../crates/thinjit/src/module.rs) | Emit 2-byte `rel8` backward branches, bind labels, patch displacements, install relocations and publish executable code | Forward branches stay long to avoid compaction cost |

Allocation uses IR layout positions. Emission uses `code_order`, which can put cold blocks last. Preserve this distinction. Earlier experiments found that moving cold blocks in the allocation order could create apparent loops around hot code and increase executed instructions by up to 35%. See the 2026-12-14 cold-block results in [design](design.md).

## Static checks on the host's installed code

The earlier survey of all functions printed by the host's dump mode counted 611 functions and 2,614,147 bytes. It used an existing executable of uncertain revision. Replace that estimate for prioritization with the fixed revision's **197 mapped versions and 1,343,487 bytes**. This includes cold paths in installed functions. Differences between the surveys include both compilation policy and build revision.

| Pattern | All 64 | 26 with ≥50% of samples in generated code |
|---|---:|---:|
| Collection poll annotations | 223 | 67 |
| Zero-extended byte load followed by a register test, common register spelling | 451 | 103 |
| Direct branches with numeric targets | 44,221 | 7,265 |
| Long branches apparently in short range | 16,695 | 2,643 |
| Conditional jump immediately followed by `jmp` | 3,146 | 517 |
| Register load followed by integer consumer | 8,900 | 1,458 |
| Wide immediate `test` with small mask | 2,223 | 462 |
| `cmp` with zero | 1,730 | 435 |
| `setcc` followed by `test` of the same byte | 406 | 38 |
| Adjacent frame store and reload at the same address | 42 | 12 |

The scan found poll annotations in 60 programs and byte-load/test pairs in 61. The two sets of instructions can overlap. A cold site counts as much as a loop body. The byte-load heuristic matches `movzx rNd, byte ptr […]` followed by `test rN, rN`. It can miss other register spellings. None of these counts establishes legality or dynamic savings.

To repeat the survey, split listings at function headers and take the size from each header. Parse consecutive instruction offsets, mnemonics and operands without comments. For the load, boolean and frame pairs, skip pairs whose second instruction is a direct branch target. Count a `mov` from memory followed by `cmp`, `add`, `sub`, `and`, `or`, `xor` or `test` naming its destination. For branches, take the difference between adjacent offsets as the current length. For a five- or six-byte jump at offset `p` to `t`, test whether `t - (p + 2)` fits a signed byte. This estimate holds the target fixed. Recompute distances after compaction in an implementation.

## Backend implementation notes

These sections group the techniques by mechanism. Follow the host experiments above for priority.

### Keep hot values in registers across cold paths

On System V, a call can overwrite every XMM register. In `place_values`, an F64 interval containing a call goes to the stack. Integer values crossing a call have fewer choices too. An interval can cover a call even if no path from that call reaches a use of the value. A second case is a real use after a rare call that rejoins the loop. The two cases need different solutions.

#### Reproduction

Build a function `(i64 n, f64 delta) -> f64` with the following blocks. Mark `cold` cold in both versions. The helper is an external function with no arguments or results. The loop starts at zero and the accumulator starts at `delta`.

```text
entry:
    jump head(0, delta)
head(i, acc):
    brif i <s 0, cold, body
body:
    next_acc = fadd acc, delta
    next_i = iadd i, 1
    brif next_i <s n, head(next_i, next_acc), end
end:
    return next_acc
cold:
    call helper()
    return delta
```

Change only the order in which the builder visits the blocks. With `n = 10,000,000` and `delta = 1.0`, check that every call returns `10,000,001.0`. Time the compiled calls on CPU 0, excluding compilation. Each series rotated the starting variant over 15 rounds. Two additional variants inserted an empty block between the comparison and its branch. The table compares the two without that extra block.

| Builder order | Median 1 | Median 2 | Median 3 |
|---|---:|---:|---:|
| entry, head, body, end, cold | 5.313 ms | 5.294 ms | 5.297 ms |
| entry, head, cold, body, end | 29.239 ms | 29.189 ms | 29.193 ms |

The second layout puts the helper inside the accumulator's interval. Its loop contains the following instructions, with unrelated instructions omitted.

```asm
movsd   xmm8, [rbp-16]
addsd   xmm8, [rbp-8]
; increment and compare
movq    rax, xmm8
mov     [rbp-16], rax
jmp     head
```

The next iteration depends on the store through memory. The first layout keeps the accumulator in XMM registers. Both versions read `delta` from the frame. Unlike the accumulator, `delta` really is used after the call. The 5.5× difference is specific to this loop and includes other allocation differences.

#### Implementation

1. Track the last read separately from the end of the allocation interval, following `use_hi` in [AArch64](../crates/thinjit/src/aarch64/mod.rs). An incoming edge writes a block parameter. That write can extend interference without requiring the old contents to survive a call. Keep loop-carried reads and non-dominance layouts conservative.
2. For values that would spill because of a call, determine whether the value is live through that call. Walk predecessors from uses to the definition, respecting edge arguments and block parameters. A call in a disjoint exit should impose no preservation cost. A last-read index alone cannot exclude every such call.
3. For genuine live-through values on rare paths, reserve a spill slot, store before the clobber and reload on the continuation that needs it. Compare that cost with keeping the value in memory for hot calls. Use existing variable liveness and `sync_vars` as a model.
4. Handle `try_call` separately. The unwinder can destroy registers. Keep landing-pad inputs recoverable from the frame and distinguish normal results from exceptional inputs. Start with the existing conservative placement for exceptional edges.

The 2026-12-09 exact-liveness experiment cost 15–25% of host compilation time and ran about as fast as dominance-order widening. Revisit it selectively where it changes an actual spill decision. Bound the work on large functions and fall back to current placement. Test both layouts above, a rejoining helper that overwrites all permitted registers, internal calls, multiple entries and an actual unwind.

### Forward stack stores and promote suitable slots

The host's `newton_sqrt` listing contains this sequence.

```asm
divsd   xmm8, xmm9
movsd   [rbp-0x70], xmm8
movsd   xmm8, [rbp-0x70]
movaps  xmm14, xmm15
addsd   xmm14, xmm8
```

First identify whether a frame access comes from an IR stack slot or an allocator spill. Forwarding at the IR level only addresses the former. For a private, whole-width, consistently typed slot, remember the most recent store in a block. Propagate that fact along single-predecessor chains. Replace matching loads with the stored value and give the copy a register hint. Remove stores once every observable read is accounted for. A later store can also kill an earlier unread store.

Start with [AArch64's `forward_loads`](../crates/thinjit/src/aarch64/mod.rs#L1189), which leaves frequently used slots to variable promotion. Reject addressed slots, partial accesses and incompatible types. Preserve zero initialization, entry-specific definitions and reads on exceptional paths. At joins, discard a fact unless all incoming paths agree. Measure extra spills from longer live ranges.

If many hot slots remain, try SSA promotion with block parameters at joins. Compare against keeping dedicated registers for frequently used pointers. Promotion is most promising for variables used in disjoint regions of large functions.

### Coalesce loop arguments and resolve parallel copies

[x86-64 edge moves](../crates/thinjit/src/x64/mod.rs#L3321) can stage the entire live argument list through frame scratch when arguments overlap parameters. Even the fast version of the loop above copies `xmm8` to `xmm9` before the add and copies it back on the back edge.

Give loop parameters a preference for their incoming registers. Allow a replacement value to take the old parameter's register when the old value is dead on all relevant paths. Keep the preference optional if satisfying it would spill another hot value.

Resolve remaining copies by physical location. Drop identities and unused destinations. Emit a copy when its destination is no longer needed as a source. Break cycles with a free scratch register of the right class. For example, a swap can use three moves.

```asm
mov     rax, r10
mov     r10, r11
mov     r11, rax
```

Retain a scratch slot when scratch registers are unavailable. Account for memory-to-memory moves, repeated sources, mixed integer and float edges, and `rax` state. Test rotations of three or more locations, self-loops and edges with one dead parameter. Once the resolver works, size frame scratch by actual need.

### Carry flags through trivial blocks and simplify branches

In `fib`, the comparison and its consumer occupy different IR blocks. Dead constants and a dead select disappear. An edge emits no instructions. The boolean still takes a round trip through a byte register.

```asm
cmp     r10, 4
setl    r11b
test    r11b, r11b
je      other
```

With a single consumer and intact flags, emit `cmp r10, 4` followed by `jge other`. Extend `unread` and `next_code` across a bounded chain of single-predecessor fall-through blocks. Require that every emitted instruction between producer and consumer preserves the relevant flags. Stop at entries, joins, calls and ambiguous edges. If other users need the byte, keep its definition even if the branch can reuse the flags.

Thread jumps through empty blocks, with a cycle check. For `brif`, decide whether an edge needs physical moves after allocation. A nonempty argument list may require no instructions. Invert the branch to let the hot successor fall through where possible. See `thread_jumps` and `no_moves` in the AArch64 backend. Keep layout positions unchanged. Test a second predecessor, a flag-clobbering copy sequence, signed overflow and unordered floating-point comparisons.

### Shorten branches and measure alignment separately

[The assembler](../crates/thinjit/src/x64/asm.rs#L867) emits six-byte conditional branches and five-byte jumps. Both have two-byte forms. The survey estimated **60,389 removable bytes, about 4.5% of mapped code**. Only 40 candidates went backwards. In the 26 cases with at least half the samples in generated code, the estimate falls to 9,545 bytes across all their versions.

Record eligible branches in the fixups. Start with one conservative pass over long encodings. Compute an old-to-new offset map, compact once and patch displacements against final positions. Account for alignment padding, especially around jump tables. Recheck signed-byte reach after any padding change. Consider a second pass only if it finds enough additional candidates to pay for itself.

Update labels, source spans, relocation sites, entry offsets, landing-pad return addresses and targets, jump-table bases and entries, and data ranges. Keep near-call relocations separate from local branches. Test displacements −129, −128, 127 and 128 from the end of the short form in both directions. Check disassembly and metadata as well as execution.

Try aligning selected hot headers to 16 or 32 bytes with bounded padding as a separate experiment. In the 2026-12-12 host measurements, `fib` ran 10% slower after removing 2% of its instructions. Restoring the old positions with padding recovered the time. Compare several placements before attributing a cycle change to instruction count.

### Fold explicit loads into x86 memory operands

The backend already folds address arithmetic and reads spilled operands directly from memory. An explicit load in the IR can still consume an extra register. This pair occurs in `fib`.

```asm
mov     rsi, [rbx+0x98]
cmp     r11, rsi
```

Emit `cmp r11, [rbx+0x98]` when legal. Start with adjacent single-use loads and comparisons. Then try integer arithmetic, bit tests and scalar floating-point operations such as `mulsd xmm8, [r15+24]`.

Select candidates before allocation. Transfer the use of the address operands to the consumer so their registers stay available. Require an exact width match and a legal operand order. Reject a second memory operand or a change to extension semantics. Preserve fault order and source attribution. Do not sink loads across potentially aliasing stores, calls, trapping instructions or control flow without proof. Test address-register reuse, narrow loads, two memory sources and intervening writes.

### Weight spills by loop use and recomputation cost

The current allocator considers interval ends when evicting values. A long-lived accumulator may lose to a temporary on a cold path. Try a small integer weight from the number of reads, bounded loop depth, cold markings and the cost of recreating the value. Prefer keeping values that feed the next loop iteration. Use the existing end-position rule to break ties.

First apply weights only when there is no free register. Collect them during the existing use scan. Compare spills inside hot loops, extra callee saves and compilation cost. Avoid repeated control-flow walks per eviction.

Try recreating stack addresses, large constants, base-plus-displacement expressions and floating-point zero at uses. Require available operands, no side effects and no change to live flags. A cheap `lea` can avoid a store and reload. Repeated large immediates can increase code size. Count both.

### Reduce internal call overhead

The recursive `fib` listing includes the following sequence.

```asm
mov     [rbp-0x28], r15
mov     rdi, rbx
mov     esi, 0x40000000
mov     rdx, r12
call    r10
mov     rbx, [rbp-0x60]
mov     r15, [rbp-0x28]
mov     r11, rax
```

First try changes within the current convention. Extend argument hints to values whose last read is the call. Resolve arguments in parallel so assigning one cannot overwrite another or the indirect target. Keep a result in `rax` until a clobber or a second use requires a move. Avoid copying incoming parameters whose ABI locations are safe. Reuse an indirect target only if its source cannot have changed. Module function cells support redefinition.

A separate proposal for the host is to preserve the pinned context in `rbx` across compatible direct internal calls. A specialized entry could accept the context there and omit both argument setup and reload. Verify the invariant across all callees, helpers, alternate entries and unwind paths. Keep existing conventions for incompatible callers. Measure `fib`, `ackermann` and `tak` against nonrecursive calls. Earlier host experiments passing extra values in registers through alternate entries failed to pay because the callee read the register file anyway.

### Try bounded local value numbering

Start with integer identities such as `x + 0`, `x * 1`, `x ^ x` and `x & x`. Combine additions by constants under wrapping semantics. Keep checked arithmetic separate when its overflow result is observable. Preserve integer widths, explicit traps, NaNs and signed zero.

Use a small reusable table keyed by opcode, type, operands and immediates for repeated pure computations. Clear it at joins initially. Extend it to single-predecessor chains only after measuring the local version. Reusing an earlier address like `base + 40` can extend a live interval and defeat an addressing-mode fold. Prefer the fold when each use can encode the displacement.

Treat private stack slots separately. Defer general load reuse until alias and fault rules can be enforced. Count table hits that survive dead-code elimination, extra spills and compilation time on large functions.

### Measure small instruction choices independently

| Existing sequence | Candidate | Condition |
|---|---|---|
| `test r10, 1` | `test r10b, 1` | Only the zero result matters and the mask fits a byte. This example shrinks from seven to four bytes |
| `cmp reg, 0` | `test reg, reg` | Same width and equivalent flags for every consumer |
| `mov reg, 0` | `xor reg32, reg32` | Flags are dead. Audit the emitter's assumption that constant moves preserve flags |
| Copy then add, or shift then add | `lea` with displacement or scale | Legal scale, correct width and no required arithmetic flags |
| XMM spill via `rax` | Direct `movsd` | Copy the same 64 bits and invalidate cached register state as needed |
| Repeated floating-point constants | RIP-relative constant pool | Count pool bytes, alignment and fixups. Preserve exact bit patterns |
| Copy then two-operand scalar SSE | Three-operand AVX | Optional feature detection, compatible upper-lane semantics and an SSE fallback |

The low-bit test is particularly common in the host's tagged values. Start in `binary` where `and` followed by an equality comparison with zero already becomes `test`. Keep full-width memory reads when narrowing the access could change fault behavior.

## Keeping compilation fast

Profile compilation alone before changing data structures. Separate analysis, allocation, emission, fixups and installation. Use the host's large compilation workload as well as random functions. A change that saves time on small functions can increase cache misses on large ones.

- Reuse buffers on `Codegen` and clear them between functions. Avoid allocating per instruction. Measure grouping hot fields such as use counts, interval endpoints and register assignments, leaving rare metadata separate.
- Skip new analyses when their candidates are absent. Leaf functions need no call-preservation analysis. Functions without stack slots need no forwarding. Single blocks with no back edges need no loop weighting.
- Follow the existing advancing call cursor for other sorted clobber lists where query positions are monotonic. Keep searches for out-of-order queries. Measure before replacing binary searches.
- Bound predecessor walks, jump-chain traversal and expression tables. On budget exhaustion keep the current conservative code. Exercise large irreducible graphs and unreachable blocks.

## Proposed experiment sequence

Run `thinjit-bench` first. Retain the cold-call loop as a focused regression test. The cumulative targets below apply only to random IR in `compare`. Track the host limit independently on every phase.

| Phase | Experiments | Target ns/inst | Status (2026-12-15) |
|---|---|---:|---|
| A | Byte polls, flags across blocks, branch inversion, compact integer instructions | ≤100 | Done (~90 ns/inst) |
| B | Call and resume moves, explicit load folding, integer remainder paths | ≤115 | Done (93–96 ns/inst) |
| C | Stack forwarding, selective call liveness, XMM preservation, parallel edge copies | ≤140 | Done (98–104 ns/inst) |
| D | Spill weights, short backward branches (forward compaction rejected) | ≤160 | Done (99–104 ns/inst) |
| Reserve | Further experiments, including any host convention changes | Stay within 2× each baseline | Open |

Aim to keep the main set around 130–145 ns/inst. Compare the full set with the original baseline after every phase. A succession of small regressions can exhaust the budget. A change to the host convention needs its own baseline and review.

### How to decide what stays

1. Build the baseline and candidate with the same toolchain, CPU flags and verifier setting. Pin both to the same P-core. Alternate runs and retain the individual results. Record the revisions of both backend and host.
2. Run the [standalone comparison](host-benchmarks.md) with `--phase both`. Check individual workloads and the suite geometric means. Run `compare` at least three times per build. Report compile time, bytes per IR instruction and generated-code run time for each size. Repeat the timed host definitions on the 64 programs. Also check the larger evaluation corpus when available. Apply the 2× limit to each size and the host compilation workload. Investigate noisy results near the limit with additional runs.
3. Compare host outputs, cycles, retired instructions, branches and branch misses. Report geometric means and individual regressions. Separate compilation from execution where possible. Include numeric loops, recursion, call-heavy code, high register pressure, cold exits and exception paths. Record rejected programs and avoid changing the comparison set between builds.
4. Test each optimization alone and with it removed from the combined build. Inspect changed hot loops in the actual executed listings. Repeat apparent wins that depend on alignment. Retain changes with reproducible run-time benefits within budget, or compilation savings without a material run-time regression.
5. Add focused Rust-semantics tests in [run.rs](../crates/thinjit/tests/run.rs). Extend the [generator](../crates/thinjit-ref/src/generate.rs) to reach missed patterns and the [reference translation](../crates/thinjit-ref/src/lib.rs) for any new IR operation. Include clobbering callees, landing pads, alternate entries, mixed edge cycles and unusual block orders. Run the release differential test for 20,000 cases before committing code generation changes.

```sh
cargo build
cargo test
cargo clippy --all-targets
cargo fmt
THINJIT_DIFF_CASES=20000 cargo test --release -p thinjit-ref --test differential
cargo run --release -p thinjit-ref --bin compare
cargo run --release -p thinjit-ref --bin listing -- --no-color 1 3 6
```

Put measurements in [benchmarks.md](benchmarks.md) and the commit message when a change lands. Update [design.md](design.md) for the design, negative results ("Tried and not kept") and what is missing.

### Work to defer

Defer a graph-coloring allocator, global value numbering, automatic vectorization, general instruction scheduling and whole-function instruction selection. Reconsider them if profiles still show a large cost after the targeted experiments. Revisit global liveness if selective call handling and better edge copies leave significant spill traffic in hot loops.

## Per-program measurements

Cycles and retired instructions are millions per process. Misses are branch misses as a percentage of retired branches. Samples and JIT share come from a separate profile. Definitions, IR count and compilation microseconds come from the median timed run. Rounding can move a displayed percentage across a group boundary.

| Program | M cycles | M instructions | Miss % | Samples | JIT % | Defs | IR | Compile µs |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `abstract_shapes` | 34.4 | 203.2 | 0.16 | 186 | 51.6 | 4 | 3,700 | 427 |
| `ackermann` | 145.5 | 635.5 | 0.05 | 492 | 91.5 | 2 | 616 | 114 |
| `binary_tree` | 100.8 | 337.9 | 0.91 | 419 | 70.6 | 5 | 3,928 | 488 |
| `boxed_ints` | 52.1 | 319.2 | 0.07 | 221 | 72.4 | 4 | 1,740 | 256 |
| `builtins_mix` | 32.8 | 155.3 | 0.12 | 146 | 65.8 | 2 | 987 | 155 |
| `closures` | 87.7 | 517.8 | 0.05 | 336 | 45.2 | 4 | 2,104 | 285 |
| `collatz` | 72.5 | 178.6 | 2.10 | 260 | 82.3 | 3 | 799 | 150 |
| `comprehensions` | 175.8 | 935.1 | 0.11 | 625 | 34.6 | 2 | 1,686 | 222 |
| `counter_words` | 243.1 | 1036.9 | 0.30 | 1,008 | 4.5 | 2 | 2,218 | 300 |
| `csv_parse` | 461.5 | 1869.9 | 0.10 | 1,660 | 8.9 | 9 | 13,286 | 1379 |
| `custom_exceptions` | 173.1 | 639.6 | 0.18 | 621 | 6.1 | 4 | 2,436 | 326 |
| `dataclass_objects` | 277.4 | 1367.3 | 0.08 | 1,040 | 4.9 | 5 | 6,159 | 742 |
| `datetime_math` | 395.6 | 1516.9 | 0.12 | 3,934 | 12.4 | 15 | 53,905 | 4619 |
| `defaultdict_graph` | 326.4 | 712.0 | 1.05 | 1,226 | 21.5 | 2 | 2,937 | 380 |
| `digits` | 91.7 | 561.6 | 0.03 | 349 | 25.8 | 4 | 1,511 | 240 |
| `enum_dispatch` | 262.6 | 1341.1 | 0.05 | 1,011 | 16.2 | 3 | 7,917 | 821 |
| `exceptions` | 127.9 | 638.7 | 0.06 | 471 | 26.1 | 5 | 2,424 | 357 |
| `fib` | 112.4 | 605.9 | 0.03 | 403 | 90.3 | 2 | 467 | 98 |
| `fizzbuzz` | 49.6 | 285.4 | 0.09 | 197 | 77.7 | 2 | 693 | 98 |
| `frozenset_keys` | 316.1 | 1028.0 | 0.95 | 1,244 | 13.3 | 4 | 8,588 | 947 |
| `fstrings` | 258.6 | 1189.2 | 0.03 | 887 | 7.7 | 2 | 779 | 133 |
| `functools_cache` | 473.5 | 2135.0 | 0.20 | 1,759 | 11.9 | 8 | 10,270 | 1155 |
| `gcd` | 88.0 | 186.7 | 1.36 | 325 | 85.5 | 3 | 798 | 150 |
| `generator_pipeline` | 263.7 | 1324.1 | 0.03 | 935 | 32.8 | 7 | 5,170 | 624 |
| `generators` | 360.9 | 2185.2 | 0.02 | 1,293 | 88.2 | 4 | 2,553 | 327 |
| `hash_objects` | 250.6 | 1286.8 | 0.08 | 891 | 8.2 | 5 | 3,512 | 432 |
| `hashlib_bytes` | 275.9 | 816.6 | 0.09 | 984 | 5.4 | 8 | 5,139 | 646 |
| `heapq_dijkstra` | 158.4 | 623.3 | 0.92 | 641 | 68.3 | 7 | 5,956 | 627 |
| `in_place` | 329.5 | 1506.9 | 0.25 | 1,157 | 2.2 | 3 | 4,327 | 445 |
| `itertools_mix` | 324.7 | 1758.2 | 0.07 | 1,333 | 21.7 | 11 | 16,127 | 1572 |
| `json_roundtrip` | 284.5 | 1271.7 | 0.12 | 1,092 | 0.4 | 3 | 3,972 | 483 |
| `lcg` | 55.8 | 133.9 | 3.23 | 217 | 79.3 | 3 | 666 | 134 |
| `leibniz` | 51.4 | 241.9 | 0.10 | 205 | 78.0 | 2 | 783 | 136 |
| `list_build` | 168.6 | 841.8 | 0.20 | 611 | 7.5 | 2 | 874 | 146 |
| `long_lived` | 152.0 | 607.7 | 0.24 | 726 | 12.8 | 3 | 1,888 | 258 |
| `mandelbrot` | 64.3 | 283.2 | 0.25 | 263 | 73.4 | 3 | 2,742 | 328 |
| `match_classes` | 36.0 | 179.9 | 0.23 | 207 | 36.7 | 3 | 5,228 | 516 |
| `match_dispatch` | 35.3 | 183.0 | 0.18 | 206 | 29.6 | 4 | 6,315 | 597 |
| `matrix` | 53.7 | 330.8 | 0.11 | 220 | 73.2 | 2 | 1,760 | 229 |
| `nested_loops` | 19.0 | 111.7 | 0.13 | 96 | 56.2 | 2 | 633 | 104 |
| `newton_sqrt` | 132.8 | 547.3 | 0.47 | 468 | 87.4 | 3 | 1,705 | 244 |
| `objects` | 64.1 | 370.3 | 0.17 | 303 | 59.7 | 8 | 7,659 | 805 |
| `operator_methods` | 109.0 | 525.9 | 0.31 | 687 | 15.4 | 12 | 25,040 | 2418 |
| `pool_map` | 107.2 | 249.7 | 3.91 | 409 | 73.1 | 8 | 2,064 | 352 |
| `primes` | 80.6 | 284.7 | 0.16 | 298 | 83.6 | 3 | 891 | 154 |
| `properties` | 35.2 | 213.2 | 0.13 | 171 | 56.7 | 3 | 2,669 | 331 |
| `regex` | 533.6 | 1949.4 | 0.13 | 2,055 | 10.0 | 20 | 26,109 | 2541 |
| `set_membership` | 259.4 | 1144.2 | 0.18 | 902 | 12.5 | 2 | 848 | 143 |
| `sieve` | 93.5 | 333.2 | 0.31 | 431 | 54.5 | 2 | 1,170 | 195 |
| `slicing` | 193.8 | 666.4 | 0.22 | 730 | 0.3 | 2 | 2,225 | 251 |
| `sort_keys` | 417.8 | 1724.9 | 0.21 | 1,550 | 12.1 | 7 | 2,684 | 414 |
| `star_args` | 157.8 | 715.2 | 0.04 | 566 | 6.9 | 3 | 1,517 | 217 |
| `str_format` | 330.5 | 1274.5 | 0.06 | 1,140 | 2.7 | 2 | 1,467 | 191 |
| `string_build` | 182.1 | 946.0 | 0.08 | 641 | 15.3 | 2 | 703 | 135 |
| `string_compare` | 131.7 | 741.2 | 0.04 | 989 | 29.0 | 2 | 1,045 | 160 |
| `string_index` | 83.4 | 442.2 | 0.21 | 332 | 22.9 | 2 | 1,752 | 223 |
| `string_methods` | 267.2 | 1165.2 | 0.13 | 1,110 | 9.5 | 2 | 2,480 | 352 |
| `string_scan` | 81.6 | 438.8 | 0.19 | 320 | 35.3 | 2 | 1,086 | 176 |
| `tak` | 42.6 | 210.2 | 0.08 | 269 | 80.3 | 2 | 608 | 108 |
| `threads_cpu` | 67.8 | 135.6 | 5.06 | 298 | 68.5 | 8 | 1,960 | 356 |
| `tuple_unpack` | 34.8 | 70.3 | 0.40 | 190 | 55.8 | 3 | 1,586 | 257 |
| `typed_particles` | 114.2 | 484.7 | 0.15 | 457 | 78.8 | 3 | 4,603 | 490 |
| `word_count` | 384.8 | 1755.0 | 0.19 | 2,199 | 5.5 | 2 | 1,374 | 198 |
| `xorshift` | 12.0 | 46.8 | 0.31 | 75 | 46.7 | 2 | 281 | 75 |
