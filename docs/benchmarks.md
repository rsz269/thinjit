# Benchmarks

How thinjit's speed is measured against Cranelift's, on which machines, and the results. Measured on 2026-12-20, except for the two Snapdragons (2026-12-13).

> **Which Cranelift.** thinjit is measured against the latest Cranelift release, now 0.138.2, on five machines, the bytecode VM included. The figures of the two Snapdragons are against 0.131.3, an older release, with the thinjit and the random functions of 2026-12-13. There was no access to them since.

## Primary development benchmark (2026-12-15)

Run `cargo run --release -p thinjit-bench` for 27 workloads modeled on the host. The [suite guide](host-benchmarks.md) covers checking results, comparing two builds and inspecting generated code. These results are separate from the cross-machine comparisons below.

### The same workloads against Cranelift 0.138.2 (2026-12-20)

`cargo run --release -p thinjit-ref --bin workloads` compiles the 27 workloads with thinjit and with Cranelift, checks that both give the same results, and times them. Compile time includes installing the code, and for Cranelift translating thinjit's IR into its own, which takes about as long as all of thinjit's work. Each figure is Cranelift's ÷ thinjit's, so above 1 means that thinjit is faster or smaller. Geometric means over the 27, the middle of three runs (four on AArch64):

| Compile time | i7-13620H | EPYC 9B45 | Xeon 8581C | Google Axion | Cortex-A76 |
|---|---:|---:|---:|---:|---:|
| Cranelift `speed` | 20.3 | 18.4 | 22.0 | 22.6 | 28.7 |
| Cranelift `none` | 13.4 | 12.4 | 14.5 | 15.0 | 17.3 |
| Cranelift `none` with `single_pass` | 9.1 | 8.7 | 9.8 | 12.8 | 13.7 |

| Run time | i7-13620H | EPYC 9B45 | Xeon 8581C | Google Axion | Cortex-A76 |
|---|---:|---:|---:|---:|---:|
| Cranelift `speed` | **1.33** | **1.12** | **1.23** | **1.32** | **1.40** |
| Cranelift `none` | 1.43 | 1.22 | 1.33 | 1.46 | 1.44 |
| Cranelift `none` with `single_pass` | 2.65 | 2.65 | 2.47 | 4.66 | 3.62 |

| Code size | x86-64 | AArch64 |
|---|---:|---:|
| Cranelift `speed` | 0.87 | 1.11 |
| Cranelift `none` | 0.86 | 1.10 |
| Cranelift `none` with `single_pass` | 2.16 | 2.51 |

The geometric mean of compile time against `speed` is raised by `large`, 512 sites in one function, where Cranelift takes 203–299 times as long, and 769 times on the A76. On the others it is 15–23 times on the i7, 13–21 on the EPYC, 17–26 on the Xeon, 15–27 on Axion and 19–33 on the A76.

Where Cranelift's `speed` makes faster code, by more than 2%:

| | |
|---|---|
| i7-13620H | `float-rejoin` 0.73, `fields` 0.93, `tagged` 0.94, `recursive` 0.97 |
| EPYC 9B45 | `particles` 0.65, `float-rejoin` 0.80, `constant` 0.82, `indexed` 0.93, `newton` 0.95, `poll-last` 0.97 |
| Xeon 8581C | `float-rejoin` 0.73, `particles` 0.94 |
| Google Axion | `newton` 0.97 |
| Cortex-A76 | `constant` 0.88, `pressure` 0.97 |

**musl's allocator slows Cranelift's compiling.** The AArch64 programs are linked statically with musl, whose allocator is slow, and Cranelift allocates much more than thinjit. With a simple fast allocator in its place, the A76's three compile-time figures are 23.3, 13.4 and 9.2 instead of 28.7, 17.3 and 13.7; run times stay the same. This was not measured on Axion.

Part of the lead is the calling convention. thinjit's bodies have its internal one, which saves no registers, and Cranelift's have the platform's, with frame pointers kept. That counts most in `recursive`.

## What is measured

**Compile time and code quality on random functions.** `cargo run --release -p thinjit-ref --bin compare` makes random functions with the generator of the differential test (`crates/thinjit-ref/src/generate.rs`): 2000 small, 200 medium and 10 large ones. It compiles them with thinjit, with thinjit and the verifier, and with Cranelift at `opt_level` `none` and `speed`, each with its default register allocator and with `single_pass`, its allocator for compile speed, best of 5, and reports the time per IR instruction and the code size. It then calls every compiled function once per input and times that, best of 5. The functions are random, so their run time measures register allocation and instruction selection rather than anything a real program would do.

**A real JIT.** A bytecode VM for a Python-like language (not part of this repository) can compile its hot functions with either thinjit or Cranelift's `speed`. Its 65 benchmarks are small programs, each running well under a second: object-heavy code, closures, generators, strings, exceptions, numeric loops, recursion. The figure is Cranelift's time ÷ thinjit's, compiling included, so above 1 means thinjit is faster; the summary is the geometric mean.

## How

- The builds of 2026-12-20 are generic ones for x86-64 and AArch64, the same for all machines. Those of 2026-12-13 were built for the machine's CPU (`-C target-cpu=…`), except on Windows.
- The Cortex-A76 and Axion ran static musl builds, whose allocator makes Cranelift's compile time longer (see above). With a fast allocator, `compare` on the Cortex-A76 gives 11.3 / 9.1 / 7.9 against `speed` instead of 13.2 / 10.3 / 7.8, and 4.9 / 3.8 / 2.6 against `none` with `single_pass` instead of 6.2 / 4.5 / 2.9.
- Everything ran pinned to one core: one P-core on the i7, one Prime core on the Snapdragon X2 Elite, one vCPU on the Google Cloud VMs. On Axion, whose two vCPUs are whole cores, and on the Cortex-A76 each of two cores did half of the runs. On the Snapdragon X Elite `compare` was not pinned (see below).
- The VM's benchmarks are timed in cycles with the hardware counters where the machine has them (user mode, `perf_event_open`), otherwise by the wall clock. `compare` and the workloads use the wall clock.
- The VM's benchmarks ran with each backend alternating, the best run kept: 9 runs each on the Google Cloud machines, 6 on the i7, 5 on the Cortex-A76, 7 on the Snapdragons. The outputs of the two backends were compared on every run.
- `compare` ran three times on the x86-64 machines and four times on the Cortex-A76 and Axion, and the table gives the medians. On the Snapdragon X2 Elite it ran three times, and the table gives the means; on the Snapdragon X Elite, the mean run time of three runs, with compile time from one.

## Results by machine

| | Intel Core i7-13620H | AMD EPYC 9B45 (Zen 5) | Intel Xeon 8581C (Emerald Rapids) | Cortex-A76, 2.0 GHz | Google Axion (Neoverse V2) | Snapdragon X Elite | Snapdragon X2 Elite |
|---|---|---|---|---|---|---|---|
| Instruction set | x86-64 | x86-64 | x86-64 | AArch64 | AArch64 | AArch64 | AArch64 |
| Machine | laptop, one P-core | Google Cloud `c4d-highcpu-2` | Google Cloud `c4-highcpu-2` | Cubie single-board computer (Allwinner sun60iw2) | Google Cloud `c4a-highcpu-2` | Qualcomm reference design, Windows 11 | Qualcomm reference design (X2E88100), Windows 11, one Prime core |
| Measured on, against Cranelift | 2026-12-20, 0.138.2 | 2026-12-20, 0.138.2 | 2026-12-20, 0.138.2 | 2026-12-20, 0.138.2 | 2026-12-20, 0.138.2 | 2026-12-13, 0.131.3 | 2026-12-13, 0.131.3 |
| Compile time, ns per IR instruction (small / medium / large functions) | 118 / 134 / 124 | 111 / 125 / 114 | 115 / 134 / 120 | 301 / 328 / 494 | 114 / 130 / 139 | 100 / 105 / 103 | 71 / 75 / 74 |
| … times faster than Cranelift `speed` | 13.3 / 9.6 / 9.1 | 12.0 / 9.0 / 8.7 | 12.2 / 8.8 / 8.8 | 13.2 / 10.3 / 7.8 | 13.7 / 10.9 / 9.6 | 13.2 / 12.4 / 11.1 | 13.3 / 12.6 / 11.3 |
| … times faster than Cranelift `none` | 11.2 / 9.3 / 8.5 | 9.8 / 8.7 / 8.0 | 10.3 / 8.6 / 8.4 | 10.9 / 10.2 / 6.7 | 11.4 / 10.4 / 8.2 | 11.8 / 11.7 / 9.5 | 11.7 / 11.9 / 9.6 |
| … times faster than Cranelift `none` with `single_pass`, its fastest setting | 5.7 / 4.1 / 3.6 | 5.0 / 3.8 / 3.5 | 5.2 / 3.7 / 3.4 | 6.2 / 4.5 / 2.9 | 6.4 / 4.5 / 3.7 | not measured | not measured |
| Run time of random functions, × Cranelift `speed` | 0.86 / 1.00 / 0.89 | 0.74 / 1.14 / 0.84 | 1.04 / 0.99 / 0.91 | 1.69 / 2.53 / 1.77 | 1.83 / 1.50 / 1.32 | 0.84 / 0.64 / 0.58 (see below) | 1.32 / 1.34 / 1.13 |
| Code, bytes per IR instruction (thinjit / Cranelift `speed`) | 6.6 / 5.0, 6.9 / 3.9, 6.9 / 3.5 | as on the i7 | as on the i7 | 5.6 / 3.6, 6.5 / 2.7, 7.2 / 2.4 | as on the Cortex-A76 | 5.7 / 3.8, 5.9 / 3.4, 5.8 / 3.1 | as on the X Elite |
| A bytecode VM's 65 benchmarks: Cranelift's time ÷ thinjit's (geometric mean) | **1.29** | **1.26** | **1.29** | **1.19** | **1.17** | **1.10** | **1.09** |
| Time of the VM measured as | cycles (hardware counters) | cycles (hardware counters) | cycles (hardware counters) | cycles (hardware counters) | cycles (hardware counters) | wall clock | wall clock |

**Not comparable with earlier figures.** The random functions are those of the differential test. Since 2026-12-15 they got loops, joined comparisons, doubles in stack slots and more, to test new optimizations, and are 39–55% longer. The i7 shows how much of the difference comes from that (ns per IR instruction and the other figures for small / medium / large functions, medians of three runs):

| Random functions of | thinjit of | thinjit, ns per IR instruction | Times faster than `speed` | Run time, × `speed` |
|---|---|---|---|---|
| 2026-12-15 | 2026-12-15 | 97 / 103 / 97 | 15.2 / 12.2 / 8.9 | 0.99 / 0.81 / 0.80 |
| 2026-12-15 | 2026-12-20, `a812bdf` | 111 / 116 / 103 | 13.3 / 10.8 / 8.4 | 0.99 / 0.80 / 0.80 |
| 2026-12-15 | 2026-12-20, `3836e77` | 99 / 106 / 97 | 14.9 / 11.9 / 8.9 | 0.97 / 0.81 / 0.79 |
| 2026-12-20 | 2026-12-20, `a812bdf` | 129 / 145 / 135 | 12.1 / 8.9 / 8.4 | 0.86 / 1.00 / 0.89 |
| 2026-12-20 | 2026-12-20, `3836e77` | 118 / 134 / 124 | 13.3 / 9.6 / 9.1 | 0.84 / 1.00 / 0.88 |

So on the same random functions thinjit compiled 6–14% slower than it did on 2026-12-15, and its code ran as fast as before. The work since then was on patterns found in the host's code. On these functions it changes neither the size nor the speed of the code, only the compile time.

Most of that was then won back (`3836e77`), with the same code: the last row of each pair. On the functions of 2026-12-15 thinjit now takes 1.02 / 1.03 / 1.00 times as long as on 2026-12-15 (1.01 / 1.02 / 0.99 times the cycles), and on today's 0.92 / 0.92 / 0.93 times as long as at `a812bdf`. The host's functions compile in 0.97 times the cycles. The i7's column above is with `3836e77`, the other machines' with `a812bdf`; its run time of random functions is from `a812bdf` too, as the code is the same.

**The VM's figures.** About half of thinjit's lead is compile time. On the i7, 13% of the cycles with Cranelift go to compiling, and 2% with thinjit (means over the benchmarks). Without them the 1.29 is 1.13. This share comes from profiles and counts no memory allocation, so it is a lower bound. In the short benchmarks it is much more: 52% in `match_dispatch`, where Cranelift takes 2.71 times as long in all and 1.45 times without compiling. In `fib`, which does little but call itself, it is 4% of 2.1 times. Without compiling, Cranelift's code is faster in 4 of the 65, most of all in `matrix` (0.83). The VM has been developed with thinjit since 2026-12-13, and its Cranelift backend is kept only for its tests. Its calls between compiled functions are links that thinjit writes into the code, while Cranelift's code reads each target from memory. So the figure says what a host gets from a backend it is built around, not only how good the code is. It was 1.09–1.14 on 2026-12-13, against Cranelift 0.131.3. Since then the VM, thinjit and the Cranelift release have all changed, and how much each adds was not measured.

On random functions thinjit's AArch64 code runs slower than Cranelift's `speed`, unlike on the workloads. They run 1.3–2.5 times as long. Each of these functions returns a hash of nearly every value its last block can see, so many values stay alive to the end, unlike in real code. How much of the gap comes from that was not looked into.

On the Snapdragon X Elite, `compare` was not pinned to a core, and Cranelift's code ran slower than thinjit's, unlike on the X2 Elite, pinned to a Prime core. The X Elite figure is likely an artifact of the run moving between cores, and is kept until it can be measured again.

### What the latest changes to thinjit gave the VM (2026-12-20)

The VM with thinjit after a change against the VM with thinjit right before it, so below 1 is faster. Geometric means over the 65 benchmarks, in cycles, compiling included. Compile time alone is the VM's own functions, compiled by themselves.

**Four changes to each backend, the same four:** compiling the host's functions faster, results made in the registers where they live, flags kept into the next block, and loads of what was just stored:

| | Run time | Compile time | Machine |
|---|---:|---:|---|
| Intel Core i7-13620H | 0.985 | 0.971 | laptop, one P-core |
| Intel Xeon 6985P-C (Granite Rapids) | 0.982 | 0.971 | Google Cloud `c4-highcpu-2` |
| Intel Xeon 8581C (Emerald Rapids) | 0.984 | 0.970 | Google Cloud `c4-highcpu-2` |
| AMD EPYC 9B45 (Zen 5) | 0.976 | 0.970 | Google Cloud `c4d-highcpu-2` |
| Google Axion (Neoverse V2) | 0.993 | 0.905 | Google Cloud `c4a-highcpu-2` |
| Cortex-A76 | 0.993 | 0.938 | Cubie board |

The runs are the lowest of 9, of 7 on the Cortex-A76.

**After those, comparisons joined, and loops that end with one branch:**

| | Run time | Instructions | Compile time |
|---|---:|---:|---:|
| Intel Core i7-13620H | 0.999 | 0.993 | 1.009 |
| Intel Xeon 8581C (Emerald Rapids) | 0.994 | 0.993 | 1.015 |
| AMD EPYC 9B45 (Zen 5) | 0.991 | 0.993 | 1.002 |
| Google Axion (Neoverse V2) | 0.996 | 0.981 | 1.014 |
| Cortex-A76 | 0.989 | 0.981 | 1.019 |

The laptop's runs are the lowest of 21, the Cortex-A76's of 7, the others' of 9.

**x86-64, remainders by a constant (2026-12-21):** the sign from the dividend, and the dividend's register for the remainder. Only the laptop was measured. Over the 65 benchmarks, instructions are 0.9975; compile time is unchanged and the code 0.04% smaller. Run time in cycles, the median of interleaved runs on a quiet core:

| Benchmark | P-core | E-core |
|---|---:|---:|
| tuple_unpack | 0.945 | 0.928 |
| boxed_ints | 0.987 | 0.971 |
| closures | 0.988 | 0.979 |
| threads_cpu | 0.989 | 0.995 |
| builtins_mix | 0.993 | 1.003 |
| fizzbuzz | 1.021 | 0.936 |

The E-core figures are medians of 6 runs, which differ by up to 6%. On the P-core, fizzbuzz's tight loop gets slower although it runs fewer instructions and no more uops. The cycles lost are cycles with only two or three ports busy; why was not found. On the E-core it is 6% faster.

## More

Earlier figures, and what each change gained or cost, are in the history of `docs/design.md` up to commit `e70b56e` (2026-12-20), and in the commit messages.
