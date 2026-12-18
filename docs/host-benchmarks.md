# Standalone benchmarks for a bytecode VM

2026-12-15. `thinjit-bench` generates 27 deterministic SSA functions with the public builder. It depends only on thinjit. No VM, saved traces, Cranelift or external input files are needed. This is the primary development benchmark. Compare execution first and check compilation against the 2× limit. Use the [whole-program measurements](x86-64-optimization-review.md) to check how well improvements transfer to the host.

## Development loop

From the repository root, run the checks, list the cases, then save a release baseline.

```sh
cargo test -p thinjit-bench
cargo run --release -p thinjit-bench -- --list
cargo run --release -p thinjit-bench -- --save /tmp/before.csv
```

After a compiler change, run only the relevant cases or compare the full set. Case names are exact. A full baseline can be used for a subset.

```sh
cargo run --release -p thinjit-bench -- --baseline /tmp/before.csv float-exit float-middle float-rejoin
cargo run --release -p thinjit-bench -- --baseline /tmp/before.csv --save /tmp/after.csv
```

Use the same CPU, build flags, toolchain and benchmark source. On Linux, put `taskset -c 2` before the command to pin to CPU 2 if it is available. For repeated runs, build once with `cargo build --release -p thinjit-bench` and invoke `target/release/thinjit-bench` directly. Use `--check` for correctness alone. Use `--samples 11` to take more samples.

### What the numbers mean

| Column | Unit | Work measured |
|---|---|---|
| IR | Instructions | Finished function body including cold blocks |
| bytes, frame | Bytes | Compiled body including any jump tables, and its stack frame |
| ns/IR | ns | Compile time divided by the input instruction count |
| compile | µs/body | `Compiler::compile_into` on existing IR with reusable compiler and output buffers |
| ready | µs/body | `Module::define_function` and `finalize` per definition, including compilation, installation and publication |
| run | µs/call | One full workload invocation through a small C entry wrapper, including loop iterations, internal calls and helper work |

The entry wrapper is excluded from IR, code size and compiler timings. The IR builder, verifier, initial installation, Rust reference and checks are outside all three timers. `ready` includes compilation. Do not add `compile` to it. The host also clones a compiled result and records landing pads. The standalone timer omits that host bookkeeping.

Compile and execution each double the batch size until a warm-up batch lasts at least 2 ms. The result is the median of seven subsequent batch times per operation by default. Ready time uses eight definitions per sample because the module retains old code. Each new definition is finalized separately. The CSV stores unscaled nanoseconds, input count, IR size, code size and frame size. The count is the workload parameter, not the number of timing repetitions.

Ratios are current ÷ saved, so smaller is better. The geometric mean gives each selected case one vote. The ratio of sums counts each selected body once and gives expensive functions more weight. A warning above 2× on either compilation sum is a reason to repeat the measurement. Check the original compilation limit on real host IR and on each size of `compare`. The two synthetic large cases can dominate sums here. A matching name, count and IR length cannot detect every change to a workload. Regenerate baselines after editing the cases.

## Linux hardware counters

Wall time can change with clock speed even on a pinned core. The optional [comparison script](../crates/thinjit-bench/compare.py) needs Python 3.9 or later and access to Linux `perf stat`. Save an old binary before rebuilding. Select a CPU in the current affinity mask.

```sh
cargo build --release -p thinjit-bench
cp target/release/thinjit-bench /tmp/thinjit-before
# Rebuild after the backend change.
cargo build --release -p thinjit-bench
python3 crates/thinjit-bench/compare.py --cpu 2 --phase both /tmp/thinjit-before target/release/thinjit-bench poll mixed recursive
```

Omit the case names for the full suite. The default phase is `run`. Use `--phase compile` for code generation alone or `--phase both` for both tables. The script alternates old and new in each case, reversing their order each round. It reports median user cycles and retired instructions per operation over three rounds. Increase `--runs` for close results. Check the noise floor with the same binary on both sides. A lower instruction count does not guarantee fewer cycles.

The counters cover the entire process, including startup, initial checks and printing. Fixed repetition counts amortize those costs. For a closer look, repeat just one phase and increase its count until the count per operation stabilizes.

```sh
taskset -c 2 perf stat -e cycles:u,instructions:u,branches:u,branch-misses:u target/release/thinjit-bench --repeat 10000 mixed
taskset -c 2 perf stat -e cycles:u,instructions:u target/release/thinjit-bench --compile-repeat 500 large
```

## Inspect one case

```sh
target/release/thinjit-bench --ir float-middle
target/release/thinjit-bench --code /tmp/loop.bin float-middle
objdump -D -b binary -m i386:x86-64 -Mintel /tmp/loop.bin
```

The example disassembles x86-64. The raw body is for inspection only. Calls can refer to process-local addresses. The command prints jump-table ranges so they can be skipped. Compare the back edge with `float-exit` and look for the accumulator moving through the frame.

On an AArch64 machine use `objdump -D -b binary -m aarch64`.

## Against Cranelift

`cargo run --release -p thinjit-ref --bin workloads [NAME ...]` compiles the same cases with Cranelift too, and reports its compile time, code size and run time relative to thinjit's. The results are in [benchmarks.md](benchmarks.md).

## Coverage

All bodies use the internal convention. A pinned context holds a pointer to a collection flag, the body's address and a bound. The other arguments are a count and a 256-word register file. A generated platform-ABI wrapper calls the body indirectly. The module requests code near the external helper where supported. The Rust models check results, floating-point bits and every register-file word twice without resetting the storage between calls. They cover zero, one, seven and the timed input count, plus applicable cold exits and invalid guards.

| Cases | What they exercise | Host examples |
|---|---|---|
| `poll`, `tagged`, `flags` | A byte flag, low-bit guards, checked addition, a compare separated from its branch by an empty edge | Loop back edges, integer arithmetic, conditional jumps |
| `poll-last` | Loop state in memory, a conditional branch back to the head, and a jump back from a cold path only (added 2026-12-18) | Most of the host's own loops |
| `gcd`, `collatz`, `newton` | Nested loops with dependent remainders, tagged parity branches and collection polls, floating-point convergence | gcd, collatz, newton_sqrt |
| `remainder`, `divisible`, `constant` | Signed floor correction with a positive divisor, a zero-only consumer, quotient and remainder by seven | gcd, primes, fizzbuzz |
| `indexed`, `fields` | Bounds and shape guards, scaled addressing, tagged object offsets and observable writes | sieve, matrix, binary_tree |
| `rotate`, `pressure` | A three-way parallel copy on the back edge and sixteen live integer sums | Block parameters and eviction under pressure |
| `dispatch`, `resume` | Jump table with arguments and default, busy-state check and indirect call back into the body | Entry dispatch and generator resumption |
| `recursive` | Two calls per non-leaf, a live result across the second call and advancing register windows | fib, tak, ackermann |
| `helper`, `protected` | External call and live loop state, with and without a landing pad | VM callbacks, protected calls returning normally |
| `mixed` | Eight bytecode sites, promoted variables, indexed reads, rare helper calls, a poll and state flushed at exits | A loop crossing fast and slow paths |
| `particles`, `float-slots` | Tag check and extraction of positive doubles, field arithmetic, a private stack variable between blocks | typed_particles, leibniz |
| `float-exit`, `float-middle`, `float-rejoin` | Same cold exit in two IR positions, then a real call every 256 iterations with a live accumulator | Call-aware liveness and spills |
| `region`, `large` | 32 and 512 checked sites with source locations and shared exits | Compilation scaling and branch distances |

The timed input is 512 starting values for the three nested loops, 17 for recursion, 1,024 iterations for `mixed`, 64 for the two generated regions and 8,192 otherwise. Timings across different rows represent different amounts of work.

These are deliberately small models. They omit real heap allocation, GC, VM dispatch overhead, actual exception unwinding and concurrency. The generator model uses a signed request to select a continuation. The numeric loops have bounded inputs. The large functions repeat similar sites. Real programs have more varied control flow, call frequencies and code placement. A suite-wide speedup is not an estimate of the host's speedup.

To add a case, extend [cases.rs](../crates/thinjit-bench/src/cases.rs) with a name, deterministic input, independent Rust result and IR builder. Keep writes in bounds and ensure subsequent invocations need no reset. Exercise slow paths in [the runner](../crates/thinjit-bench/src/main.rs). Retain focused correctness tests in the compiler and differential coverage for changes to code generation.
