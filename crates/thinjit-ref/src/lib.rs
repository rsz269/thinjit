//! Development only: thinjit's IR translated to Cranelift and compiled with
//! `cranelift-jit`, for two uses:
//!
//! - differential tests: the same function compiled by both must compute the
//!   same results (`tests/differential.rs`);
//! - the baseline: thinjit's compile speed and code against Cranelift's
//!   (`src/bin/compare.rs`).
//!
//! `generate` makes random valid functions for both.

pub mod generate;

use cranelift_codegen::ir::condcodes::{FloatCC as CFloat, IntCC as CInt};
use cranelift_codegen::ir::{
    self as cl, AbiParam, BlockArg, InstBuilder, MemFlagsData, StackSlotData, StackSlotKind,
    TrapCode, types,
};
use cranelift_codegen::ir::{AtomicRmwOp as CAtomic, JumpTableData};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId as ClFuncId, Linkage, Module};
use thinjit::ir::{AtomicRmwOp, BinaryOp, ConvertOp, InstData, OverflowOp, TryDestsData, UnaryOp};
use thinjit::{FloatCC, Function, IntCC, Signature, Type};

/// A Cranelift JIT module that mirrors a thinjit module's declarations: declare
/// the same functions in the same order, so their ids match.
pub struct Reference {
    module: JITModule,
    ctx: cranelift_codegen::Context,
    fctx: FunctionBuilderContext,
    ids: Vec<ClFuncId>,
    /// For each of `ids`, whether a `try_call` of it lands at its pad when the
    /// result is a multiple of 4 (`declare_raising_extern`).
    raising: Vec<bool>,
    externs: Vec<(String, usize)>,
    /// Whether indirect calls are of the generator's helpers
    /// ([`Reference::indirect_calls_as_given`]).
    helpers: bool,
}

fn cl_type(t: Type) -> cl::Type {
    match t {
        Type::I8 => types::I8,
        Type::I16 => types::I16,
        Type::I32 => types::I32,
        Type::I64 => types::I64,
        Type::F64 => types::F64,
    }
}

impl Reference {
    /// `opt_level` is Cranelift's: `none`, `speed` or `speed_and_size`. External
    /// functions must be named here, before the module exists.
    pub fn new(opt_level: &str, externs: &[(&str, *const u8)]) -> Reference {
        Reference::with_regalloc(opt_level, "backtracking", externs)
    }

    /// As [`Reference::new`], with Cranelift's register allocator chosen:
    /// `backtracking` (its default) or `single_pass`, which compiles faster and
    /// makes slower code.
    pub fn with_regalloc(
        opt_level: &str,
        regalloc: &str,
        externs: &[(&str, *const u8)],
    ) -> Reference {
        let mut flags = settings::builder();
        flags.set("opt_level", opt_level).unwrap();
        flags.set("regalloc_algorithm", regalloc).unwrap();
        // As a JIT embedding Cranelift typically sets them. THINJIT_REF_VERIFY=1
        // turns Cranelift's verifier on, to check the translation; the
        // measurements leave it off.
        let verify = std::env::var_os("THINJIT_REF_VERIFY").is_some();
        flags
            .set("enable_verifier", if verify { "true" } else { "false" })
            .unwrap();
        flags.set("preserve_frame_pointers", "true").unwrap();
        let isa = cranelift_native::builder()
            .unwrap()
            .finish(settings::Flags::new(flags))
            .unwrap();
        let mut jb = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
        for &(name, addr) in externs {
            jb.symbol(name, addr);
        }
        let module = JITModule::new(jb);
        let ctx = module.make_context();
        Reference {
            module,
            ctx,
            fctx: FunctionBuilderContext::new(),
            ids: Vec::new(),
            raising: Vec::new(),
            externs: externs
                .iter()
                .map(|&(n, a)| (n.to_string(), a as usize))
                .collect(),
            helpers: true,
        }
    }

    /// Indirect calls go to the address the code has. Otherwise, in a
    /// convention other than `SystemV`, they are taken for calls of the
    /// generator's helpers, and go to the one for Cranelift's convention.
    pub fn indirect_calls_as_given(&mut self) {
        self.helpers = false;
    }

    fn signature(&self, sig: &Signature) -> cl::Signature {
        let mut s = self.module.make_signature();
        if cfg!(all(target_arch = "x86_64", windows)) {
            // thinjit's convention there (`thinjit::system_v`), not Windows'.
            s.call_conv = cranelift_codegen::isa::CallConv::SystemV;
        }
        s.params
            .extend(sig.params.iter().map(|&t| AbiParam::new(cl_type(t))));
        s.returns
            .extend(sig.returns.iter().map(|&t| AbiParam::new(cl_type(t))));
        s
    }

    /// Declares a function; gives its number here, which `define` and `get`
    /// take (the same as thinjit's while both modules declare the same).
    pub fn declare_function(&mut self, name: &str, sig: &Signature) -> thinjit::FuncId {
        let s = self.signature(sig);
        self.ids.push(
            self.module
                .declare_function(name, Linkage::Local, &s)
                .unwrap(),
        );
        self.raising.push(false);
        thinjit::FuncId::from_index(self.ids.len() - 1)
    }

    /// An external function, which must be among those `new` was given.
    pub fn declare_extern(&mut self, name: &str, sig: &Signature) {
        assert!(
            self.externs.iter().any(|(n, _)| n == name),
            "{name} was not given to Reference::new"
        );
        let s = self.signature(sig);
        self.ids.push(
            self.module
                .declare_function(name, Linkage::Import, &s)
                .unwrap(),
        );
        self.raising.push(false);
    }

    /// `declare_extern`, of a function that thinjit's code calls in a raising
    /// form (`generate::declare_raising_helpers`): a `try_call` of it goes to
    /// the landing pad when the result is a multiple of 4.
    pub fn declare_raising_extern(&mut self, name: &str, sig: &Signature) {
        self.declare_extern(name, sig);
        *self.raising.last_mut().unwrap() = true;
    }

    /// Translates `func` and compiles it as function number `id`; gives the size
    /// of its code.
    pub fn define(&mut self, id: thinjit::FuncId, func: &Function) -> usize {
        self.define_entry(id, func, None)
    }

    /// `define`, of the function as entered at its entry numbered `entry`
    /// (`Function::add_entry`) if one is given: Cranelift has one entry a
    /// function, so each of thinjit's is a function of its own here, its entry
    /// block a jump to the block.
    pub fn define_entry(
        &mut self,
        id: thinjit::FuncId,
        func: &Function,
        entry: Option<usize>,
    ) -> usize {
        self.translate(func, entry);
        self.module
            .define_function(self.ids[id.index()], &mut self.ctx)
            .unwrap_or_else(|e| panic!("{e:?}\n{func}"));
        let size = self.ctx.compiled_code().unwrap().code_info().total_size as usize;
        self.module.clear_context(&mut self.ctx);
        size
    }

    /// Only translates `func` into Cranelift's IR, for measuring that alone.
    pub fn translate_only(&mut self, func: &Function) {
        self.translate(func, None);
        self.module.clear_context(&mut self.ctx);
    }

    pub fn finalize(&mut self) {
        self.module.finalize_definitions().unwrap();
    }

    pub fn get(&self, id: thinjit::FuncId) -> *const u8 {
        self.module.get_finalized_function(self.ids[id.index()])
    }

    /// Builds `func` in `self.ctx.func`, block by block in reverse
    /// postorder, which puts every definition before its uses; from its entry
    /// numbered `entry`, if one is given.
    fn translate(&mut self, func: &Function, entry: Option<usize>) {
        let (start, sig) = match entry {
            Some(n) => (func.entries()[n].0, &func.entries()[n].1),
            None => (func.layout()[0], &func.signature),
        };
        self.ctx.func.signature = self.signature(sig);
        let mut sigs = Vec::new();
        for n in 0..func.num_sig_refs() {
            sigs.push(self.signature(func.sig_ref(thinjit::SigRef::from_index(n))));
        }
        let mut b = FunctionBuilder::new(&mut self.ctx.func, &mut self.fctx);
        let blocks: Vec<cl::Block> = (0..func.num_blocks()).map(|_| b.create_block()).collect();
        let mut vals: Vec<Option<cl::Value>> = vec![None; func.num_values()];
        for &blk in func.layout() {
            for &p in func.block_params(blk) {
                vals[p.index()] =
                    Some(b.append_block_param(blocks[blk.index()], cl_type(func.value_type(p))));
            }
        }
        let slots: Vec<cl::StackSlot> = (0..func.num_stack_slots())
            .map(|n| {
                // (Zeroed 8 bytes at a time, below.)
                let size = func.stack_slot_size(thinjit::StackSlot::from_index(n));
                let size = size.next_multiple_of(8);
                b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, size, 3))
            })
            .collect();
        let mut frefs = Vec::new();
        for n in 0..func.num_func_refs() {
            let ext = func.func_ref(thinjit::FuncRef::from_index(n));
            frefs.push(
                self.module
                    .declare_func_in_func(self.ids[ext.id.index()], b.func),
            );
        }
        let srefs: Vec<cl::SigRef> = sigs.into_iter().map(|s| b.import_signature(s)).collect();
        let flags = MemFlagsData::new();
        let ptr = self.module.target_config().pointer_type();
        let v = |vals: &[Option<cl::Value>], x: thinjit::Value| {
            vals[x.index()]
                .unwrap_or_else(|| panic!("{x} is used before its definition in layout order"))
        };
        let list = |vals: &[Option<cl::Value>], l| {
            func.list(l).iter().map(|&x| v(vals, x)).collect::<Vec<_>>()
        };
        let bargs = |vals: &[Option<cl::Value>], l| {
            func.list(l)
                .iter()
                .map(|&x| BlockArg::Value(v(vals, x)))
                .collect::<Vec<_>>()
        };
        // An entry besides the first: a block of the signature's parameters,
        // the pinned one the value of the first entry's.
        let first = blocks[start.index()];
        let jump_in = entry.map(|_| {
            let jump_in = b.create_block();
            b.append_block_params_for_function_params(jump_in);
            let params = b.block_params(jump_in).to_vec();
            let mut args = Vec::new();
            for (n, &p) in params.iter().enumerate() {
                match func.pinned_params().iter().position(|&k| k == n) {
                    Some(k) => {
                        let pinned = func.pinned_values()[k].expect("a pinned parameter");
                        vals[pinned.index()] = Some(p)
                    }
                    None => args.push(BlockArg::Value(p)),
                }
            }
            (jump_in, args)
        });
        for blk in reverse_postorder(func, start) {
            if blk == start {
                let entry_block = jump_in.as_ref().map_or(first, |j| j.0);
                b.switch_to_block(entry_block);
                // Zeroed slots: Cranelift's are not, so zero them on entry.
                for &ss in func.zeroed_stack_slots() {
                    let zero = b.ins().iconst(types::I64, 0);
                    for k in (0..func.stack_slot_size(ss) as i32).step_by(8) {
                        b.ins().stack_store(ptr, zero, slots[ss.index()], k);
                    }
                }
                if let Some((_, args)) = &jump_in {
                    b.ins().jump(first, args);
                    b.switch_to_block(first);
                }
            } else {
                b.switch_to_block(blocks[blk.index()]);
            }
            for &inst in func.block_insts(blk) {
                let results: Vec<cl::Value> = match *func.inst(inst) {
                    InstData::Iconst { ty, imm } => {
                        let masked = if ty == Type::I64 {
                            imm
                        } else {
                            imm & ((1i64 << ty.bits()) - 1)
                        };
                        vec![b.ins().iconst(cl_type(ty), masked)]
                    }
                    InstData::F64const { bits } => vec![b.ins().f64const(f64::from_bits(bits))],
                    InstData::Unary { op, arg } => {
                        let x = v(&vals, arg);
                        vec![match op {
                            UnaryOp::Ineg => b.ins().ineg(x),
                            UnaryOp::Bnot => b.ins().bnot(x),
                            UnaryOp::Fneg => b.ins().fneg(x),
                            UnaryOp::Fabs => b.ins().fabs(x),
                            UnaryOp::Sqrt => b.ins().sqrt(x),
                            UnaryOp::Trunc => b.ins().trunc(x),
                            UnaryOp::Nearest => b.ins().nearest(x),
                            UnaryOp::Floor => b.ins().floor(x),
                            UnaryOp::Ceil => b.ins().ceil(x),
                        }]
                    }
                    InstData::Binary { op, args: [x, y] } => {
                        let (x, y) = (v(&vals, x), v(&vals, y));
                        let i = b.ins();
                        vec![match op {
                            BinaryOp::Iadd => i.iadd(x, y),
                            BinaryOp::Isub => i.isub(x, y),
                            BinaryOp::Imul => i.imul(x, y),
                            BinaryOp::Umulhi => i.umulhi(x, y),
                            BinaryOp::Sdiv => i.sdiv(x, y),
                            BinaryOp::Udiv => i.udiv(x, y),
                            BinaryOp::Srem => i.srem(x, y),
                            BinaryOp::Urem => i.urem(x, y),
                            BinaryOp::Band => i.band(x, y),
                            BinaryOp::Bor => i.bor(x, y),
                            BinaryOp::Bxor => i.bxor(x, y),
                            BinaryOp::Ishl => i.ishl(x, y),
                            BinaryOp::Sshr => i.sshr(x, y),
                            BinaryOp::Ushr => i.ushr(x, y),
                            BinaryOp::Rotr => i.rotr(x, y),
                            BinaryOp::Fadd => i.fadd(x, y),
                            BinaryOp::Fsub => i.fsub(x, y),
                            BinaryOp::Fmul => i.fmul(x, y),
                            BinaryOp::Fdiv => i.fdiv(x, y),
                        }]
                    }
                    InstData::Overflow { op, args: [x, y] } => {
                        let (x, y) = (v(&vals, x), v(&vals, y));
                        let (r, o) = match op {
                            OverflowOp::Sadd => b.ins().sadd_overflow(x, y),
                            OverflowOp::Ssub => b.ins().ssub_overflow(x, y),
                            OverflowOp::Smul => b.ins().smul_overflow(x, y),
                        };
                        vec![r, o]
                    }
                    InstData::Convert { op, ty, arg } => {
                        let (x, t) = (v(&vals, arg), cl_type(ty));
                        vec![match op {
                            ConvertOp::Uextend => b.ins().uextend(t, x),
                            ConvertOp::Sextend => b.ins().sextend(t, x),
                            ConvertOp::Ireduce => b.ins().ireduce(t, x),
                            ConvertOp::FcvtFromSint => b.ins().fcvt_from_sint(t, x),
                            ConvertOp::FcvtToSint => b.ins().fcvt_to_sint(t, x),
                            ConvertOp::Bitcast => b.ins().bitcast(t, flags, x),
                        }]
                    }
                    InstData::Icmp { cc, args: [x, y] } => {
                        vec![b.ins().icmp(int_cc(cc), v(&vals, x), v(&vals, y))]
                    }
                    InstData::Fcmp { cc, args: [x, y] } => {
                        vec![b.ins().fcmp(float_cc(cc), v(&vals, x), v(&vals, y))]
                    }
                    InstData::Select { cond, args: [x, y] } => {
                        vec![b.ins().select(v(&vals, cond), v(&vals, x), v(&vals, y))]
                    }
                    InstData::Load {
                        ty,
                        access,
                        signed,
                        notrap,
                        addr,
                        offset,
                    } => {
                        let (p, t) = (v(&vals, addr), cl_type(ty));
                        let flags = if notrap { flags.with_notrap() } else { flags };
                        vec![match (access, signed) {
                            _ if access == ty => b.ins().load(t, flags, p, offset),
                            (Type::I8, false) => b.ins().uload8(t, flags, p, offset),
                            (Type::I8, true) => b.ins().sload8(t, flags, p, offset),
                            (Type::I16, false) => b.ins().uload16(t, flags, p, offset),
                            (Type::I16, true) => b.ins().sload16(t, flags, p, offset),
                            (Type::I32, false) => b.ins().uload32(flags, p, offset),
                            (Type::I32, true) => b.ins().sload32(flags, p, offset),
                            _ => unreachable!("verified"),
                        }]
                    }
                    InstData::Store {
                        access,
                        value,
                        addr,
                        offset,
                    } => {
                        let (x, p) = (v(&vals, value), v(&vals, addr));
                        match access {
                            _ if access == func.value_type(value) => {
                                b.ins().store(flags, x, p, offset)
                            }
                            Type::I8 => b.ins().istore8(flags, x, p, offset),
                            Type::I16 => b.ins().istore16(flags, x, p, offset),
                            _ => b.ins().istore32(flags, x, p, offset),
                        };
                        vec![]
                    }
                    InstData::StackAddr { slot, offset } => {
                        vec![b.ins().stack_addr(types::I64, slots[slot.index()], offset)]
                    }
                    InstData::StackLoad { ty, slot, offset } => {
                        vec![
                            b.ins()
                                .stack_load(ptr, cl_type(ty), slots[slot.index()], offset),
                        ]
                    }
                    InstData::StackStore {
                        value,
                        slot,
                        offset,
                    } => {
                        b.ins()
                            .stack_store(ptr, v(&vals, value), slots[slot.index()], offset);
                        vec![]
                    }
                    InstData::Call { func: f, args } => {
                        let c = b.ins().call(frefs[f.index()], &list(&vals, args));
                        b.inst_results(c).to_vec()
                    }
                    InstData::CallIndirect { sig, callee, args } => {
                        let callee = v(&vals, callee);
                        // The helper's address for Cranelift's convention.
                        let callee = match func.sig_ref(sig).call_conv {
                            conv @ (thinjit::CallConv::Internal
                            | thinjit::CallConv::Pinned
                            | thinjit::CallConv::Win64)
                                if self.helpers =>
                            {
                                let more = generate::to_reference_helper(conv);
                                b.ins().iadd_imm_s(callee, more)
                            }
                            _ => callee,
                        };
                        let c =
                            b.ins()
                                .call_indirect(srefs[sig.index()], callee, &list(&vals, args));
                        b.inst_results(c).to_vec()
                    }
                    InstData::Jump { dest } => {
                        b.ins()
                            .jump(blocks[dest.block.index()], &bargs(&vals, dest.args));
                        vec![]
                    }
                    InstData::Brif {
                        cond,
                        then_dest,
                        else_dest,
                    } => {
                        let c = v(&vals, cond);
                        let (ta, ea) = (bargs(&vals, then_dest.args), bargs(&vals, else_dest.args));
                        b.ins().brif(
                            c,
                            blocks[then_dest.block.index()],
                            &ta,
                            blocks[else_dest.block.index()],
                            &ea,
                        );
                        vec![]
                    }
                    InstData::Return { args } => {
                        b.ins().return_(&list(&vals, args));
                        vec![]
                    }
                    InstData::Trap => {
                        b.ins().trap(TrapCode::user(1).unwrap());
                        vec![]
                    }
                    // (The generator makes no links.)
                    InstData::IsLinked { .. } => unimplemented!("links"),
                    InstData::GetFramePointer => vec![b.ins().get_frame_pointer(types::I64)],
                    InstData::GetStackPointer => vec![b.ins().get_stack_pointer(types::I64)],
                    InstData::AtomicLoad { ty, addr } => {
                        vec![b.ins().atomic_load(cl_type(ty), flags, v(&vals, addr))]
                    }
                    InstData::AtomicStore { value, addr } => {
                        b.ins().atomic_store(flags, v(&vals, value), v(&vals, addr));
                        vec![]
                    }
                    InstData::AtomicRmw { op, addr, value } => {
                        let op = match op {
                            AtomicRmwOp::Add => CAtomic::Add,
                            AtomicRmwOp::Sub => CAtomic::Sub,
                            AtomicRmwOp::And => CAtomic::And,
                            AtomicRmwOp::Or => CAtomic::Or,
                            AtomicRmwOp::Xor => CAtomic::Xor,
                            AtomicRmwOp::Xchg => CAtomic::Xchg,
                        };
                        let t = cl_type(func.value_type(value));
                        vec![
                            b.ins()
                                .atomic_rmw(t, flags, op, v(&vals, addr), v(&vals, value)),
                        ]
                    }
                    InstData::AtomicCas {
                        addr,
                        expected,
                        replacement,
                    } => vec![b.ins().atomic_cas(
                        flags,
                        v(&vals, addr),
                        v(&vals, expected),
                        v(&vals, replacement),
                    )],
                    // (Cranelift has none without code.)
                    InstData::Fence | InstData::CompilerFence => {
                        b.ins().fence();
                        vec![]
                    }
                    InstData::BrTable { index, table } => {
                        // Cranelift's index is an i32; ours is any unsigned integer. One
                        // past an i32 goes to the default, as the largest does.
                        let ty = func.value_type(index);
                        let mut x = v(&vals, index);
                        if ty == Type::I64 {
                            let most = b.ins().iconst(types::I64, 0xffff_ffff);
                            let x64 = b.ins().umin(x, most);
                            x = b.ins().ireduce(types::I32, x64);
                        } else if ty != Type::I32 {
                            x = b.ins().uextend(types::I32, x);
                        }
                        let jt = func.jump_table(table);
                        let mut call = |c: thinjit::ir::BlockCall| {
                            let args = bargs(&vals, c.args);
                            b.func.dfg.block_call(blocks[c.block.index()], &args)
                        };
                        let default = call(jt.default);
                        let targets: Vec<_> = jt.targets.iter().map(|&c| call(c)).collect();
                        let data = JumpTableData::new(default, &targets);
                        let jt = b.create_jump_table(data);
                        b.ins().br_table(x, jt);
                        vec![]
                    }
                    // A try_call is a call and a jump to its normal destination;
                    // of a raising function, a branch to the pad if the result
                    // is a multiple of 4 (`declare_raising_extern`).
                    InstData::TryCall {
                        func: f,
                        args,
                        dests,
                    } => {
                        let TryDestsData { normal, pad } = func.try_dests(dests);
                        let c = b.ins().call(frefs[f.index()], &list(&vals, args));
                        let results = b.inst_results(c).to_vec();
                        let mut a: Vec<BlockArg> =
                            results.iter().map(|&r| BlockArg::Value(r)).collect();
                        a.extend(bargs(&vals, normal.args));
                        if self.raising[func.func_ref(f).id.index()] {
                            let low = b.ins().band_imm_u(results[0], 3);
                            let pad_args = bargs(&vals, pad.args);
                            let (to, at) =
                                (blocks[normal.block.index()], blocks[pad.block.index()]);
                            b.ins().brif(low, to, &a, at, &pad_args);
                        } else {
                            b.ins().jump(blocks[normal.block.index()], &a);
                        }
                        vec![]
                    }
                    InstData::TryCallIndirect {
                        sig,
                        callee,
                        args,
                        dests,
                    } => {
                        let normal = func.try_dests(dests).normal;
                        let callee = v(&vals, callee);
                        // The helper's address for Cranelift's convention.
                        let callee = match func.sig_ref(sig).call_conv {
                            conv @ (thinjit::CallConv::Internal
                            | thinjit::CallConv::Pinned
                            | thinjit::CallConv::Win64)
                                if self.helpers =>
                            {
                                let more = generate::to_reference_helper(conv);
                                b.ins().iadd_imm_s(callee, more)
                            }
                            _ => callee,
                        };
                        let c =
                            b.ins()
                                .call_indirect(srefs[sig.index()], callee, &list(&vals, args));
                        let mut a: Vec<BlockArg> = b
                            .inst_results(c)
                            .iter()
                            .map(|&r| BlockArg::Value(r))
                            .collect();
                        a.extend(bargs(&vals, normal.args));
                        b.ins().jump(blocks[normal.block.index()], &a);
                        vec![]
                    }
                };
                for (&ours, theirs) in func.inst_results(inst).iter().zip(results) {
                    vals[ours.index()] = Some(theirs);
                }
            }
        }
        b.seal_all_blocks();
        b.finalize(self.module.target_config());
    }
}

fn int_cc(cc: IntCC) -> CInt {
    match cc {
        IntCC::Eq => CInt::Equal,
        IntCC::Ne => CInt::NotEqual,
        IntCC::Slt => CInt::SignedLessThan,
        IntCC::Sge => CInt::SignedGreaterThanOrEqual,
        IntCC::Sgt => CInt::SignedGreaterThan,
        IntCC::Sle => CInt::SignedLessThanOrEqual,
        IntCC::Ult => CInt::UnsignedLessThan,
        IntCC::Uge => CInt::UnsignedGreaterThanOrEqual,
        IntCC::Ugt => CInt::UnsignedGreaterThan,
        IntCC::Ule => CInt::UnsignedLessThanOrEqual,
    }
}

fn float_cc(cc: FloatCC) -> CFloat {
    match cc {
        FloatCC::Eq => CFloat::Equal,
        FloatCC::Ne => CFloat::NotEqual,
        FloatCC::Lt => CFloat::LessThan,
        FloatCC::Le => CFloat::LessThanOrEqual,
        FloatCC::Gt => CFloat::GreaterThan,
        FloatCC::Ge => CFloat::GreaterThanOrEqual,
        FloatCC::Ordered => CFloat::Ordered,
        FloatCC::Unordered => CFloat::Unordered,
    }
}

/// The blocks reachable from the entry, each after its dominators: reverse
/// postorder of a depth-first walk.
fn reverse_postorder(func: &Function, entry: thinjit::Block) -> Vec<thinjit::Block> {
    let mut seen = vec![false; func.num_blocks()];
    let mut post = Vec::new();
    // (block, its successors not yet walked)
    let mut stack = vec![(entry, successors(func, entry))];
    seen[entry.index()] = true;
    while let Some((blk, succs)) = stack.last_mut() {
        if let Some(s) = succs.pop() {
            if !seen[s.index()] {
                seen[s.index()] = true;
                let next = successors(func, s);
                stack.push((s, next));
            }
        } else {
            post.push(*blk);
            stack.pop();
        }
    }
    post.reverse();
    post
}

fn successors(func: &Function, blk: thinjit::Block) -> Vec<thinjit::Block> {
    let Some(&last) = func.block_insts(blk).last() else {
        return Vec::new();
    };
    match *func.inst(last) {
        InstData::Jump { dest } => vec![dest.block],
        InstData::Brif {
            then_dest,
            else_dest,
            ..
        } => vec![then_dest.block, else_dest.block],
        InstData::BrTable { table, .. } => {
            let t = func.jump_table(table);
            std::iter::once(t.default.block)
                .chain(t.targets.iter().map(|c| c.block))
                .collect()
        }
        InstData::TryCall { dests, .. } | InstData::TryCallIndirect { dests, .. } => {
            let d = func.try_dests(dests);
            vec![d.normal.block, d.pad.block]
        }
        _ => Vec::new(),
    }
}
