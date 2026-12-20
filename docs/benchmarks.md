# Benchmarks

How thinjit's speed is measured against Cranelift's, on which machines, and the results. The Cortex-A76 and Axion columns were measured again on 2026-12-17, the laptop's `compare` figures on 2026-12-15, the rest on 2026-12-13.

> **Which Cranelift.** thinjit is measured against the latest Cranelift release, now 0.138.1. The `compare` figures of the laptop (Intel Core i7-13620H), the Cortex-A76 and Axion are against it, and so are the workloads below. The other machines' `compare` figures, and every machine's figures for the bytecode VM, are against Cranelift 0.131.3, an older release, and will be measured again. Against 0.138.1 thinjit's lead in compile time is smaller on large functions (9.1× on the laptop, 12.6× against 0.131.3), and its code runs faster relative to Cranelift's on medium ones.

## Primary development benchmark (2026-12-15)

Run `cargo run --release -p thinjit-bench` for 26 workloads modeled on the host. The [suite guide](host-benchmarks.md) covers checking results, comparing two builds and inspecting generated code. These results are separate from the cross-machine comparisons below.

### The same workloads against Cranelift 0.138.1, on AArch64 (2026-12-17)

`cargo run --release -p thinjit-ref --bin workloads` compiles the 26 workloads with thinjit and with Cranelift, checks that both give the same results, and times them. Compile time includes installing the code, and for Cranelift translating thinjit's IR into its own, which takes about as long as all of thinjit's work. Each figure is Cranelift's ÷ thinjit's, so above 1 means that thinjit is faster or smaller. Geometric means over the 26, the middle of three runs:

| | Google Axion: compile time | run time | Cortex-A76: compile time | run time | Code size, both |
|---|---:|---:|---:|---:|---:|
| Cranelift `speed` | 23.4 | **1.34** | 29.4 | **1.38** | 1.12 |
| Cranelift `none` | 15.3 | 1.48 | 18.1 | 1.42 | 1.11 |
| Cranelift `none` with `single_pass` | 13.3 | 4.83 | 14.2 | 3.60 | 2.53 |

The geometric mean of compile time against `speed` is raised by `large`, 512 sites in one function, where Cranelift takes 289 and 730 times as long; on the others it is 15–27 times on Axion and 19–34 on the A76.

**musl's allocator slows Cranelift's compiling.** The AArch64 programs are linked statically with musl, whose allocator is slow, and Cranelift allocates much more than thinjit. With a simple fast allocator in its place, the A76's three compile-time figures are 24.5, 14.4 and 9.8 instead of 29.4, 18.1 and 14.2; run times stay the same. This was not measured on Axion.

On Axion no workload runs more than 2% slower than with `speed` (`newton`). On the A76 three do: `flags` at 0.49, `constant` at 0.88 and `pressure` at 0.97. `flags` branches on the sign of each of 128 numbers in turn, and how well the A76 predicts that depends on where the branch is in memory: the same instructions took from 36,000 to 107,000 cycles at different places. No placement was found that is good in general.

Part of the lead is the calling convention. thinjit's bodies have its internal one, which saves no registers, and Cranelift's have the platform's, with frame pointers kept. That counts most in `recursive`.

**Against the AArch64 backend as it was before this work** (commit c1fdf49), in cycles, with the host program's functions aligned alike in both builds: run time 0.70 on Axion and 0.73 on the A76, compile time 1.10 and 1.08. [design.md](design.md#aarch64-brought-up-to-x86-64-2026-12-17) says what was done.

## What is measured

**Compile time and code quality on random functions.** `cargo run --release -p thinjit-ref --bin compare` makes random functions with the generator of the differential test (`crates/thinjit-ref/src/generate.rs`): 2000 small, 200 medium and 10 large ones. It compiles them with thinjit, with thinjit and the verifier, and with Cranelift at `opt_level` `none` and `speed`, each with its default register allocator and with `single_pass`, its allocator for compile speed, best of 5, and reports the time per IR instruction and the code size. It then calls every compiled function once per input and times that, best of 5. The functions are random, so their run time measures register allocation and instruction selection rather than anything a real program would do.

**A real JIT.** A bytecode VM for a Python-like language (not part of this repository) can compile its hot functions with either thinjit or Cranelift's `speed`. Its 65 benchmarks are small programs, each running well under a second: object-heavy code, closures, generators, strings, exceptions, numeric loops, recursion. The figure is Cranelift's time ÷ thinjit's, compiling included, so above 1 means thinjit is faster; the summary is the geometric mean.

## How

- Every program was built for the machine's CPU (`-C target-cpu=…`), except on Windows, and on the Cortex-A76 and Axion on 2026-12-17, where the builds are generic; on Axion that made no measurable difference before.
- The Cortex-A76 and Axion ran static musl builds, whose allocator makes Cranelift's compile time longer (see above). With a fast allocator, `compare` on the Cortex-A76 gives 12.0 / 11.2 / 10.1 times for `speed`, 10.2 / 10.9 / 8.8 for `none` and 5.5 / 4.2 / 3.2 for `single_pass`.
- Everything ran pinned to one core: one P-core on the i7, one Prime core on the Snapdragon X2 Elite, one vCPU on the Google Cloud VMs. On the Snapdragon X Elite `compare` was not pinned (see below).
- Time is counted in cycles with the hardware counters where the machine has them (user mode, `perf_event_open`), otherwise by the wall clock.
- The VM's benchmarks ran with each backend alternating, the best run kept: 3 runs each on the i7 and the Cortex-A76, 5 on the Google Cloud machines, 7 on the Snapdragons. The outputs of the two backends were compared on every run.
- On all but the Cortex-A76 and Axion the VM's figures are the mean of two such series, which differed by 1.3% (i7), 0.1% (EPYC), 0.2% (Xeon), 0.6% (X Elite) and 1.1% (X2 Elite) in the geometric mean.
- On the Google Cloud x86-64 machines and the Snapdragon X2 Elite `compare` ran three times, and the table gives the means; on the Cortex-A76 and Axion three times too, and it gives the medians; on the Snapdragon X Elite, the mean run time of three runs, with compile time from one.

## Results by machine

The first row says which Cranelift release each machine's `compare` figures are against.

| | Intel Core i7-13620H | AMD EPYC 9B45 (Zen 5) | Intel Xeon 6985P-C (Granite Rapids) | Cortex-A76, 2.0 GHz | Google Axion (Neoverse V2) | Snapdragon X Elite | Snapdragon X2 Elite |
|---|---|---|---|---|---|---|---|
| Instruction set | x86-64 | x86-64 | x86-64 | AArch64 | AArch64 | AArch64 | AArch64 |
| Machine | laptop, one P-core | Google Cloud `c4d-highcpu-2` | Google Cloud `c4-highcpu-2` | Cubie single-board computer (Allwinner sun60iw2) | Google Cloud `c4a-highcpu-2` | Qualcomm reference design, Windows 11 | Qualcomm reference design (X2E88100), Windows 11, one Prime core |
| Cranelift release `compare` ran against | 0.138.1 | 0.131.3 | 0.131.3 | 0.138.1 | 0.138.1 | 0.131.3 | 0.131.3 |
| Compile time, ns per IR instruction (small / medium / large functions) | 99 / 104 / 99 | 68 / 71 / 71 | 78 / 83 / 85 | 276 / 282 / 378 | 113 / 121 / 125 | 100 / 105 / 103 | 71 / 75 / 74 |
| … times faster than Cranelift `speed` | 15.3 / 12.2 / 9.0 | 18.4 / 17.0 / 13.4 | 18.3 / 16.1 / 12.9 | 13.8 / 12.7 / 10.7 | 14.1 / 12.9 / 11.8 | 13.2 / 12.4 / 11.1 | 13.3 / 12.6 / 11.3 |
| … times faster than Cranelift `none` | 12.2 / 11.6 / 8.6 | 15.0 / 14.8 / 11.7 | 15.3 / 14.4 / 11.5 | 11.4 / 11.9 / 9.2 | 11.6 / 11.8 / 10.0 | 11.8 / 11.7 / 9.5 | 11.7 / 11.9 / 9.6 |
| … times faster than Cranelift `none` with `single_pass`, its fastest setting | 6.6 / 4.9 / 3.5 | not measured | not measured | 6.8 / 5.0 / 3.8 | 6.7 / 4.9 / 4.3 | not measured | not measured |
| Run time of random functions, × Cranelift `speed` | 1.01 / 0.81 / 0.80 | 0.85 / 0.67 / 0.67 | 0.98 / 1.00 / 0.77 | 2.05 / 1.50 / 1.48 | 1.63 / 1.25 / 1.24 | 0.84 / 0.64 / 0.58 (see below) | 1.32 / 1.34 / 1.13 |
| Code, bytes per IR instruction (thinjit / Cranelift `speed`) | 5.7 / 4.8, 4.7 / 3.6, 4.6 / 2.8 | 5.7 / 5.0, 4.8 / 4.6, 4.8 / 4.0 | as on the EPYC | 5.7 / 3.6, 5.9 / 2.9, 6.3 / 2.7 | as on the Cortex-A76 | 5.7 / 3.8, 5.9 / 3.4, 5.8 / 3.1 | as on the X Elite |
| A bytecode VM's 65 benchmarks: Cranelift's time ÷ thinjit's (geometric mean) | **1.13** | **1.12** | **1.14** | **1.12** | **1.14** | **1.10** | **1.09** |
| Time measured as | cycles (hardware counters) | cycles (hardware counters) | cycles (hardware counters) | VM: cycles (hardware counters); `compare`: wall clock | wall clock | wall clock | wall clock |

The bytecode VM's figures compare thinjit with the VM's own Cranelift backend, which is on Cranelift 0.131.3. Those for the Cortex-A76 and Axion are from before the AArch64 work of 2026-12-17. [Below](#the-vms-benchmarks-since-then-2026-12-20) is what later changes gave.

The Cortex-A76 and Axion `compare` figures are not comparable with those they replaced: both the Cranelift release and the random functions changed, which now have more loops. For the code before that work, with the random functions of its own time, also against 0.138.1 and measured on the same day:

| Before (c1fdf49) | Cortex-A76 | Google Axion |
|---|---|---|
| Compile time, ns per IR instruction | 241 / 228 / 274 | 97 / 97 / 98 |
| … times faster than Cranelift `speed` | 15.5 / 14.4 / 10.0 | 15.5 / 14.7 / 10.7 |
| Run time, × Cranelift `speed` | 2.89 / 1.59 / 1.42 | 1.84 / 1.33 / 1.29 |

On random functions thinjit's AArch64 code still runs slower than Cranelift's `speed`, unlike on the workloads. Each of those returns a hash of every value its last block can see, so many values stay alive to the end, unlike in real code. The run time of the small ones varies much on the A76: `compare` gave 2.02, 2.05 and more in one series, and 2.74 in another run.

On the i7, `compare` ran three times with each of the builds alternating; [design.md](design.md#against-current-cranelift-2026-12-13) has its figures for every Cranelift setting, and for Cranelift `main`.

On the Snapdragon X Elite, `compare` was not pinned to a core, and Cranelift's code ran slower than thinjit's, unlike on every other machine; on the X2 Elite, pinned to a Prime core, the order is as elsewhere. The X Elite figure is likely an artifact of the run moving between cores, and is kept until it can be measured again.

### The VM's benchmarks since then (2026-12-20)

Four changes to each backend, the same four, are not in the table. This is the VM with thinjit after them against the VM with thinjit right before them, so below 1 is faster. Geometric means over the 65 benchmarks, in cycles, compiling included. Compile time alone is the VM's own functions, compiled by themselves.

| | Run time | Compile time | Machine |
|---|---:|---:|---|
| Intel Core i7-13620H | 0.985 | 0.971 | laptop, one P-core |
| Intel Xeon 6985P-C (Granite Rapids) | 0.982 | 0.971 | Google Cloud `c4-highcpu-2` |
| Intel Xeon 8581C (Emerald Rapids) | 0.984 | 0.970 | Google Cloud `c4-highcpu-2` |
| AMD EPYC 9B45 (Zen 5) | 0.976 | 0.970 | Google Cloud `c4d-highcpu-2` |
| Google Axion (Neoverse V2) | 0.993 | 0.905 | Google Cloud `c4a-highcpu-2` |
| Cortex-A76 | 0.993 | 0.938 | Cubie board |

The runs are the lowest of 9, of 7 on the Cortex-A76. Cranelift was not run again. [design.md](design.md#the-four-x86-64-changes-on-server-processors-2026-12-20) says what the changes are and what each gives, [also for AArch64](design.md#aarch64-the-four-x86-64-changes-2026-12-20).

What came after them is not in this table either: comparisons joined, and loops that end with one branch. Measured the same way, against the code right before:

| | Run time | Compile time |
|---|---:|---:|
| Intel Core i7-13620H | 0.999 | 1.009 |
| Cortex-A76 | 0.989 | 1.019 |

The laptop's runs are the lowest of 21, the Cortex-A76's of 7. They save more instructions than time: 0.7% and 1.9% ([design.md](design.md#joined-comparisons-loops-that-end-with-one-branch-2026-12-20)).

## More

[design.md](design.md#measurements) has further measurements: earlier figures, and changes that were tried, with what they gained or cost.
