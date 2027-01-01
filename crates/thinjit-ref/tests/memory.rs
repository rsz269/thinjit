//! Chains of loads and stores through addresses that may be the same: the code
//! generator lets a load take a value the function has just stored or loaded,
//! which must hold over jumps and branches, and not where a loop comes back,
//! a call or another address may have written there. Each random function must
//! give what Cranelift's does, and leave the same in memory.
//!
//! `THINJIT_MEMORY_CASES` sets how many there are (default 20000, or 2000
//! with debug checks).

use thinjit::ir::AtomicRmwOp;
use thinjit::{
    Block, FuncId, Function, FunctionBuilder, IntCC, Module, Signature, StackSlot,
    Type::{self, *},
    Value,
};
use thinjit_ref::Reference;
use thinjit_ref::generate::Rng;

type F = thinjit::system_v!(extern "C" fn(i64, i64) -> i64);

/// The caller's words. The last is their own address.
const WORDS: usize = 10;

fn signature() -> Signature {
    Signature::new(&[I64, I64], &[I64])
}

thinjit::system_v! {
    /// Writes the word at `at`, and gives what was there.
    extern "C" fn swap(at: i64, x: i64) -> i64 {
        // SAFETY: the functions below pass the address of one of the caller's words
        // or of their own slot.
        unsafe { std::ptr::replace(at as *mut i64, x) }
    }
}

struct Gen<'a, 'b> {
    b: &'a mut FunctionBuilder<'b>,
    rng: &'a mut Rng,
    /// The address of the words, and the function's other argument.
    words: Value,
    x: Value,
    swap: FuncId,
    /// Variables that hold an address: the second one's own address is taken.
    pointers: [StackSlot; 2],
    /// Four words of the function's own, and a variable with a number.
    own: StackSlot,
    number: StackSlot,
    ints: Vec<Value>,
    doubles: Vec<Value>,
    /// Addresses already made, to use again.
    made: Vec<Value>,
    /// Blocks to put at the end, and where they go on.
    far: Vec<(Block, Block)>,
    /// A loop's head, while in the loop.
    head: Option<Block>,
}

impl Gen<'_, '_> {
    /// An address with four words after it.
    fn address(&mut self) -> Value {
        let v = match self.rng.below(10) {
            0 | 1 => self.words,
            2 => self.b.ins().iadd_imm(self.words, 8),
            // The same, read from memory.
            3 => self.b.ins().load(I64, self.words, 8 * (WORDS as i32 - 1)),
            4..=6 => self.b.ins().stack_load(I64, self.pointers[0], 0),
            7 => self.b.ins().stack_load(I64, self.pointers[1], 0),
            8 => self.b.ins().stack_addr(self.own, 0),
            _ => match self.made.last() {
                Some(_) => self.rng.pick(&self.made),
                None => self.words,
            },
        };
        self.made.push(v);
        v
    }

    fn offset(&mut self, ty: Type) -> i32 {
        let k = self.rng.below(3) as i32 * 8;
        // Over two words, at times, or a part of one.
        match ty.bytes() {
            8 if self.rng.below(8) == 0 => k + 4,
            n if n < 8 && self.rng.below(2) == 0 => k + 4,
            _ => k,
        }
    }

    fn int(&mut self) -> Value {
        match self.rng.below(4) {
            0 => self.x,
            1 => {
                let c = self.rng.pick(&[0, 1, -1, 77, 1 << 40, i64::MIN]);
                self.b.ins().iconst(I64, c)
            }
            _ => self.rng.pick(&self.ints),
        }
    }

    fn step(&mut self) {
        let what = self.rng.below(24);
        self.step_of(what);
    }

    /// One of the kinds of step, the last of which go on in another block.
    fn step_of(&mut self, what: usize) {
        match what {
            0..=4 => {
                let at = self.address();
                let off = self.offset(I64);
                let v = self.int();
                self.b.ins().store(v, at, off);
            }
            5 => {
                let at = self.address();
                let off = self.offset(F64);
                let v = self.rng.pick(&self.doubles);
                self.b.ins().store(v, at, off);
            }
            6 => {
                let at = self.address();
                let off = self.offset(I32);
                let v = self.int();
                match self.rng.below(3) {
                    0 => self.b.ins().istore32(v, at, off),
                    1 => self.b.ins().istore16(v, at, off),
                    _ => self.b.ins().istore8(v, at, off),
                };
            }
            7..=12 => {
                let at = self.address();
                let off = self.offset(I64);
                let v = self.b.ins().load_notrap(I64, at, off);
                self.ints.push(v);
            }
            13 => {
                let at = self.address();
                let off = self.offset(F64);
                let v = self.b.ins().load(F64, at, off);
                self.doubles.push(v);
            }
            14 => {
                let at = self.address();
                let off = self.offset(I32);
                let v = match self.rng.below(6) {
                    0 => self.b.ins().uload32(I64, at, off),
                    1 => self.b.ins().sload32(I64, at, off),
                    2 => self.b.ins().uload16(I64, at, off),
                    3 => self.b.ins().sload16(I64, at, off),
                    4 => self.b.ins().uload8(I64, at, off),
                    _ => self.b.ins().sload8(I64, at, off),
                };
                self.ints.push(v);
            }
            // A variable that holds an address gets another.
            15 | 16 => {
                let k = 8 * self.rng.below(3) as i64;
                let v = match self.rng.below(4) {
                    0 => self.b.ins().stack_addr(self.own, k as i32),
                    _ => self.b.ins().iadd_imm(self.words, k),
                };
                match self.rng.below(3) {
                    0 => {
                        let at = self.b.ins().stack_addr(self.pointers[1], 0);
                        self.b.ins().store(v, at, 0);
                    }
                    n => {
                        let slot = self.pointers[n - 1];
                        self.b.ins().stack_store(v, slot, 0);
                    }
                }
            }
            17 => {
                let v = self.int();
                match self.rng.below(2) {
                    0 => self.b.ins().stack_store(v, self.number, 0),
                    _ => {
                        let k = 8 * self.rng.below(4) as i32;
                        self.b.ins().stack_store(v, self.own, k)
                    }
                };
            }
            18 => {
                let v = match self.rng.below(2) {
                    0 => self.b.ins().stack_load(I64, self.number, 0),
                    _ => self.b.ins().stack_load(I64, self.own, 8),
                };
                self.ints.push(v);
            }
            19 => {
                let at = self.address();
                let v = self.int();
                let r = match self.rng.below(5) {
                    0 => {
                        let f = self.b.import_function(self.swap, signature());
                        let call = self.b.ins().call(f, &[at, v]);
                        self.b.inst_results(call)[0]
                    }
                    1 => self.b.ins().atomic_rmw(AtomicRmwOp::Add, at, v),
                    2 => {
                        let was = self.b.ins().load(I64, at, 0);
                        self.b.ins().atomic_cas(at, was, v)
                    }
                    3 => {
                        self.b.ins().store(v, at, 0);
                        match self.rng.below(2) {
                            0 => self.b.ins().fence(),
                            _ => self.b.ins().compiler_fence(),
                        };
                        self.b.ins().load(I64, at, 0)
                    }
                    _ => {
                        self.b.ins().atomic_store(v, at);
                        self.b.ins().atomic_load(I64, at)
                    }
                };
                self.ints.push(r);
            }
            _ => self.gap(),
        }
    }

    /// Goes on in another block.
    fn gap(&mut self) {
        let next = self.b.create_block();
        match self.rng.below(10) {
            0..=2 => {
                self.b.ins().jump(next, &[]);
            }
            // A `try_call` of the function that writes memory, and some steps
            // in the block it returns to, laid out next. Its landing pad,
            // never reached, goes on to the block after.
            9 => {
                let ok = self.b.create_block();
                let r = self.b.append_block_param(ok, I64);
                let pad = self.b.create_block();
                let at = self.address();
                let v = self.int();
                let f = self.b.import_function(self.swap, signature());
                self.b.ins().try_call(f, &[at, v], ok, &[], pad, &[]);
                self.far.push((pad, next));
                self.b.switch_to_block(ok);
                // (What is made here does not reach the block after.)
                let (n, d, m) = (self.ints.len(), self.doubles.len(), self.made.len());
                self.ints.push(r);
                for _ in 0..1 + self.rng.below(4) {
                    let what = self.rng.below(20);
                    self.step_of(what);
                }
                self.ints.truncate(n);
                self.doubles.truncate(d);
                self.made.truncate(m);
                self.b.ins().jump(next, &[]);
            }
            // After some steps that a branch may go past.
            8 => {
                let inside = self.b.create_block();
                let c = self.int();
                match self.rng.below(2) {
                    0 => self.b.ins().brif(c, inside, &[], next, &[]),
                    _ => self.b.ins().brif(c, next, &[], inside, &[]),
                };
                self.b.switch_to_block(inside);
                // (What is made here does not reach the block after.)
                let (n, d, m) = (self.ints.len(), self.doubles.len(), self.made.len());
                for _ in 0..1 + self.rng.below(4) {
                    let what = self.rng.below(20);
                    self.step_of(what);
                }
                self.ints.truncate(n);
                self.doubles.truncate(d);
                self.made.truncate(m);
                self.b.ins().jump(next, &[]);
            }
            // By way of a block laid out at the end.
            3 => {
                let far = self.b.create_block();
                self.b.ins().jump(far, &[]);
                self.far.push((far, next));
            }
            // The other way writes memory and comes to the same block, or to
            // the one after it.
            n @ (4..=6) => {
                let far = self.b.create_block();
                let c = self.int();
                self.b.ins().brif(c, next, &[], far, &[]);
                let back = match n {
                    4 => next,
                    _ => {
                        self.b.switch_to_block(next);
                        for _ in 0..self.rng.below(4) {
                            // (What is made here does not reach the block after.)
                            let (n, d, m) = (self.ints.len(), self.doubles.len(), self.made.len());
                            let at = self.address();
                            let v = self.b.ins().load_notrap(I64, at, 8);
                            self.b.ins().store(v, at, 16);
                            self.ints.truncate(n);
                            self.doubles.truncate(d);
                            self.made.truncate(m);
                        }
                        let after = self.b.create_block();
                        self.b.ins().jump(after, &[]);
                        self.b.switch_to_block(after);
                        self.far.push((far, after));
                        return;
                    }
                };
                self.far.push((far, back));
            }
            _ if self.head.is_none() => {
                self.b.ins().jump(next, &[]);
                self.head = Some(next);
            }
            _ => {
                self.b.ins().jump(next, &[]);
            }
        }
        self.b.switch_to_block(next);
    }

    /// Ends the loop, if in one: a few rounds.
    fn close(&mut self, count: StackSlot) {
        if let Some(head) = self.head.take() {
            let n = self.b.ins().stack_load(I64, count, 0);
            let n = self.b.ins().iadd_imm(n, 1);
            self.b.ins().stack_store(n, count, 0);
            let more = self.b.ins().icmp_imm(IntCC::Slt, n, 3);
            let next = self.b.create_block();
            self.b.ins().brif(more, head, &[], next, &[]);
            self.b.switch_to_block(next);
            let zero = self.b.ins().iconst(I64, 0);
            self.b.ins().stack_store(zero, count, 0);
        }
    }
}

fn build(rng: &mut Rng, swap: FuncId, name: &str) -> Function {
    let mut f = Function::new(name, signature());
    let mut b = FunctionBuilder::new(&mut f);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let &[words, x] = b.block_params(entry) else {
        unreachable!()
    };
    let pointers = [(); 2].map(|()| b.create_stack_slot(8));
    let (own, number, count) = (
        b.create_stack_slot(64),
        b.create_stack_slot(8),
        b.create_stack_slot(8),
    );
    for p in pointers {
        b.ins().stack_store(words, p, 0);
    }
    for k in 0..8 {
        b.ins().stack_store(x, own, 8 * k);
    }
    let zero = b.ins().iconst(I64, 0);
    b.ins().stack_store(zero, number, 0);
    b.ins().stack_store(zero, count, 0);
    let d = b.ins().f64const(2.5);
    let mut g = Gen {
        b: &mut b,
        rng,
        words,
        x,
        swap,
        pointers,
        own,
        number,
        ints: vec![x],
        doubles: vec![d],
        made: Vec::new(),
        far: Vec::new(),
        head: None,
    };
    for _ in 0..8 + g.rng.below(30) {
        g.step();
        if g.rng.below(12) == 0 {
            g.close(count);
        }
    }
    g.close(count);
    // All that was read counts, so some of it is needed for long.
    let mut r = x;
    for v in std::mem::take(&mut g.ints) {
        r = g.b.ins().imul_imm(r, 31);
        r = g.b.ins().bxor(r, v);
    }
    for v in std::mem::take(&mut g.doubles) {
        let v = g.b.ins().bitcast(I64, v);
        r = g.b.ins().iadd(r, v);
    }
    g.b.ins().return_(&[r]);
    for (far, back) in std::mem::take(&mut g.far) {
        g.b.switch_to_block(far);
        for _ in 0..1 + g.rng.below(3) {
            let k = 8 * g.rng.below(4) as i32;
            let v = match g.rng.below(2) {
                0 => x,
                _ => g.b.ins().load(I64, words, k),
            };
            let k = 8 * g.rng.below(4) as i32;
            g.b.ins().store(v, words, k);
        }
        if g.rng.below(3) == 0 {
            let p = g.b.ins().iadd_imm(words, 8);
            g.b.ins().stack_store(p, pointers[0], 0);
        }
        g.b.ins().jump(back, &[]);
    }
    b.finalize();
    f
}

fn run(seed: u64, cases: usize) {
    let at = swap as *const () as *const u8;
    let mut ours = Module::new();
    let mut theirs = Reference::new("none", &[("swap", at)]);
    let h = ours.declare_extern("swap", signature(), at);
    theirs.declare_extern("swap", &signature());
    let mut rng = Rng::new(seed);
    let mut funcs = Vec::new();
    for n in 0..cases {
        let name = format!("m{n}");
        let f = build(&mut rng, h, &name);
        let id = ours.declare_function(&name, signature());
        let other = theirs.declare_function(&name, &signature());
        ours.define_function(id, &f)
            .unwrap_or_else(|e| panic!("{e}\n{f}"));
        theirs.define(other, &f);
        funcs.push((id, other, f));
    }
    ours.finalize().unwrap();
    theirs.finalize();
    for (id, other, f) in &funcs {
        // SAFETY: both have the signature `F`, and read and write only the
        // words they get the address of.
        let (a, b): (F, F) = unsafe {
            (
                std::mem::transmute::<*const u8, F>(ours.get_function(*id).unwrap()),
                std::mem::transmute::<*const u8, F>(theirs.get(*other)),
            )
        };
        for x in [0, 1, -3, 0x3ff8_0000_0000_0000, rng.int()] {
            // The same memory for both, as its address is in it.
            let mut words = [0i64; WORDS];
            let at = words.as_mut_ptr();
            let go = |f: F| {
                // SAFETY: `at` is the address of `words`, which outlives this
                // and is used through it only.
                unsafe {
                    for k in 0..WORDS {
                        at.add(k).write(1000 + k as i64);
                    }
                    at.add(WORDS - 1).write(at as i64);
                    let r = f(at as i64, x);
                    (r, at.cast::<[i64; WORDS]>().read())
                }
            };
            let (got, want) = (go(a), go(b));
            assert_eq!(got, want, "seed {seed}, x {x:#x}\n{f}");
        }
    }
}

#[test]
fn memory_is_what_cranelift_makes_it() {
    // One module alone, to look into a failure.
    if let Ok(seed) = std::env::var("THINJIT_MEMORY_SEED") {
        return run(seed.parse().unwrap(), 250);
    }
    let cases: usize = std::env::var("THINJIT_MEMORY_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(if cfg!(debug_assertions) { 2000 } else { 20000 });
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    std::thread::scope(|s| {
        let parts: Vec<_> = (0..threads)
            .map(|t| {
                s.spawn(move || {
                    // Modules of a few hundred functions.
                    for part in 0..cases.div_ceil(threads).div_ceil(250) {
                        run((t + part * threads) as u64, 250);
                    }
                })
            })
            .collect();
        for p in parts {
            p.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
        }
    });
}
