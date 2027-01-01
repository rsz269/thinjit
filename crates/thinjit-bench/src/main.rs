//! Run with cargo run --release -p thinjit-bench -- --help.
mod cases;

use cases::{CASES, Case, Registers, helper_addr, helper_sig, signature};
use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::{Duration, Instant};
use thinjit::{CallConv, CompiledFunction, Compiler, Function, FunctionBuilder, Module, Type::I64};

type Entry = thinjit::system_v!(extern "C" fn(*const i64, i64, *mut i64) -> i64);

// Cross the C ABI once per workload. The benchmark bodies and recursive
// calls use the internal convention. Only the body counts towards code size.
fn wrapper() -> Function {
    let mut f = Function::new("enter", signature().with_call_conv(CallConv::SystemV));
    let mut b = FunctionBuilder::new(&mut f);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let [ctx, n, regs] = *b.block_params(entry) else {
        unreachable!()
    };
    let addr = b.ins().load(I64, ctx, 8);
    let sig = b.import_signature(signature());
    let c = b.ins().call_indirect(sig, addr, &[ctx, n, regs]);
    let v = b.inst_results(c)[0];
    b.ins().return_(&[v]);
    b.finalize();
    f
}

struct Workload {
    case: Case,
    function: Function,
    module: Module,
    entry: Entry,
    target: i64,
    id: thinjit::FuncId,
    compiled: CompiledFunction,
}

impl Workload {
    fn new(case: Case, name: &str) -> Self {
        let mut m = Module::with_code_near(helper_addr());
        let helper = m.declare_extern("mix", helper_sig(), helper_addr());
        let f = case.build(name, helper);
        let id = m.declare_function(name, signature());
        let shim = wrapper();
        let start = m.declare_function("enter", shim.signature.clone());
        let compiled = m
            .define_function(id, &f)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let compiled = compiled.clone();
        m.define_function(start, &shim).unwrap();
        m.finalize().unwrap();
        let target = m.get_function(id).unwrap() as i64;
        // SAFETY: the C wrapper takes three machine words and returns i64.
        // The module owns both functions until after the last invocation.
        let entry =
            unsafe { std::mem::transmute::<*const u8, Entry>(m.get_function(start).unwrap()) };
        Self {
            case,
            function: f,
            module: m,
            entry,
            target,
            id,
            compiled,
        }
    }

    fn check(&self, n: i64, mut regs: Registers, poll: u8, limit: i64) {
        let mut expected = regs;
        let want = self.case.expected(n, &mut expected, poll, limit);
        let ctx = [std::ptr::from_ref(&poll) as i64, self.target, limit];
        // The timer reuses the register file. A second call must need no reset.
        for pass in 0..2 {
            let got = (self.entry)(ctx.as_ptr(), n, regs.as_mut_ptr());
            let key = (self.case, n, poll, limit, pass);
            assert_eq!((key, got), (key, want));
            for (i, (x, y)) in regs.into_iter().zip(expected).enumerate() {
                assert_eq!((key, i, x), (key, i, y));
            }
        }
    }

    fn validate(&self) {
        use Case::*;
        let input = self.case.input();
        for n in [0, 1, 7, self.case.count()] {
            self.check(n, input, 0, 128)
        }
        let mut bad = input;
        match self.case {
            Particles => {
                bad[10] = 0;
                self.check(7, bad, 0, 128)
            }
            Mixed | Collatz | Poll | PollLast | FloatExit | FloatMiddle => {
                self.check(7, bad, 1, 128)
            }
            Tagged | Region | Large => {
                bad[10] = 1;
                self.check(7, bad, 0, 128);
                bad[8] = i64::MAX - 1;
                bad[9] = 2;
                self.check(7, bad, 0, 128);
            }
            Fields => {
                bad[3] = 0;
                self.check(7, bad, 0, 128)
            }
            Resume => {
                bad[1] = 1;
                self.check(7, bad, 0, 128)
            }
            Indexed => self.check(7, bad, 0, 3),
            _ => {}
        }
    }

    fn execute(&self) -> impl FnMut() + '_ {
        let mut regs = self.case.input();
        let n = self.case.count();
        let poll = 0u8;
        // The context points into this closure, so form its address after
        // the closure has moved to its final location.
        move || {
            let ctx = [std::ptr::from_ref(&poll) as i64, self.target, 128];
            black_box((self.entry)(ctx.as_ptr(), n, regs.as_mut_ptr()));
        }
    }

    fn compile(&self) -> impl FnMut() + '_ {
        let mut compiler = Compiler::new();
        compiler.set_verify(false);
        compiler.set_near_calls(self.module.near_calls());
        let mut out = CompiledFunction::default();
        move || {
            compiler
                .compile_into(black_box(&self.function), &mut out)
                .unwrap();
            black_box(out.code());
        }
    }

    fn measure(&mut self, samples: usize) -> ResultRow {
        let compile = median(samples, self.compile());
        let run = median(samples, self.execute());
        // Finalize each definition like the host. A module keeps all previous
        // versions alive, so bound the number of pages, unlike compile_into.
        self.module.set_verify(false);
        let mut times = Vec::new();
        for _ in 0..samples {
            let start = Instant::now();
            for _ in 0..8 {
                self.module
                    .define_function(self.id, &self.function)
                    .unwrap();
                self.module.finalize().unwrap();
            }
            times.push(start.elapsed());
        }
        times.sort_unstable();
        let ready = times[samples / 2].as_secs_f64() * 1e9 / 8.;
        ResultRow {
            name: self.function.name.clone(),
            count: self.case.count(),
            ir: self.function.num_insts(),
            bytes: self.compiled.size(),
            frame: self.compiled.frame_size(),
            compile,
            ready,
            run,
        }
    }
}

// Calibrate once. Keep the same batch size for all samples of an operation.
fn median(samples: usize, mut op: impl FnMut()) -> f64 {
    let mut batch = 1;
    let mut time = |batch| {
        let start = Instant::now();
        for _ in 0..batch {
            op()
        }
        start.elapsed()
    };
    while time(batch) < Duration::from_millis(2) {
        batch *= 2
    }
    let mut times: Vec<_> = (0..samples).map(|_| time(batch)).collect();
    times.sort_unstable();
    times[samples / 2].as_secs_f64() * 1e9 / f64::from(batch)
}

struct ResultRow {
    name: String,
    count: i64,
    ir: usize,
    bytes: usize,
    frame: u32,
    compile: f64,
    ready: f64,
    run: f64,
}

const HELP: &str = "Usage: thinjit-bench [OPTIONS] [NAME ...]
No names selects every case. Names are exact.
  --list            List workloads
  --check           Verify and run the Rust checks without timing
  --ir              Print the selected IR
  --code FILE       Write one installed body as raw bytes for disassembly
  --repeat N        Execute N calls per case for perf
  --compile-repeat N  Compile each body N times for perf
  --samples N       Odd sample count, 1..99 (default 7)
  --save FILE       Save timings in CSV
  --baseline FILE   Show ratios to a saved run (lower is better)";

const HEADER: &str = "case,count,ir,bytes,frame,compile_ns,ready_ns,run_ns";

fn baseline(text: &str) -> Result<BTreeMap<String, [f64; 3]>, String> {
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) {
        return Err("unrecognized baseline header".into());
    }
    let mut rows = BTreeMap::new();
    for line in lines {
        let fields: Vec<_> = line.split(',').collect();
        let [name, count, ir, _, _, compile, ready, run] = fields[..] else {
            return Err(format!("invalid row {line}"));
        };
        let key = format!("{name},{count},{ir}");
        let mut times = [0.; 3];
        for (t, s) in times.iter_mut().zip([compile, ready, run]) {
            *t = s
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.)
                .ok_or_else(|| format!("invalid time {s}"))?;
        }
        if rows.insert(key, times).is_some() {
            return Err(format!("duplicate baseline for {name}"));
        }
    }
    Ok(rows)
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut names = Vec::new();
    let mut samples = 7;
    let mut save = None;
    let mut before = None;
    let mut mode = None;
    let mut repeat = 0;
    let mut code = None;
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("missing value for {arg}"))
        };
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--save" => save = Some(value()?),
            "--baseline" => {
                before = Some(std::fs::read_to_string(value()?).map_err(|e| e.to_string())?)
            }
            "--samples" => {
                samples = value()?
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n <= 99 && *n % 2 == 1)
                    .ok_or("expected an odd sample count from 1 to 99")?
            }
            "--list" | "--ir" | "--check" | "--repeat" | "--compile-repeat" | "--code" => {
                if mode.is_some() {
                    return Err("select one mode".into());
                }
                if arg == "--code" {
                    code = Some(value()?);
                }
                if arg == "--repeat" || arg == "--compile-repeat" {
                    repeat = value()?
                        .parse::<usize>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or("expected a positive repeat count")?
                }
                mode = Some(arg);
            }
            _ if CASES.iter().any(|&(_, name, _)| name == arg) => names.push(arg),
            _ => return Err(format!("unknown option or case {arg}\n{HELP}")),
        }
    }
    if code.is_some() && names.len() != 1 {
        return Err("--code requires exactly one case".into());
    }
    let old = before.as_deref().map(baseline).transpose()?;
    if mode.is_some() && (save.is_some() || old.is_some()) {
        return Err("saving and comparing require a timed run".into());
    }
    if cfg!(debug_assertions) && mode.is_none() {
        eprintln!("Warning: debug build. Use --release for timings.")
    }
    let mut csv = format!("{HEADER}\n");
    let mut ratios = [0.; 3];
    let mut current = [0.; 2];
    let mut saved = [0.; 2];
    let mut n = 0;
    if mode.is_none() {
        print!(
            "{:16} {:>6} {:>6} {:>6} {:>10} {:>10} {:>10} {:>10}",
            "case", "IR", "bytes", "frame", "ns/IR", "compile µs", "ready µs", "run µs"
        );
        if old.is_some() {
            print!("    compile    ready      run")
        }
        println!();
    }
    for &(case, name, desc) in CASES {
        if !names.is_empty() && !names.iter().any(|s| s == name) {
            continue;
        }
        if mode.as_deref() == Some("--list") {
            println!("{name:16} {desc}");
            continue;
        }
        let mut w = Workload::new(case, name);
        w.validate();
        match mode.as_deref() {
            Some("--code") => {
                let bytes = w.module.relocated(&w.compiled, w.target as usize);
                std::fs::write(code.as_ref().unwrap(), bytes).map_err(|e| e.to_string())?;
                for (start, end) in w.compiled.data_ranges() {
                    println!("jump table {start:#x}..{end:#x}");
                }
            }
            Some("--check") => println!("{name} ok"),
            Some("--ir") => println!("{}", w.function),
            Some("--compile-repeat") => {
                let mut compile = w.compile();
                for _ in 0..repeat {
                    compile()
                }
                println!("{name} {repeat} compilations");
            }
            Some("--repeat") => {
                let mut run = w.execute();
                for _ in 0..repeat {
                    run()
                }
                println!("{name} {repeat} calls");
            }
            _ => {
                let r = w.measure(samples);
                let key = format!("{},{},{}", r.name, r.count, r.ir);
                csv.push_str(&format!(
                    "{key},{},{},{:.3},{:.3},{:.3}\n",
                    r.bytes, r.frame, r.compile, r.ready, r.run
                ));
                print!(
                    "{name:16} {:6} {:6} {:6} {:10.2} {:10.3} {:10.3} {:10.3}",
                    r.ir,
                    r.bytes,
                    r.frame,
                    r.compile / r.ir as f64,
                    r.compile / 1000.,
                    r.ready / 1000.,
                    r.run / 1000.
                );
                if let Some(old) = &old {
                    let times = old
                        .get(key.as_str())
                        .ok_or_else(|| format!("no matching baseline for {key}"))?;
                    for ((sum, t), base) in ratios
                        .iter_mut()
                        .zip([r.compile, r.ready, r.run])
                        .zip(times)
                    {
                        let ratio = t / base;
                        *sum += ratio.ln();
                        print!(" {ratio:8.3}x");
                    }
                    current[0] += r.compile;
                    current[1] += r.ready;
                    saved[0] += times[0];
                    saved[1] += times[1];
                    n += 1;
                }
                println!();
            }
        }
    }
    if n > 0 {
        let [compile, ready, run] = ratios.map(|v| (v / f64::from(n)).exp());
        println!(
            "Geometric mean over {n} cases    compile {compile:.3}x    ready {ready:.3}x    run {run:.3}x"
        );
        let compile = current[0] / saved[0];
        let ready = current[1] / saved[1];
        println!("Ratio of summed times          compile {compile:.3}x    ready {ready:.3}x");
        if compile > 2. || ready > 2. {
            eprintln!(
                "Over 2x on this selection. Repeat and check the full compilation workloads."
            );
        }
    }
    if let Some(path) = save {
        std::fs::write(path, csv).map_err(|e| e.to_string())?
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn workloads_match_rust() {
        for &(case, name, _) in CASES {
            Workload::new(case, name).validate();
        }
    }
    #[test]
    fn baseline_checks_shape_and_timings() {
        let line = "poll,8192,14,82,48,100,200,300";
        let csv = format!("{HEADER}\n{line}\n");
        assert_eq!(baseline(&csv).unwrap()["poll,8192,14"], [100., 200., 300.]);
        assert!(baseline(&format!("{csv}{line}")).is_err());
        assert!(baseline(&csv.replace("300", "NaN")).is_err());
    }
}
