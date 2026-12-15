# Benchmarks

How thinjit's speed is measured against Cranelift's, on which machines, and the results. Laptop `compare` figures updated 2026-12-15 (other columns measured 2026-12-13).

> **Which Cranelift.** thinjit is measured against the latest Cranelift release, now 0.138.1. Only the laptop's (Intel Core i7-13620H) `compare` figures are against it, with the current code. The other machines' `compare` figures, and every machine's figures for the bytecode VM, are against Cranelift 0.131.3, an older release, and will be measured again. Against 0.138.1 thinjit's lead in compile time is smaller on large functions (9.1× on the laptop, 12.6× against 0.131.3), and its code runs faster relative to Cranelift's on medium ones.

## Primary development benchmark (2026-12-15)

Run `cargo run --release -p thinjit-bench` for 26 workloads modeled on the host. The [suite guide](host-benchmarks.md) covers checking results, comparing two builds and inspecting generated code. These results are separate from the cross-machine comparisons below.

## What is measured

**Compile time and code quality on random functions.** `cargo run --release -p thinjit-ref --bin compare` makes random functions with the generator of the differential test (`crates/thinjit-ref/src/generate.rs`): 2000 small, 200 medium and 10 large ones. It compiles them with thinjit, with thinjit and the verifier, and with Cranelift at `opt_level` `none` and `speed`, each with its default register allocator and with `single_pass`, its allocator for compile speed, best of 5, and reports the time per IR instruction and the code size. It then calls every compiled function once per input and times that, best of 5. The functions are random, so their run time measures register allocation and instruction selection rather than anything a real program would do.

**A real JIT.** A bytecode VM for a Python-like language (not part of this repository) can compile its hot functions with either thinjit or Cranelift's `speed`. Its 65 benchmarks are small programs, each running well under a second: object-heavy code, closures, generators, strings, exceptions, numeric loops, recursion. The figure is Cranelift's time ÷ thinjit's, compiling included, so above 1 means thinjit is faster; the summary is the geometric mean.

## How

- Every program was built for the machine's CPU (`-C target-cpu=…`), except on Windows, where the builds are generic; on Axion that made no measurable difference.
- Everything ran pinned to one core: one P-core on the i7, one Prime core on the Snapdragon X2 Elite, one vCPU on the Google Cloud VMs. On the Snapdragon X Elite `compare` was not pinned (see below).
- Time is counted in cycles with the hardware counters where the machine has them (user mode, `perf_event_open`), otherwise by the wall clock.
- The VM's benchmarks ran with each backend alternating, the best run kept: 3 runs each on the i7 and the Cortex-A76, 5 on the Google Cloud machines, 7 on the Snapdragons. The outputs of the two backends were compared on every run.
- On all but the Cortex-A76 and Axion the VM's figures are the mean of two such series, which differed by 1.3% (i7), 0.1% (EPYC), 0.2% (Xeon), 0.6% (X Elite) and 1.1% (X2 Elite) in the geometric mean.
- On the Google Cloud x86-64 machines and the Snapdragon X2 Elite `compare` ran three times, and the table gives the means; on the Snapdragon X Elite, the mean run time of three runs, with compile time from one.

## Results by machine

The first row says which Cranelift release each machine's `compare` figures are against.

| | Intel Core i7-13620H | AMD EPYC 9B45 (Zen 5) | Intel Xeon 6985P-C (Granite Rapids) | Cortex-A76, 2.0 GHz | Google Axion (Neoverse V2) | Snapdragon X Elite | Snapdragon X2 Elite |
|---|---|---|---|---|---|---|---|
| Instruction set | x86-64 | x86-64 | x86-64 | AArch64 | AArch64 | AArch64 | AArch64 |
| Machine | laptop, one P-core | Google Cloud `c4d-highcpu-2` | Google Cloud `c4-highcpu-2` | Cubie single-board computer (Allwinner sun60iw2) | Google Cloud `c4a-highcpu-2` | Qualcomm reference design, Windows 11 | Qualcomm reference design (X2E88100), Windows 11, one Prime core |
| Cranelift release `compare` ran against | 0.138.1 | 0.131.3 | 0.131.3 | 0.131.3 | 0.131.3 | 0.131.3 | 0.131.3 |
| Compile time, ns per IR instruction (small / medium / large functions) | 99 / 104 / 99 | 68 / 71 / 71 | 78 / 83 / 85 | 237 / 229 / 282 | 92 / 95 / 98 | 100 / 105 / 103 | 71 / 75 / 74 |
| … times faster than Cranelift `speed` | 15.3 / 12.2 / 9.0 | 18.4 / 17.0 / 13.4 | 18.3 / 16.1 / 12.9 | 17.4 / 16.4 / 13.8 | 18.4 / 17.5 / 14.5 | 13.2 / 12.4 / 11.1 | 13.3 / 12.6 / 11.3 |
| … times faster than Cranelift `none` | 12.2 / 11.6 / 8.6 | 15.0 / 14.8 / 11.7 | 15.3 / 14.4 / 11.5 | 16.0 / 15.3 / 11.5 | 17.7 / 15.7 / 12.1 | 11.8 / 11.7 / 9.5 | 11.7 / 11.9 / 9.6 |
| … times faster than Cranelift `none` with `single_pass`, its fastest setting | 6.6 / 4.9 / 3.5 | not measured | not measured | not measured | not measured | not measured | not measured |
| Run time of random functions, × Cranelift `speed` | 1.01 / 0.81 / 0.80 | 0.85 / 0.67 / 0.67 | 0.98 / 1.00 / 0.77 | 2.13 / 1.39 / 1.29 | 1.56 / 1.26 / 1.20 | 0.84 / 0.64 / 0.58 (see below) | 1.32 / 1.34 / 1.13 |
| Code, bytes per IR instruction (thinjit / Cranelift `speed`) | 5.7 / 4.8, 4.7 / 3.6, 4.6 / 2.8 | 5.7 / 5.0, 4.8 / 4.6, 4.8 / 4.0 | as on the EPYC | 5.7 / 3.8, 5.9 / 3.4, 5.8 / 3.1 | as on the Cortex-A76 | as on the Cortex-A76 | as on the Cortex-A76 |
| A bytecode VM's 65 benchmarks: Cranelift's time ÷ thinjit's (geometric mean) | **1.13** | **1.12** | **1.14** | **1.12** | **1.14** | **1.10** | **1.09** |
| Time measured as | cycles (hardware counters) | cycles (hardware counters) | cycles (hardware counters) | cycles (hardware counters) | wall clock (counters were not enabled on that VM) | wall clock | wall clock |

The bytecode VM's figures compare thinjit with the VM's own Cranelift backend, which is on Cranelift 0.131.3.

On the i7, `compare` ran three times with each of the builds alternating; [design.md](design.md#against-current-cranelift-2026-12-13) has its figures for every Cranelift setting, and for Cranelift `main`.

On the Snapdragon X Elite, `compare` was not pinned to a core, and Cranelift's code ran slower than thinjit's, unlike on every other machine; on the X2 Elite, pinned to a Prime core, the order is as elsewhere. The X Elite figure is likely an artifact of the run moving between cores, and is kept until it can be measured again.

## More

[design.md](design.md#measurements) has further measurements: earlier figures, and changes that were tried, with what they gained or cost.
