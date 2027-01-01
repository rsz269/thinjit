# Guidelines for agents working on thinjit

thinjit is a JIT compiler built for compilation speed, from its own low-level SSA IR to x86-64 and AArch64, with Cranelift as the baseline. [docs/design.md](docs/design.md) describes the design: how it works and why, the optimizations each backend makes, those tried and not kept, and what is missing. It holds no measurements and no history of changes: those go in [docs/benchmarks.md](docs/benchmarks.md) and in commit messages. Keep both current: update design.md when the design or the list of optimizations changes, and benchmarks.md after a change that affects speed.

Read AGENTS_internal.md for additional guidelines.

## Building and testing

```sh
cargo build
cargo test                       # unit, end-to-end, and the differential test against Cranelift
cargo clippy --all-targets       # must be clean
cargo fmt                        # always, before committing
THINJIT_DIFF_CASES=20000 cargo test --release -p thinjit-ref --test differential
THINJIT_PAIR_ROUNDS=300 cargo test --release -p thinjit-ref --test pairs
THINJIT_MEMORY_CASES=1000000 cargo test --release -p thinjit-ref --test memory
cargo run --release -p thinjit-ref --bin compare
```

- Every new instruction gets a test in `crates/thinjit/tests/run.rs` that runs it against Rust's own semantics, edge cases included. It is also added to the random generator (`crates/thinjit-ref/src/generate.rs`), the test of pairs (`crates/thinjit-ref/tests/pairs.rs`) and the Cranelift translation (`crates/thinjit-ref/src/lib.rs`), so the differential test covers it.
- When a change to code generation passes, run the differential test with 20,000 cases, the test of pairs with 300 rounds and the test of memory with 1,000,000 cases before committing. When it should have caught a bug and did not, make the generator reach that case.
- In tests, put the identifying inputs into the compared value (`assert_eq!((x, y, got), (x, y, want))`) rather than into a message.

## Writing code

- Compile speed is the point. Before claiming a speed-up or accepting a slow-down, measure it with `compare` in a release build and quote the numbers. Avoid allocation per instruction: reuse buffers across functions (`Codegen`, `Function::clear`).
- Something not supported yet must fail with `Error::Unsupported` and a plain message ("… is not supported yet"), never be miscompiled or silently approximated.
- The IR's semantics match Cranelift's wherever both have an instruction, so the differential test can compare them. Any deliberate difference is documented on the instruction (`ir.rs`) and in `docs/design.md`.
- `crates/thinjit` depends only on `libc` on Unix (no dependencies on Windows). Do not add dependencies without a reason you can state. Cranelift is for `thinjit-ref` only.
- `unsafe` code lives in `module.rs` (executable memory) and `unwind.rs` (Windows unwind tables), and in tests and tools that call compiled code. Every `unsafe` block gets a `SAFETY:` comment.
- Rust edition 2024.

## Writing documents

Plain, direct English: short sentences, concrete examples, no marketing tone. Date entries (YYYY-MM-DD). Mark proposals and open questions as such. Keep the README free of internal terms such as "tier 0".

## Git

- `master` is the main branch. Commit messages: a short summary line, then what changed and why.
- Never put session IDs or session links in commit messages or anything pushed to a remote. A `Co-Authored-By` line is fine.
