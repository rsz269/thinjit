# Benchmarks

How thinjit's speed is measured against Cranelift's, on which machines, and the results. Measured 2026-12-13 on the master branch.

## What is measured

**Compile time and code quality on random functions.** `cargo run --release -p thinjit-ref --bin compare` makes random functions with the generator of the differential test (`crates/thinjit-ref/src/generate.rs`): 2000 small, 200 medium and 10 large ones. It compiles them with thinjit, with thinjit and the verifier, and with Cranelift at `opt_level` `none` and `speed`, best of 5, and reports the time per IR instruction and the code size. It then calls every compiled function once per input and times that, best of 5. The functions are random, so their run time measures register allocation and instruction selection rather than anything a real program would do.

**A real JIT.** A bytecode VM for a Python-like language (not part of this repository) can compile its hot functions with either thinjit or Cranelift's `speed`. Its 65 benchmarks are small programs, each running well under a second: object-heavy code, closures, generators, strings, exceptions, numeric loops, recursion. The figure is Cranelift's time ÷ thinjit's, compiling included, so above 1 means thinjit is faster; the summary is the geometric mean.

## How

- Every program was built for the machine's CPU (`-C target-cpu=…`), except on Windows, where the builds are generic; on Axion that made no measurable difference.
- Everything ran pinned to one core: one P-core on the i7, one Prime core on the Snapdragon X2 Elite, one vCPU on the Google Cloud VMs. On the Snapdragon X Elite `compare` was not pinned (see below).
- Time is counted in cycles with the hardware counters where the machine has them (user mode, `perf_event_open`), otherwise by the wall clock.
- The VM's benchmarks ran with each backend alternating, the best run kept: 3 runs each on the i7 and the Cortex-A76, 5 on the Google Cloud machines, 7 on the Snapdragons. The outputs of the two backends were compared on every run.
- On all but the Cortex-A76 and Axion the VM's figures are the mean of two such series, which differed by 1.3% (i7), 0.1% (EPYC), 0.2% (Xeon), 0.6% (X Elite) and 1.1% (X2 Elite) in the geometric mean.
- On the Google Cloud x86-64 machines and the Snapdragons `compare` ran three times; ranges are given where the runs differ.

## Results by machine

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

On the Snapdragon X Elite, `compare` was not pinned to a core, and Cranelift's code ran slower than thinjit's, unlike on every other machine; on the X2 Elite, pinned to a Prime core, the order is as elsewhere. The X Elite figure is likely an artifact of the run moving between cores, and is kept until it can be measured again.

## The VM's benchmarks, one by one

Cranelift's time ÷ thinjit's: above 1, thinjit is faster.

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

## More

[design.md](design.md#measurements) has further measurements: earlier figures, and changes that were tried, with what they gained or cost.
