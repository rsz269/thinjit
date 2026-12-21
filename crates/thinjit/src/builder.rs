//! Building a function: `FunctionBuilder` appends instructions to the block it
//! is positioned in, with methods named as Cranelift's (`b.ins().iadd(x, y)`),
//! so that a front end written for Cranelift ports with few changes.
//!
//! The IR is SSA already, and a front end passes values between blocks as block
//! arguments. For a value that is simpler to treat as mutable, there are
//! variables (`declare_var`, `def_var`, `use_var`), named and behaving as
//! Cranelift's: each is a zeroed 8-byte stack slot, written and read with
//! `stack_store` and `stack_load`. In tier 0, which keeps every value in a frame
//! slot, that is the code SSA construction would give anyway, and it costs
//! nothing to build. A tier that keeps values in registers across blocks will
//! need real SSA construction behind the same names (docs/design.md).
//!
//! The builder checks nothing beyond what it needs to give results their types;
//! `verify` checks the finished function.

use crate::ir::*;

pub struct FunctionBuilder<'f> {
    pub func: &'f mut Function,
    current: Option<Block>,
    /// Each variable's stack slot and type.
    vars: Vec<(StackSlot, Type)>,
    /// The source location given to instructions added from now on.
    srcloc: SourceLoc,
}

/// A variable: a value a front end can assign in one block and read in
/// another, without passing it as a block argument.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Variable(u32);

impl<'f> FunctionBuilder<'f> {
    pub fn new(func: &'f mut Function) -> FunctionBuilder<'f> {
        FunctionBuilder {
            func,
            current: None,
            vars: Vec::new(),
            srcloc: SourceLoc::default(),
        }
    }

    pub fn create_block(&mut self) -> Block {
        self.func.create_block()
    }

    /// A new variable of type `ty`. It reads as zero until it is defined.
    pub fn declare_var(&mut self, ty: Type) -> Variable {
        let slot = self.func.create_zeroed_stack_slot(8);
        self.vars.push((slot, ty));
        Variable(self.vars.len() as u32 - 1)
    }

    /// Sets `var` to `x`, from here on along this path.
    pub fn def_var(&mut self, var: Variable, x: Value) {
        let (slot, ty) = self.vars[var.0 as usize];
        let got = self.func.value_type(x);
        assert_eq!(
            got, ty,
            "thinjit: def_var of {x}, a {got}, to a variable of type {ty}"
        );
        self.ins().stack_store(x, slot, 0);
    }

    /// The value `var` was last set to on the path that reached here.
    pub fn use_var(&mut self, var: Variable) -> Value {
        let (slot, ty) = self.vars[var.0 as usize];
        self.ins().stack_load(ty, slot, 0)
    }

    pub fn append_block_param(&mut self, block: Block, ty: Type) -> Value {
        self.func.append_block_param(block, ty)
    }

    /// Gives `block` one parameter for each of the function's parameters: for
    /// the entry block.
    pub fn append_block_params_for_function_params(&mut self, block: Block) {
        for i in 0..self.func.signature.params.len() {
            let ty = self.func.signature.params[i];
            self.func.append_block_param(block, ty);
        }
    }

    /// A new block that is an entry of its own (`Function::add_entry`), with
    /// a parameter for each of `sig`'s but the pinned one: call `pin_param`
    /// first.
    pub fn create_entry_block(&mut self, sig: Signature) -> Block {
        let block = self.func.create_block();
        for (n, &ty) in sig.params.iter().enumerate() {
            if !self.func.pinned_params().contains(&n) {
                self.func.append_block_param(block, ty);
            }
        }
        self.func.add_entry(block, sig);
        block
    }

    pub fn block_params(&self, block: Block) -> &[Value] {
        self.func.block_params(block)
    }

    /// Marks `block` as rarely run: `finalize` lays it out after the blocks
    /// that are not, with any block only cold blocks lead to.
    pub fn set_cold_block(&mut self, block: Block) {
        self.func.set_cold(block);
    }

    /// Finishes the function: lays out the cold blocks last.
    pub fn finalize(self) {
        self.func.cold_last();
        if option_env!("THINJIT_PROMOTE").is_some() && crate::promote::promote(self.func) {
            self.func.cold_last();
            self.func.promoted = true;
            if std::env::var_os("PROMOTE_VERIFY").is_some()
                && let Err(e) = crate::verify::verify(self.func)
            {
                eprintln!("promote broke {:?}: {e}", self.func.name);
            }
        }
    }

    /// Goes on appending to `block`. The first block switched to is the entry
    /// block, and blocks are laid out in the order they are first switched to.
    pub fn switch_to_block(&mut self, block: Block) {
        let data = &mut self.func.blocks[block.index()];
        if !data.in_layout {
            data.in_layout = true;
            self.func.layout.push(block);
        }
        self.current = Some(block);
    }

    /// Gives the instructions added from now on this source location, as
    /// Cranelift's `set_srcloc` does.
    pub fn set_srcloc(&mut self, loc: SourceLoc) {
        self.srcloc = loc;
    }

    pub fn srcloc(&self) -> SourceLoc {
        self.srcloc
    }

    pub fn current_block(&self) -> Option<Block> {
        self.current
    }

    pub fn create_stack_slot(&mut self, size: u32) -> StackSlot {
        self.func.create_stack_slot(size)
    }

    /// See `Function::create_frame_slot`.
    pub fn create_frame_slot(&mut self, size: u32) -> StackSlot {
        self.func.create_frame_slot(size)
    }

    /// See `Function::pin_param`.
    pub fn pin_param(&mut self, n: usize) {
        self.func.pin_param(n);
    }

    pub fn import_function(&mut self, id: FuncId, sig: Signature) -> FuncRef {
        self.func.import_function(id, sig)
    }

    pub fn import_signature(&mut self, sig: Signature) -> SigRef {
        self.func.import_signature(sig)
    }

    /// A jump table for `br_table`; see `Function::create_jump_table`.
    pub fn create_jump_table(
        &mut self,
        default: (Block, &[Value]),
        targets: &[(Block, &[Value])],
    ) -> JumpTable {
        self.func.create_jump_table(default, targets)
    }

    pub fn inst_results(&self, inst: Inst) -> &[Value] {
        self.func.inst_results(inst)
    }

    pub fn value_type(&self, v: Value) -> Type {
        self.func.value_type(v)
    }

    /// The instruction builder for the current block.
    pub fn ins<'b>(&'b mut self) -> InstBuilder<'b, 'f> {
        InstBuilder { b: self }
    }

    fn append(&mut self, data: InstData, result_types: &[Type]) -> Inst {
        let block = self
            .current
            .expect("thinjit: switch_to_block before adding instructions");
        self.func
            .append_inst(block, data, result_types, self.srcloc)
    }

    fn append1(&mut self, data: InstData, ty: Type) -> Value {
        let inst = self.append(data, &[ty]);
        self.func.inst_results(inst)[0]
    }

    fn block_call(&mut self, block: Block, args: &[Value]) -> BlockCall {
        BlockCall {
            block,
            args: self.func.make_list(args),
        }
    }
}

/// Appends one instruction to the builder's current block.
pub struct InstBuilder<'b, 'f> {
    b: &'b mut FunctionBuilder<'f>,
}

macro_rules! binary {
    ($($name:ident => $op:ident),* $(,)?) => {
        $(
            pub fn $name(self, x: Value, y: Value) -> Value {
                self.binary(BinaryOp::$op, x, y)
            }
        )*
    };
}

macro_rules! binary_imm {
    ($($name:ident => $op:ident),* $(,)?) => {
        $(
            #[doc = concat!("`", stringify!($op), "` of `x` and the constant `imm`, of `x`'s type.")]
            pub fn $name(self, x: Value, imm: i64) -> Value {
                self.binary_imm(BinaryOp::$op, x, imm)
            }
        )*
    };
}

macro_rules! unary {
    ($($name:ident => $op:ident),* $(,)?) => {
        $(
            pub fn $name(self, x: Value) -> Value {
                let ty = self.b.value_type(x);
                self.b.append1(InstData::Unary { op: UnaryOp::$op, arg: x }, ty)
            }
        )*
    };
}

macro_rules! convert {
    ($($name:ident => $op:ident),* $(,)?) => {
        $(
            pub fn $name(self, ty: Type, x: Value) -> Value {
                self.b.append1(InstData::Convert { op: ConvertOp::$op, ty, arg: x }, ty)
            }
        )*
    };
}

macro_rules! overflow {
    ($($name:ident => $op:ident),* $(,)?) => {
        $(
            /// The wrapped result and an `i8` overflow flag.
            pub fn $name(self, x: Value, y: Value) -> (Value, Value) {
                let ty = self.b.value_type(x);
                let inst = self.b.append(InstData::Overflow { op: OverflowOp::$op, args: [x, y] }, &[ty, Type::I8]);
                let r = self.b.inst_results(inst);
                (r[0], r[1])
            }
        )*
    };
}

macro_rules! ext_load {
    ($($name:ident => $access:ident, $signed:literal),* $(,)?) => {
        $(
            pub fn $name(self, ty: Type, addr: Value, offset: i32) -> Value {
                let data = InstData::Load { ty, access: Type::$access, signed: $signed, notrap: false, addr, offset };
                self.b.append1(data, ty)
            }
        )*
    };
}

macro_rules! narrow_store {
    ($($name:ident => $access:ident),* $(,)?) => {
        $(
            pub fn $name(self, x: Value, addr: Value, offset: i32) -> Inst {
                self.b.append(InstData::Store { access: Type::$access, value: x, addr, offset }, &[])
            }
        )*
    };
}

impl InstBuilder<'_, '_> {
    pub fn iconst(self, ty: Type, imm: i64) -> Value {
        self.b.append1(InstData::Iconst { ty, imm }, ty)
    }

    pub fn f64const(self, x: f64) -> Value {
        self.b
            .append1(InstData::F64const { bits: x.to_bits() }, Type::F64)
    }

    fn binary(self, op: BinaryOp, x: Value, y: Value) -> Value {
        let ty = self.b.value_type(x);
        self.b.append1(InstData::Binary { op, args: [x, y] }, ty)
    }

    binary! {
        iadd => Iadd, isub => Isub, imul => Imul,
        sdiv => Sdiv, udiv => Udiv, srem => Srem, urem => Urem,
        band => Band, bor => Bor, bxor => Bxor,
        ishl => Ishl, sshr => Sshr, ushr => Ushr,
        fadd => Fadd, fsub => Fsub, fmul => Fmul, fdiv => Fdiv,
    }

    /// `x op imm`, with `imm` a constant of `x`'s type. The `_imm` forms are
    /// shorthands: they build the constant and the operation, as two
    /// instructions.
    fn binary_imm(self, op: BinaryOp, x: Value, imm: i64) -> Value {
        let ty = self.b.value_type(x);
        let c = self.b.append1(InstData::Iconst { ty, imm }, ty);
        self.b.append1(InstData::Binary { op, args: [x, c] }, ty)
    }

    binary_imm! {
        iadd_imm => Iadd, imul_imm => Imul,
        band_imm => Band, bor_imm => Bor, bxor_imm => Bxor,
        ishl_imm => Ishl, sshr_imm => Sshr, ushr_imm => Ushr,
    }

    /// `x cc imm`, with `imm` a constant of `x`'s type.
    pub fn icmp_imm(self, cc: IntCC, x: Value, imm: i64) -> Value {
        let ty = self.b.value_type(x);
        let c = self.b.append1(InstData::Iconst { ty, imm }, ty);
        self.b
            .append1(InstData::Icmp { cc, args: [x, c] }, Type::I8)
    }

    /// `x & !y`.
    pub fn band_not(self, x: Value, y: Value) -> Value {
        let ty = self.b.value_type(y);
        let not_y = self.b.append1(
            InstData::Unary {
                op: UnaryOp::Bnot,
                arg: y,
            },
            ty,
        );
        self.b.append1(
            InstData::Binary {
                op: BinaryOp::Band,
                args: [x, not_y],
            },
            ty,
        )
    }

    unary! {
        ineg => Ineg, bnot => Bnot, fneg => Fneg, fabs => Fabs, sqrt => Sqrt,
        trunc => Trunc, nearest => Nearest, floor => Floor, ceil => Ceil,
    }

    convert! {
        uextend => Uextend, sextend => Sextend, ireduce => Ireduce,
        fcvt_from_sint => FcvtFromSint, fcvt_to_sint => FcvtToSint, bitcast => Bitcast,
    }

    overflow! { sadd_overflow => Sadd, ssub_overflow => Ssub, smul_overflow => Smul }

    pub fn icmp(self, cc: IntCC, x: Value, y: Value) -> Value {
        self.b
            .append1(InstData::Icmp { cc, args: [x, y] }, Type::I8)
    }

    pub fn fcmp(self, cc: FloatCC, x: Value, y: Value) -> Value {
        self.b
            .append1(InstData::Fcmp { cc, args: [x, y] }, Type::I8)
    }

    pub fn select(self, cond: Value, x: Value, y: Value) -> Value {
        let ty = self.b.value_type(x);
        self.b.append1(InstData::Select { cond, args: [x, y] }, ty)
    }

    /// Reads a whole value of type `ty`.
    pub fn load(self, ty: Type, addr: Value, offset: i32) -> Value {
        self.b.append1(
            InstData::Load {
                ty,
                access: ty,
                signed: false,
                notrap: false,
                addr,
                offset,
            },
            ty,
        )
    }

    /// `load` of memory the front end promises is there: no code at all
    /// where nothing uses the result.
    pub fn load_notrap(self, ty: Type, addr: Value, offset: i32) -> Value {
        self.b.append1(
            InstData::Load {
                ty,
                access: ty,
                signed: false,
                notrap: true,
                addr,
                offset,
            },
            ty,
        )
    }

    ext_load! {
        uload8 => I8, false, sload8 => I8, true,
        uload16 => I16, false, sload16 => I16, true,
        uload32 => I32, false, sload32 => I32, true,
    }

    /// Writes the whole of `x`.
    pub fn store(self, x: Value, addr: Value, offset: i32) -> Inst {
        let access = self.b.value_type(x);
        self.b.append(
            InstData::Store {
                access,
                value: x,
                addr,
                offset,
            },
            &[],
        )
    }

    narrow_store! { istore8 => I8, istore16 => I16, istore32 => I32 }

    pub fn stack_load(self, ty: Type, slot: StackSlot, offset: i32) -> Value {
        self.b.append1(InstData::StackLoad { ty, slot, offset }, ty)
    }

    pub fn stack_store(self, x: Value, slot: StackSlot, offset: i32) -> Inst {
        self.b.append(
            InstData::StackStore {
                value: x,
                slot,
                offset,
            },
            &[],
        )
    }

    pub fn stack_addr(self, slot: StackSlot, offset: i32) -> Value {
        self.b
            .append1(InstData::StackAddr { slot, offset }, Type::I64)
    }

    pub fn call(self, func: FuncRef, args: &[Value]) -> Inst {
        let args = self.b.func.make_list(args);
        let ret = &self.b.func.func_ref(func).sig.returns;
        if let [ty] = ret.as_slice() {
            let ty = *ty;
            self.b.append(InstData::Call { func, args }, &[ty])
        } else if ret.is_empty() {
            self.b.append(InstData::Call { func, args }, &[])
        } else {
            let returns = ret.clone();
            self.b.append(InstData::Call { func, args }, &returns)
        }
    }

    pub fn call_indirect(self, sig: SigRef, callee: Value, args: &[Value]) -> Inst {
        let args = self.b.func.make_list(args);
        let ret = &self.b.func.sig_ref(sig).returns;
        if let [ty] = ret.as_slice() {
            let ty = *ty;
            self.b
                .append(InstData::CallIndirect { sig, callee, args }, &[ty])
        } else if ret.is_empty() {
            self.b
                .append(InstData::CallIndirect { sig, callee, args }, &[])
        } else {
            let returns = ret.clone();
            self.b
                .append(InstData::CallIndirect { sig, callee, args }, &returns)
        }
    }

    pub fn jump(self, block: Block, args: &[Value]) -> Inst {
        let dest = self.b.block_call(block, args);
        self.b.append(InstData::Jump { dest }, &[])
    }

    pub fn brif(
        self,
        cond: Value,
        then_block: Block,
        then_args: &[Value],
        else_block: Block,
        else_args: &[Value],
    ) -> Inst {
        let then_dest = self.b.block_call(then_block, then_args);
        let else_dest = self.b.block_call(else_block, else_args);
        self.b.append(
            InstData::Brif {
                cond,
                then_dest,
                else_dest,
            },
            &[],
        )
    }

    pub fn return_(self, args: &[Value]) -> Inst {
        let args = self.b.func.make_list(args);
        self.b.append(InstData::Return { args }, &[])
    }

    pub fn trap(self) -> Inst {
        self.b.append(InstData::Trap, &[])
    }

    pub fn br_table(self, index: Value, table: JumpTable) -> Inst {
        self.b.append(InstData::BrTable { index, table }, &[])
    }

    /// A call ending the block: on return, its results and `normal_args` go to
    /// `normal`'s parameters; when unwound to, execution goes on at `pad`, with
    /// `pad_args`.
    pub fn try_call(
        self,
        func: FuncRef,
        args: &[Value],
        normal: Block,
        normal_args: &[Value],
        pad: Block,
        pad_args: &[Value],
    ) -> Inst {
        let args = self.b.func.make_list(args);
        let normal = self.b.block_call(normal, normal_args);
        let pad = self.b.block_call(pad, pad_args);
        let dests = self.b.func.create_try_dests(normal, pad);
        self.b.append(InstData::TryCall { func, args, dests }, &[])
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_call_indirect(
        self,
        sig: SigRef,
        callee: Value,
        args: &[Value],
        normal: Block,
        normal_args: &[Value],
        pad: Block,
        pad_args: &[Value],
    ) -> Inst {
        let args = self.b.func.make_list(args);
        let normal = self.b.block_call(normal, normal_args);
        let pad = self.b.block_call(pad, pad_args);
        let dests = self.b.func.create_try_dests(normal, pad);
        self.b.append(
            InstData::TryCallIndirect {
                sig,
                callee,
                args,
                dests,
            },
            &[],
        )
    }

    pub fn get_frame_pointer(self) -> Value {
        self.b.append1(InstData::GetFramePointer, Type::I64)
    }

    /// Whether link `func` is set (`Module::declare_link`).
    pub fn is_linked(self, func: FuncRef) -> Value {
        self.b.append1(InstData::IsLinked { func }, Type::I64)
    }

    pub fn get_stack_pointer(self) -> Value {
        self.b.append1(InstData::GetStackPointer, Type::I64)
    }

    pub fn atomic_load(self, ty: Type, addr: Value) -> Value {
        self.b.append1(InstData::AtomicLoad { ty, addr }, ty)
    }

    pub fn atomic_store(self, x: Value, addr: Value) -> Inst {
        self.b.append(InstData::AtomicStore { value: x, addr }, &[])
    }

    /// Gives the old value.
    pub fn atomic_rmw(self, op: AtomicRmwOp, addr: Value, x: Value) -> Value {
        let ty = self.b.value_type(x);
        self.b
            .append1(InstData::AtomicRmw { op, addr, value: x }, ty)
    }

    /// Gives the old value.
    pub fn atomic_cas(self, addr: Value, expected: Value, replacement: Value) -> Value {
        let ty = self.b.value_type(expected);
        self.b.append1(
            InstData::AtomicCas {
                addr,
                expected,
                replacement,
            },
            ty,
        )
    }

    pub fn fence(self) -> Inst {
        self.b.append(InstData::Fence, &[])
    }
}
