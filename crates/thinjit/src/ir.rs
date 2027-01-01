//! The intermediate representation: one function in SSA form with block
//! parameters, in the style of Cranelift's IR, but smaller and more explicit.
//!
//! - Values are typed (`Type`): `i8`, `i16`, `i32`, `i64` and `f64`. Pointers are
//!   `i64`. There is no implicit conversion; `uextend`, `sextend`, `ireduce`,
//!   `fcvt_*` and `bitcast` are explicit.
//! - Comparisons give an `i8` that is 0 or 1. Branches and `select` test any
//!   integer for being non-zero.
//! - Control flow is explicit: a block ends with exactly one terminator
//!   (`jump`, `brif`, `return`, `trap`), and values flow between blocks only as
//!   block arguments, or by being defined in a block that dominates the use.
//! - Memory is explicit: loads and stores take an `i64` address and a constant
//!   offset, and say how many bytes they access. Stack slots are fixed-size areas
//!   of the function's frame.
//!
//! Everything is stored in flat vectors indexed by small integer handles
//! (`Value`, `Block`, `Inst`), and a `Function` can be cleared and reused, so
//! building one allocates little.

use std::fmt;

macro_rules! entity {
    ($(#[$doc:meta])* $name:ident, $prefix:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub(crate) u32);

        impl $name {
            /// The handle's index, counted from 0 in order of creation.
            pub fn index(self) -> usize {
                self.0 as usize
            }

            /// The handle with this index. A handle is only meaningful in the
            /// function or module that made it.
            pub fn from_index(index: usize) -> Self {
                Self(index as u32)
            }

            pub(crate) fn new(index: usize) -> Self {
                Self(index as u32)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($prefix, "{}"), self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }
    };
}

entity!(
    /// An SSA value: an instruction's result or a block parameter.
    Value,
    "v"
);
entity!(
    /// A basic block.
    Block,
    "block"
);
entity!(
    /// An instruction.
    Inst,
    "inst"
);
entity!(
    /// A function this function calls, imported with `Function::import_function`.
    FuncRef,
    "fn"
);
entity!(
    /// A signature for `call_indirect`, imported with `Function::import_signature`.
    SigRef,
    "sig"
);
entity!(
    /// A fixed-size area of the function's stack frame.
    StackSlot,
    "ss"
);
entity!(
    /// A jump table for `br_table`, made with `Function::create_jump_table`.
    JumpTable,
    "jt"
);
entity!(
    /// The two destinations of a `try_call`, kept apart so that every
    /// instruction stays small (`Function::try_dests`).
    TryDests,
    "td"
);
entity!(
    /// A function declared in a `Module`.
    FuncId,
    "func"
);

/// Where an instruction comes from, in the front end's terms (for a bytecode VM, a
/// bytecode instruction and what the code does there): any 32-bit number the
/// front end chooses. Compiled code says which bytes come from which location
/// (`CompiledFunction::srclocs`), for listings. The default is "none".
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SourceLoc(u32);

impl SourceLoc {
    pub fn new(bits: u32) -> SourceLoc {
        SourceLoc(bits)
    }

    pub fn bits(self) -> u32 {
        self.0
    }

    /// Whether this is the default, no location.
    pub fn is_default(self) -> bool {
        self.0 == u32::MAX
    }
}

impl Default for SourceLoc {
    fn default() -> SourceLoc {
        SourceLoc(u32::MAX)
    }
}

/// An address offset as the printer shows it: ` + 8`, ` - 8`, ` + 0`.
struct Off(i32);

impl fmt::Display for Off {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 0 {
            write!(f, " - {}", self.0.unsigned_abs())
        } else {
            write!(f, " + {}", self.0)
        }
    }
}

/// The type of a value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Type {
    I8,
    I16,
    I32,
    I64,
    F64,
}

impl Type {
    /// The size of a value of this type in memory.
    pub fn bytes(self) -> u32 {
        match self {
            Type::I8 => 1,
            Type::I16 => 2,
            Type::I32 => 4,
            Type::I64 | Type::F64 => 8,
        }
    }

    pub fn bits(self) -> u32 {
        self.bytes() * 8
    }

    pub fn is_int(self) -> bool {
        self != Type::F64
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Type::I8 => "i8",
            Type::I16 => "i16",
            Type::I32 => "i32",
            Type::I64 => "i64",
            Type::F64 => "f64",
        })
    }
}

/// The calling convention of a function.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum CallConv {
    /// System V on x86-64 (`rbx` and `r12`–`r15` are callee-saved), on Windows
    /// too (`system_v!`), and the platform's C convention on AArch64.
    #[default]
    SystemV,
    /// An internal convention for functions called only from thinjit code:
    /// no register is callee-saved, so callees save nothing in their prologue
    /// or epilogue (even with `try_call`), while callers treat the call as
    /// clobbering every register. They keep no frame pointer: a
    /// stack walker goes by their frames' sizes (`Module::landing_pad`).
    Internal,
    /// As `Internal`, but for the first two parameters, integers, which every
    /// function of this convention has in registers throughout (as
    /// `Function::pin_param` would keep one): `rbx` and `r15` (`x19` and `x20`
    /// on AArch64). They are passed there, and a callee gives them back as it
    /// got them. For what nearly every function passes on: a context as it is,
    /// and a pointer into an array used as a stack, moved by a constant (the
    /// caller's plus a constant makes one addition before the call, and one
    /// subtraction after it).
    Pinned,
    /// The C convention of x86-64 Windows, for calling functions that have it:
    /// those of the system and of C libraries there. Only calls have it, not
    /// functions thinjit compiles, and only on x86-64. (A variadic function
    /// wants its float arguments in integer registers too, which a call does
    /// not do.)
    Win64,
}

impl CallConv {
    /// Whether a callee keeps no register (but for what `Pinned` passes in
    /// them), and is called only from thinjit code.
    pub(crate) fn is_internal(self) -> bool {
        matches!(self, CallConv::Internal | CallConv::Pinned)
    }
}

/// The types of a signature's parameters, or of what it returns: read as a
/// slice. A few are held in place, since a front end makes the signatures of all
/// it may call for each function it builds.
#[derive(Clone)]
pub struct Types(TypesIn);

#[derive(Clone)]
enum TypesIn {
    Few(u8, [Type; FEW]),
    Many(Vec<Type>),
}

/// How many types are held in place.
const FEW: usize = 8;

impl From<&[Type]> for Types {
    fn from(types: &[Type]) -> Types {
        let mut few = [Type::I64; FEW];
        Types(match few.get_mut(..types.len()) {
            Some(to) => {
                to.copy_from_slice(types);
                TypesIn::Few(types.len() as u8, few)
            }
            None => TypesIn::Many(types.to_vec()),
        })
    }
}

impl Default for Types {
    fn default() -> Types {
        Types::from(&[][..])
    }
}

impl std::ops::Deref for Types {
    type Target = [Type];
    fn deref(&self) -> &[Type] {
        match &self.0 {
            TypesIn::Few(n, few) => &few[..usize::from(*n)],
            TypesIn::Many(many) => many,
        }
    }
}

impl<'a> IntoIterator for &'a Types {
    type Item = &'a Type;
    type IntoIter = std::slice::Iter<'a, Type>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl PartialEq for Types {
    fn eq(&self, other: &Types) -> bool {
        **self == **other
    }
}

impl Eq for Types {}

impl fmt::Debug for Types {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// The types of a function's parameters and results, and its calling convention.
///
/// An `i8` or `i16` argument is passed with unspecified upper bits, but C
/// compilers expect the caller to have extended it to 32 bits. The signature
/// does not say whether it is signed, so the front end must do it: `uextend` or
/// `sextend` it, and declare the parameter `i32` (or `i64`).
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Signature {
    pub params: Types,
    pub returns: Types,
    pub call_conv: CallConv,
}

impl Signature {
    pub fn new(params: &[Type], returns: &[Type]) -> Signature {
        Signature {
            params: params.into(),
            returns: returns.into(),
            call_conv: CallConv::SystemV,
        }
    }

    pub fn with_call_conv(mut self, call_conv: CallConv) -> Signature {
        self.call_conv = call_conv;
        self
    }
}

/// A comparison of two integers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IntCC {
    Eq,
    Ne,
    Slt,
    Sge,
    Sgt,
    Sle,
    Ult,
    Uge,
    Ugt,
    Ule,
}

impl IntCC {
    pub fn is_signed(self) -> bool {
        matches!(self, IntCC::Slt | IntCC::Sge | IntCC::Sgt | IntCC::Sle)
    }

    fn name(self) -> &'static str {
        match self {
            IntCC::Eq => "eq",
            IntCC::Ne => "ne",
            IntCC::Slt => "slt",
            IntCC::Sge => "sge",
            IntCC::Sgt => "sgt",
            IntCC::Sle => "sle",
            IntCC::Ult => "ult",
            IntCC::Uge => "uge",
            IntCC::Ugt => "ugt",
            IntCC::Ule => "ule",
        }
    }
}

/// A comparison of two floats. `Ne` is true when the operands are unordered (a
/// NaN); the others are false then.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FloatCC {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Ordered,
    Unordered,
}

impl FloatCC {
    fn name(self) -> &'static str {
        match self {
            FloatCC::Eq => "eq",
            FloatCC::Ne => "ne",
            FloatCC::Lt => "lt",
            FloatCC::Le => "le",
            FloatCC::Gt => "gt",
            FloatCC::Ge => "ge",
            FloatCC::Ordered => "ord",
            FloatCC::Unordered => "uno",
        }
    }
}

/// An operation on two operands of the same type, giving a result of that type.
///
/// Integer arithmetic wraps. Shift amounts are taken modulo the type's width.
/// Division by zero traps; so does `sdiv` of the smallest `i32` or `i64` by -1
/// (for `i8` and `i16` it wraps).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BinaryOp {
    Iadd,
    Isub,
    Imul,
    /// The upper 64 bits of the 128-bit product of two unsigned `i64`s.
    Umulhi,
    Sdiv,
    Udiv,
    Srem,
    Urem,
    Band,
    Bor,
    Bxor,
    Ishl,
    Sshr,
    Ushr,
    /// Bits rotated to the right, of an `i32` or `i64`.
    Rotr,
    Fadd,
    Fsub,
    Fmul,
    Fdiv,
}

impl BinaryOp {
    pub fn is_float(self) -> bool {
        matches!(
            self,
            BinaryOp::Fadd | BinaryOp::Fsub | BinaryOp::Fmul | BinaryOp::Fdiv
        )
    }

    fn name(self) -> &'static str {
        match self {
            BinaryOp::Iadd => "iadd",
            BinaryOp::Isub => "isub",
            BinaryOp::Imul => "imul",
            BinaryOp::Umulhi => "umulhi",
            BinaryOp::Sdiv => "sdiv",
            BinaryOp::Udiv => "udiv",
            BinaryOp::Srem => "srem",
            BinaryOp::Urem => "urem",
            BinaryOp::Band => "band",
            BinaryOp::Bor => "bor",
            BinaryOp::Bxor => "bxor",
            BinaryOp::Ishl => "ishl",
            BinaryOp::Sshr => "sshr",
            BinaryOp::Ushr => "ushr",
            BinaryOp::Rotr => "rotr",
            BinaryOp::Fadd => "fadd",
            BinaryOp::Fsub => "fsub",
            BinaryOp::Fmul => "fmul",
            BinaryOp::Fdiv => "fdiv",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnaryOp {
    Ineg,
    Bnot,
    Fneg,
    Fabs,
    Sqrt,
    /// Rounds toward zero: 2.7 → 2.0, -2.7 → -2.0.
    Trunc,
    /// Rounds to the nearest integer, halves to the even one: 2.5 → 2.0,
    /// 3.5 → 4.0, -0.5 → -0.0.
    Nearest,
    /// Rounds down: -2.5 → -3.0.
    Floor,
    /// Rounds up: 2.1 → 3.0.
    Ceil,
}

impl UnaryOp {
    pub fn is_float(self) -> bool {
        !matches!(self, UnaryOp::Ineg | UnaryOp::Bnot)
    }

    fn name(self) -> &'static str {
        match self {
            UnaryOp::Ineg => "ineg",
            UnaryOp::Bnot => "bnot",
            UnaryOp::Fneg => "fneg",
            UnaryOp::Fabs => "fabs",
            UnaryOp::Sqrt => "sqrt",
            UnaryOp::Trunc => "trunc",
            UnaryOp::Nearest => "nearest",
            UnaryOp::Floor => "floor",
            UnaryOp::Ceil => "ceil",
        }
    }
}

/// A conversion to the instruction's type.
///
/// `FcvtToSint` truncates toward zero; for NaN or a value out of range it gives
/// the type's smallest value for `i32` and `i64` (x86's behaviour), and an
/// unspecified value for `i8` and `i16`. It does not trap, unlike Cranelift's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConvertOp {
    /// A narrower integer to a wider one, filling with zeros.
    Uextend,
    /// A narrower integer to a wider one, filling with copies of the sign bit.
    Sextend,
    /// A wider integer to a narrower one, keeping the low bits.
    Ireduce,
    /// A signed integer to `f64`.
    FcvtFromSint,
    /// `f64` to a signed integer.
    FcvtToSint,
    /// Between `i64` and `f64`, keeping the bits.
    Bitcast,
}

impl ConvertOp {
    fn name(self) -> &'static str {
        match self {
            ConvertOp::Uextend => "uextend",
            ConvertOp::Sextend => "sextend",
            ConvertOp::Ireduce => "ireduce",
            ConvertOp::FcvtFromSint => "fcvt_from_sint",
            ConvertOp::FcvtToSint => "fcvt_to_sint",
            ConvertOp::Bitcast => "bitcast",
        }
    }
}

/// Arithmetic on `i32` or `i64` that also gives an `i8` flag: 1 if the signed
/// result overflowed (and wrapped), 0 if not.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OverflowOp {
    Sadd,
    Ssub,
    Smul,
}

impl OverflowOp {
    fn name(self) -> &'static str {
        match self {
            OverflowOp::Sadd => "sadd_overflow",
            OverflowOp::Ssub => "ssub_overflow",
            OverflowOp::Smul => "smul_overflow",
        }
    }
}

/// The operation of an `atomic_rmw`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AtomicRmwOp {
    Add,
    Sub,
    And,
    Or,
    Xor,
    /// Stores the operand, giving the old value.
    Xchg,
}

impl AtomicRmwOp {
    fn name(self) -> &'static str {
        match self {
            AtomicRmwOp::Add => "add",
            AtomicRmwOp::Sub => "sub",
            AtomicRmwOp::And => "and",
            AtomicRmwOp::Or => "or",
            AtomicRmwOp::Xor => "xor",
            AtomicRmwOp::Xchg => "xchg",
        }
    }
}

/// A list of values in the function's value pool.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ValueList {
    start: u32,
    len: u32,
}

impl ValueList {
    pub fn len(self) -> usize {
        self.len as usize
    }

    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// A branch's destination and the arguments it passes to the block's parameters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BlockCall {
    pub block: Block,
    pub args: ValueList,
}

/// An instruction: its operation and operands. Its results are kept apart
/// (`Function::inst_results`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum InstData {
    /// An integer constant; the low bits of `imm` that fit `ty`.
    Iconst {
        ty: Type,
        imm: i64,
    },
    /// An `f64` constant, by its bits.
    F64const {
        bits: u64,
    },
    Unary {
        op: UnaryOp,
        arg: Value,
    },
    Binary {
        op: BinaryOp,
        args: [Value; 2],
    },
    /// Two results: the wrapped value and the overflow flag.
    Overflow {
        op: OverflowOp,
        args: [Value; 2],
    },
    Convert {
        op: ConvertOp,
        ty: Type,
        arg: Value,
    },
    Icmp {
        cc: IntCC,
        args: [Value; 2],
    },
    Fcmp {
        cc: FloatCC,
        args: [Value; 2],
    },
    /// `args[0]` if `cond` is non-zero, else `args[1]`.
    Select {
        cond: Value,
        args: [Value; 2],
    },
    /// Reads `access.bytes()` bytes at `addr + offset` and gives them as `ty`,
    /// extending with zeros or (if `signed`) the sign bit when `access` is
    /// narrower than `ty`. Unaligned accesses are allowed. A load marked
    /// `notrap` reads memory the front end promises is there, so it may be
    /// left out when nothing uses its result (`FunctionBuilder::load_notrap`).
    ///
    /// A load may give what the function itself last stored or loaded at the
    /// same place, without reading memory again, if no call, atomic access or
    /// fence comes between. What another thread or a signal handler writes is
    /// read with `AtomicLoad`.
    Load {
        ty: Type,
        access: Type,
        signed: bool,
        notrap: bool,
        addr: Value,
        offset: i32,
    },
    /// Writes the low `access.bytes()` bytes of `value` at `addr + offset`.
    Store {
        access: Type,
        value: Value,
        addr: Value,
        offset: i32,
    },
    /// The address of a stack slot, plus `offset`.
    StackAddr {
        slot: StackSlot,
        offset: i32,
    },
    /// Reads a `ty` at `offset` in a stack slot.
    StackLoad {
        ty: Type,
        slot: StackSlot,
        offset: i32,
    },
    /// Writes the whole of `value` at `offset` in a stack slot.
    StackStore {
        value: Value,
        slot: StackSlot,
        offset: i32,
    },
    Call {
        func: FuncRef,
        args: ValueList,
    },
    CallIndirect {
        sig: SigRef,
        callee: Value,
        args: ValueList,
    },
    /// The current function's frame pointer: what its frame is right under. The
    /// return address is above it, by `RETURN_ADDRESS_AT` in an internal
    /// function, whether or not a register keeps the frame pointer; from
    /// there a stack can be walked (`Module::landing_pad`).
    GetFramePointer,
    /// The current stack pointer.
    GetStackPointer,
    /// Non-zero if link `func` (`Module::declare_link`) is set, so that it may
    /// be called. A `brif` right after it on nothing else costs a `nop` where
    /// calls of links are direct (`Module::with_code_near`).
    IsLinked {
        func: FuncRef,
    },
    /// Atomic accesses are sequentially consistent, on integers, at an address
    /// aligned to their size (unaligned ones are not atomic). They have no
    /// offset, as in Cranelift.
    AtomicLoad {
        ty: Type,
        addr: Value,
    },
    AtomicStore {
        value: Value,
        addr: Value,
    },
    /// Applies `op` to the value at `addr` and `value`, giving the old value.
    AtomicRmw {
        op: AtomicRmwOp,
        addr: Value,
        value: Value,
    },
    /// Stores `replacement` if the value at `addr` equals `expected`; gives the
    /// old value either way.
    AtomicCas {
        addr: Value,
        expected: Value,
        replacement: Value,
    },
    /// A full memory barrier.
    Fence,
    /// No code: a load after it reads memory, and is not given what a load or a
    /// store before it had there. For a word that another thread may have
    /// changed since. The processor may still reorder the two (AArch64 does;
    /// x86-64 keeps loads in order): where that matters, use `AtomicLoad`.
    CompilerFence,
    Jump {
        dest: BlockCall,
    },
    /// To the `index`th target of `table`, or its default when `index` (taken
    /// as unsigned) is out of range.
    BrTable {
        index: Value,
        table: JumpTable,
    },
    /// A call that ends its block. When it returns, its results and then
    /// `normal.args` go to `normal.block`'s parameters. When something it calls
    /// raises and a runtime's unwinder finds this call site in
    /// `Module::landing_pad`, execution goes on at `pad` instead, with
    /// `pad.args` (values from before the call).
    ///
    /// `normal` and `pad` are kept apart, in `Function::try_dests`.
    TryCall {
        func: FuncRef,
        args: ValueList,
        dests: TryDests,
    },
    TryCallIndirect {
        sig: SigRef,
        callee: Value,
        args: ValueList,
        dests: TryDests,
    },
    /// To `then_dest` if `cond` is non-zero, else to `else_dest`.
    Brif {
        cond: Value,
        then_dest: BlockCall,
        else_dest: BlockCall,
    },
    Return {
        args: ValueList,
    },
    /// Stops the program with an illegal instruction (`ud2`).
    Trap,
}

impl InstData {
    pub fn is_terminator(&self) -> bool {
        matches!(
            self,
            InstData::Jump { .. }
                | InstData::Brif { .. }
                | InstData::BrTable { .. }
                | InstData::TryCall { .. }
                | InstData::TryCallIndirect { .. }
                | InstData::Return { .. }
                | InstData::Trap
        )
    }
}

/// Where a value comes from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ValueDef {
    /// The `n`th result of an instruction.
    Result(Inst, u32),
    /// The `n`th parameter of a block.
    Param(Block, u32),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ValueData {
    pub ty: Type,
    pub def: ValueDef,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct BlockData {
    pub params: Vec<Value>,
    pub insts: Vec<Inst>,
    pub in_layout: bool,
    /// Rarely run (`FunctionBuilder::set_cold_block`): laid out last.
    pub cold: bool,
}

/// A function this one calls directly: its module id and signature.
#[derive(Clone, Debug)]
pub struct ExtFunc {
    pub id: FuncId,
    pub sig: Signature,
}

/// A function in the IR.
#[derive(Clone, Debug, Default)]
pub struct Function {
    pub name: String,
    pub signature: Signature,
    pub(crate) insts: Vec<InstData>,
    pub(crate) results: Vec<ValueList>,
    /// Each instruction's source location.
    pub(crate) srclocs: Vec<SourceLoc>,
    pub(crate) values: Vec<ValueData>,
    pub(crate) blocks: Vec<BlockData>,
    /// Blocks of an earlier function, emptied by `clear`, whose lists
    /// `create_block` reuses rather than allocating new ones.
    spare_blocks: Vec<BlockData>,
    /// Blocks in the order their code is laid out: the order they were first
    /// switched to while building.
    pub(crate) layout: Vec<Block>,
    /// The order the code of the blocks is laid out in, if not `layout`'s:
    /// the cold blocks last (`cold_last`). Values are placed by `layout`'s
    /// order all the same.
    code_order: Vec<Block>,
    /// Whether any block is cold, and the buffers `cold_last` reuses.
    any_cold: bool,
    /// How many of `code_order`'s blocks come before the cold ones.
    hot_blocks: usize,
    hot: Vec<bool>,
    to_visit: Vec<Block>,
    pub(crate) pool: Vec<Value>,
    pub(crate) stack_slots: Vec<u32>,
    /// The stack slots that are zeroed on entry.
    pub(crate) zeroed_slots: Vec<StackSlot>,
    /// The slot right under the frame pointer (`create_frame_slot`).
    pub(crate) frame_slot: Option<StackSlot>,
    pub(crate) func_refs: Vec<ExtFunc>,
    pub(crate) sigs: Vec<Signature>,
    pub(crate) jump_tables: Vec<JumpTableData>,
    pub(crate) try_dests: Vec<TryDestsData>,
    /// The parameter kept in a register for the whole function (`pin_param`).
    pub(crate) pinned: Option<usize>,
    /// The entries besides the first block, each a block and its signature
    /// (`add_entry`).
    pub(crate) entries: Vec<(Block, Signature)>,
}

/// Where a `try_call` goes: on a normal return, and when what it calls raises.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TryDestsData {
    pub normal: BlockCall,
    pub pad: BlockCall,
}

/// A jump table's targets, and where an index out of range goes.
#[derive(Clone, Debug)]
pub struct JumpTableData {
    pub default: BlockCall,
    pub targets: Vec<BlockCall>,
}

impl Function {
    pub fn new(name: &str, signature: Signature) -> Function {
        Function {
            name: name.to_string(),
            signature,
            ..Function::default()
        }
    }

    /// Empties the function for building another, keeping its allocations.
    pub fn clear(&mut self, name: &str, signature: Signature) {
        self.name.clear();
        self.name.push_str(name);
        self.signature = signature;
        self.insts.clear();
        self.results.clear();
        self.srclocs.clear();
        self.values.clear();
        for mut b in self.blocks.drain(..) {
            b.params.clear();
            b.insts.clear();
            b.in_layout = false;
            b.cold = false;
            self.spare_blocks.push(b);
        }
        self.layout.clear();
        self.code_order.clear();
        self.any_cold = false;
        self.pool.clear();
        self.stack_slots.clear();
        self.zeroed_slots.clear();
        self.frame_slot = None;
        self.func_refs.clear();
        self.sigs.clear();
        self.jump_tables.clear();
        self.try_dests.clear();
        self.pinned = None;
        self.entries.clear();
    }

    /// Keeps the integer parameter numbered `n` in a callee-saved register
    /// (`rbx`) for the whole function: for a pointer the code reads through
    /// everywhere, such as a context, which would otherwise be evicted first,
    /// its interval being the longest, and never gets a register in a function
    /// with a `try_call`. It must not be written: the landing pads read it
    /// back from a slot the prologue writes. The register is then not given
    /// to other values.
    pub fn pin_param(&mut self, n: usize) {
        self.pinned = Some(n);
    }

    /// Makes `block` an entry of its own, called with `sig` in the function's
    /// calling convention: a second way in, with a prologue of its own, that
    /// a caller may use instead of the function's start (`CompiledFunction::
    /// entries` gives where it starts). Its parameters are the signature's,
    /// less the pinned one (`pin_param`), which it shares with the first
    /// entry: the pinned value is the same whichever entry the code came in
    /// by. Nothing may branch to the block, and the signature returns what the
    /// function's does. Only on x86-64 so far.
    pub fn add_entry(&mut self, block: Block, sig: Signature) {
        self.entries.push((block, sig));
    }

    /// The entries `add_entry` added, in order.
    pub fn entries(&self) -> &[(Block, Signature)] {
        &self.entries
    }

    /// Whether `block` is an entry: the first block or one `add_entry` made.
    pub fn is_entry(&self, block: Block) -> bool {
        self.layout.first() == Some(&block) || self.entries.iter().any(|e| e.0 == block)
    }

    /// The numbers of the parameters kept in registers throughout: the one
    /// `pin_param` was given, or the first two with `CallConv::Pinned`.
    pub fn pinned_params(&self) -> &[usize] {
        match self.signature.call_conv {
            CallConv::Pinned => &[0, 1],
            _ => self.pinned.as_slice(),
        }
    }

    /// The values of the parameters kept in registers throughout
    /// (`pinned_params`), which every entry shares.
    pub fn pinned_values(&self) -> [Option<Value>; 2] {
        let value = |k: usize| {
            let params = self.block_params(*self.layout.first()?);
            params.get(*self.pinned_params().get(k)?).copied()
        };
        [value(0), value(1)]
    }

    /// For a call of a `CallConv::Pinned` function with `args`: what its second
    /// argument adds to this function's own second pinned parameter, if it is
    /// that plus a constant, which the call then makes in its register.
    pub(crate) fn pinned_step(&self, args: ValueList) -> Option<i32> {
        let own = self.pinned_values()[1]?;
        let v = *self.list(args).get(1)?;
        if v == own {
            return Some(0);
        }
        let ValueDef::Result(i, 0) = self.value_def(v) else {
            return None;
        };
        let InstData::Binary {
            op: BinaryOp::Iadd,
            args: [x, y],
        } = *self.inst(i)
        else {
            return None;
        };
        let ValueDef::Result(c, 0) = self.value_def(y) else {
            return None;
        };
        match *self.inst(c) {
            InstData::Iconst { imm, .. } if x == own => {
                i32::try_from(imm).ok().filter(|&k| k != i32::MIN)
            }
            _ => None,
        }
    }

    /// For a call with `args` of a function of convention `conv`: which of the
    /// parameters kept in registers it leaves with another value.
    pub(crate) fn pins_lost(&self, conv: CallConv, args: ValueList) -> [bool; 2] {
        let [first, second] = self.pinned_values();
        let lost = [first.is_some(), second.is_some()];
        match conv {
            CallConv::SystemV | CallConv::Win64 => [false; 2],
            CallConv::Internal => lost,
            CallConv::Pinned => [
                lost[0] && self.list(args).first().copied() != first,
                lost[1] && self.pinned_step(args).is_none(),
            ],
        }
    }

    /// Makes a function of a module callable from this one.
    pub fn import_function(&mut self, id: FuncId, sig: Signature) -> FuncRef {
        self.func_refs.push(ExtFunc { id, sig });
        FuncRef::new(self.func_refs.len() - 1)
    }

    /// Makes a signature available to `call_indirect`.
    pub fn import_signature(&mut self, sig: Signature) -> SigRef {
        self.sigs.push(sig);
        SigRef::new(self.sigs.len() - 1)
    }

    /// A stack slot of `size` bytes, aligned to 8 bytes.
    pub fn create_stack_slot(&mut self, size: u32) -> StackSlot {
        self.stack_slots.push(size);
        StackSlot::new(self.stack_slots.len() - 1)
    }

    /// A stack slot that holds zeros when the function is entered.
    pub fn create_zeroed_stack_slot(&mut self, size: u32) -> StackSlot {
        let slot = self.create_stack_slot(size);
        self.zeroed_slots.push(slot);
        slot
    }

    /// A stack slot that ends right under the frame pointer (`get_frame_pointer`,
    /// whether or not a register keeps it), at `[fp - size]`
    /// with the size rounded up to 8 bytes, for what a front end that walks the
    /// native stack keeps in each frame. A function has one at most. What is
    /// written there is kept, whether or not the function reads it, where it is
    /// written through `stack_addr`.
    pub fn create_frame_slot(&mut self, size: u32) -> StackSlot {
        assert!(self.frame_slot.is_none(), "a function has one frame slot");
        let slot = self.create_stack_slot(size);
        self.frame_slot = Some(slot);
        slot
    }

    /// The bytes the frame slot takes, if there is one.
    pub(crate) fn frame_slot_size(&self) -> i64 {
        (self.frame_slot).map_or(0, |s| (i64::from(self.stack_slot_size(s)) + 7) & !7)
    }

    /// The stack slots zeroed on entry.
    pub fn zeroed_stack_slots(&self) -> &[StackSlot] {
        &self.zeroed_slots
    }

    pub fn create_block(&mut self) -> Block {
        let b = self.spare_blocks.pop().unwrap_or_default();
        self.blocks.push(b);
        Block::new(self.blocks.len() - 1)
    }

    pub fn append_block_param(&mut self, block: Block, ty: Type) -> Value {
        let n = self.blocks[block.index()].params.len() as u32;
        let v = self.make_value(ty, ValueDef::Param(block, n));
        self.blocks[block.index()].params.push(v);
        v
    }

    pub(crate) fn make_value(&mut self, ty: Type, def: ValueDef) -> Value {
        self.values.push(ValueData { ty, def });
        Value::new(self.values.len() - 1)
    }

    pub(crate) fn make_list(&mut self, values: &[Value]) -> ValueList {
        let start = self.pool.len() as u32;
        self.pool.extend_from_slice(values);
        ValueList {
            start,
            len: values.len() as u32,
        }
    }

    /// Adds an instruction at the end of `block`, with results of the given types.
    pub(crate) fn append_inst(
        &mut self,
        block: Block,
        data: InstData,
        result_types: &[Type],
        srcloc: SourceLoc,
    ) -> Inst {
        let inst = Inst::new(self.insts.len());
        self.insts.push(data);
        self.srclocs.push(srcloc);
        let start = self.pool.len() as u32;
        for (n, &ty) in result_types.iter().enumerate() {
            let v = self.make_value(ty, ValueDef::Result(inst, n as u32));
            self.pool.push(v);
        }
        self.results.push(ValueList {
            start,
            len: result_types.len() as u32,
        });
        self.blocks[block.index()].insts.push(inst);
        inst
    }

    pub fn list(&self, list: ValueList) -> &[Value] {
        &self.pool[list.start as usize..(list.start + list.len) as usize]
    }

    pub fn srcloc(&self, inst: Inst) -> SourceLoc {
        self.srclocs[inst.index()]
    }

    /// Changes an instruction's source location after it was built.
    pub fn set_srcloc(&mut self, inst: Inst, loc: SourceLoc) {
        self.srclocs[inst.index()] = loc;
    }

    /// One instruction as the function's text shows it: `v3 = iadd v1, v2`.
    pub fn inst_to_string(&self, inst: Inst) -> String {
        struct One<'a>(&'a Function, Inst);
        impl fmt::Display for One<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.write_inst(f, self.1)
            }
        }
        One(self, inst).to_string()
    }

    pub fn inst(&self, inst: Inst) -> &InstData {
        &self.insts[inst.index()]
    }

    pub fn inst_results(&self, inst: Inst) -> &[Value] {
        self.list(self.results[inst.index()])
    }

    pub fn value_type(&self, v: Value) -> Type {
        self.values[v.index()].ty
    }

    pub fn value_def(&self, v: Value) -> ValueDef {
        self.values[v.index()].def
    }

    pub fn block_params(&self, block: Block) -> &[Value] {
        &self.blocks[block.index()].params
    }

    pub fn block_insts(&self, block: Block) -> &[Inst] {
        &self.blocks[block.index()].insts
    }

    /// The blocks in layout order; the first is the entry block.
    pub fn layout(&self) -> &[Block] {
        &self.layout
    }

    /// Marks `block` as rarely run, for `cold_last`.
    pub(crate) fn set_cold(&mut self, block: Block) {
        self.blocks[block.index()].cold = true;
        self.any_cold = true;
    }

    /// The blocks in the order their code is laid out: `layout`'s, but
    /// with the cold blocks last (`cold_last`).
    pub fn code_order(&self) -> &[Block] {
        match self.code_order.is_empty() {
            true => &self.layout,
            false => &self.code_order,
        }
    }

    /// How many blocks of `code_order` come before the cold ones: all of them
    /// if none are.
    pub(crate) fn hot_blocks(&self) -> usize {
        match self.code_order.is_empty() {
            true => self.layout.len(),
            false => self.hot_blocks,
        }
    }

    /// Whether the code of `block` is among the cold blocks' (`cold_last`).
    #[cfg_attr(target_arch = "x86_64", allow(dead_code))]
    pub(crate) fn is_cold(&self, block: Block) -> bool {
        !self.code_order.is_empty() && !self.hot[block.index()]
    }

    /// Puts `block` last in the layout. An order of code made before
    /// (`cold_last`) does not have it, and is dropped.
    pub(crate) fn place(&mut self, block: Block) {
        self.layout.push(block);
        self.code_order.clear();
    }

    /// Lays the code of these blocks out last, in the order they had: the
    /// blocks marked cold and those only they lead to, which are the blocks
    /// not reached from the entry through blocks not marked. The hot path
    /// then falls through from one block to the next instead of jumping over
    /// the code it rarely runs. `layout` stays as it was, for placing values:
    /// a cold block's branch back to the code after the hot block it left
    /// would look like a loop round all the hot code laid out between.
    ///
    /// Runs before the function is verified: blocks, jump tables and entries
    /// that do not exist are passed over, for the verifier to report.
    pub(crate) fn cold_last(&mut self) {
        let Some(&entry) = self.layout.first() else {
            return;
        };
        if !self.any_cold {
            return;
        }
        let (mut hot, mut to_visit) = (
            std::mem::take(&mut self.hot),
            std::mem::take(&mut self.to_visit),
        );
        hot.clear();
        hot.resize(self.blocks.len(), false);
        // From the first entry and every other one not marked cold.
        hot[entry.index()] = true;
        to_visit.push(entry);
        for &(b, _) in &self.entries {
            if self.blocks.get(b.index()).is_some_and(|b| !b.cold) {
                hot[b.index()] = true;
                to_visit.push(b);
            }
        }
        while let Some(b) = to_visit.pop() {
            if let Some(&last) = self.blocks[b.index()].insts.last() {
                if let InstData::BrTable { table, .. } = *self.inst(last)
                    && table.index() >= self.num_jump_tables()
                {
                    continue;
                }
                for_each_target(self, last, |c| {
                    let t = c.block.index();
                    if self.blocks.get(t).is_some_and(|b| !b.cold) && !hot[t] {
                        hot[t] = true;
                        to_visit.push(c.block);
                    }
                });
            }
        }
        // The hot blocks first, then the cold, each in the order they had.
        let order = &mut self.code_order;
        order.clear();
        order.extend(self.layout.iter().filter(|b| hot[b.index()]));
        self.hot_blocks = order.len();
        order.extend(self.layout.iter().filter(|b| !hot[b.index()]));
        (self.hot, self.to_visit) = (hot, to_visit);
    }

    pub fn num_values(&self) -> usize {
        self.values.len()
    }

    pub fn num_insts(&self) -> usize {
        self.insts.len()
    }

    pub fn num_blocks(&self) -> usize {
        self.blocks.len()
    }

    pub fn stack_slot_size(&self, slot: StackSlot) -> u32 {
        self.stack_slots[slot.index()]
    }

    pub fn num_stack_slots(&self) -> usize {
        self.stack_slots.len()
    }

    pub fn num_func_refs(&self) -> usize {
        self.func_refs.len()
    }

    pub fn num_sig_refs(&self) -> usize {
        self.sigs.len()
    }

    pub fn func_ref(&self, f: FuncRef) -> &ExtFunc {
        &self.func_refs[f.index()]
    }

    /// A jump table for `br_table`: `targets[i]` for index `i`, `default` for
    /// any other. Each target is a block and the arguments passed to it.
    pub fn create_jump_table(
        &mut self,
        default: (Block, &[Value]),
        targets: &[(Block, &[Value])],
    ) -> JumpTable {
        let default = BlockCall {
            block: default.0,
            args: self.make_list(default.1),
        };
        let targets = targets
            .iter()
            .map(|&(block, args)| BlockCall {
                block,
                args: self.make_list(args),
            })
            .collect();
        self.jump_tables.push(JumpTableData { default, targets });
        JumpTable::new(self.jump_tables.len() - 1)
    }

    pub fn jump_table(&self, jt: JumpTable) -> &JumpTableData {
        &self.jump_tables[jt.index()]
    }

    pub fn num_jump_tables(&self) -> usize {
        self.jump_tables.len()
    }

    /// Records a `try_call`'s two destinations, for the instruction to name.
    pub fn create_try_dests(&mut self, normal: BlockCall, pad: BlockCall) -> TryDests {
        self.try_dests.push(TryDestsData { normal, pad });
        TryDests::new(self.try_dests.len() - 1)
    }

    pub fn try_dests(&self, d: TryDests) -> TryDestsData {
        self.try_dests[d.index()]
    }

    pub fn num_try_dests(&self) -> usize {
        self.try_dests.len()
    }

    /// Where a terminator can go, appended to `out`.
    pub fn branch_destinations(&self, inst: Inst, out: &mut Vec<BlockCall>) {
        match *self.inst(inst) {
            InstData::Jump { dest } => out.push(dest),
            InstData::Brif {
                then_dest,
                else_dest,
                ..
            } => out.extend([then_dest, else_dest]),
            InstData::BrTable { table, .. } => {
                let t = self.jump_table(table);
                out.push(t.default);
                out.extend_from_slice(&t.targets);
            }
            InstData::TryCall { dests, .. } | InstData::TryCallIndirect { dests, .. } => {
                let d = self.try_dests(dests);
                out.extend([d.normal, d.pad])
            }
            _ => {}
        }
    }

    pub fn sig_ref(&self, s: SigRef) -> &Signature {
        &self.sigs[s.index()]
    }
}

// ---------------------------------------------------------------- printing

impl fmt::Display for Function {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let types = |ts: &[Type]| {
            ts.iter()
                .map(Type::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        write!(
            f,
            "function %{}({})",
            self.name,
            types(&self.signature.params)
        )?;
        if !self.signature.returns.is_empty() {
            write!(f, " -> {}", types(&self.signature.returns))?;
        }
        writeln!(f, " {{")?;
        for (n, &size) in self.stack_slots.iter().enumerate() {
            let slot = StackSlot::new(n);
            let zeroed = match self.zeroed_slots.contains(&slot) {
                true => ", zeroed",
                false if self.frame_slot == Some(slot) => ", under the frame pointer",
                false => "",
            };
            writeln!(f, "    ss{n} = stack_slot {size}{zeroed}")?;
        }
        for (n, ext) in self.func_refs.iter().enumerate() {
            let s = &ext.sig;
            writeln!(
                f,
                "    fn{n} = {} ({}) -> ({})",
                ext.id,
                types(&s.params),
                types(&s.returns)
            )?;
        }
        for (n, s) in self.sigs.iter().enumerate() {
            writeln!(
                f,
                "    sig{n} = ({}) -> ({})",
                types(&s.params),
                types(&s.returns)
            )?;
        }
        for (block, sig) in &self.entries {
            writeln!(
                f,
                "    entry {block} = ({}) -> ({})",
                types(&sig.params),
                types(&sig.returns)
            )?;
        }
        for &block in &self.layout {
            let params: Vec<String> = self
                .block_params(block)
                .iter()
                .map(|&v| format!("{v}: {}", self.value_type(v)))
                .collect();
            if params.is_empty() {
                writeln!(f, "{block}:")?;
            } else {
                writeln!(f, "{block}({}):", params.join(", "))?;
            }
            for &inst in self.block_insts(block) {
                write!(f, "    ")?;
                self.write_inst(f, inst)?;
                writeln!(f)?;
            }
        }
        writeln!(f, "}}")
    }
}

impl Function {
    fn write_inst(&self, f: &mut fmt::Formatter<'_>, inst: Inst) -> fmt::Result {
        let results = self.inst_results(inst);
        if !results.is_empty() {
            let rs: Vec<String> = results.iter().map(Value::to_string).collect();
            write!(f, "{} = ", rs.join(", "))?;
        }
        let list = |l: ValueList| {
            self.list(l)
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let call = |c: BlockCall| {
            if c.args.is_empty() {
                c.block.to_string()
            } else {
                format!("{}({})", c.block, list(c.args))
            }
        };
        match *self.inst(inst) {
            InstData::Iconst { ty, imm } => {
                // The value the type holds: the low bits, sign-extended.
                let shift = 64 - ty.bits();
                write!(f, "iconst.{ty} {}", (imm << shift) >> shift)
            }
            InstData::F64const { bits } => write!(f, "f64const {}", f64::from_bits(bits)),
            InstData::Unary { op, arg } => write!(f, "{} {arg}", op.name()),
            InstData::Binary { op, args: [a, b] } => write!(f, "{} {a}, {b}", op.name()),
            InstData::Overflow { op, args: [a, b] } => write!(f, "{} {a}, {b}", op.name()),
            InstData::Convert { op, ty, arg } => write!(f, "{}.{ty} {arg}", op.name()),
            InstData::Icmp { cc, args: [a, b] } => write!(f, "icmp {} {a}, {b}", cc.name()),
            InstData::Fcmp { cc, args: [a, b] } => write!(f, "fcmp {} {a}, {b}", cc.name()),
            InstData::Select { cond, args: [a, b] } => write!(f, "select {cond}, {a}, {b}"),
            InstData::Load {
                ty,
                access,
                signed,
                notrap,
                addr,
                offset,
            } => {
                if access == ty {
                    let notrap = if notrap { " notrap" } else { "" };
                    write!(f, "load.{ty}{notrap} {addr}{}", Off(offset))
                } else {
                    let s = if signed { "s" } else { "u" };
                    write!(f, "{s}load{}.{ty} {addr}{}", access.bits(), Off(offset))
                }
            }
            InstData::Store {
                access,
                value,
                addr,
                offset,
            } => {
                if access == self.value_type(value) {
                    write!(f, "store {value}, {addr}{}", Off(offset))
                } else {
                    write!(f, "istore{} {value}, {addr}{}", access.bits(), Off(offset))
                }
            }
            InstData::StackAddr { slot, offset } => write!(f, "stack_addr {slot}{}", Off(offset)),
            InstData::StackLoad { ty, slot, offset } => {
                write!(f, "stack_load.{ty} {slot}{}", Off(offset))
            }
            InstData::StackStore {
                value,
                slot,
                offset,
            } => {
                write!(f, "stack_store {value}, {slot}{}", Off(offset))
            }
            InstData::Call { func, args } => write!(f, "call {func}({})", list(args)),
            InstData::CallIndirect { sig, callee, args } => {
                write!(f, "call_indirect {sig}, {callee}({})", list(args))
            }
            InstData::Jump { dest } => write!(f, "jump {}", call(dest)),
            InstData::Brif {
                cond,
                then_dest,
                else_dest,
            } => {
                write!(f, "brif {cond}, {}, {}", call(then_dest), call(else_dest))
            }
            InstData::Return { args } => write!(f, "return {}", list(args)),
            InstData::Trap => write!(f, "trap"),
            InstData::GetFramePointer => write!(f, "get_frame_pointer"),
            InstData::GetStackPointer => write!(f, "get_stack_pointer"),
            InstData::IsLinked { func } => write!(f, "is_linked {func}"),
            InstData::AtomicLoad { ty, addr } => write!(f, "atomic_load.{ty} {addr}"),
            InstData::AtomicStore { value, addr } => write!(f, "atomic_store {value}, {addr}"),
            InstData::AtomicRmw { op, addr, value } => {
                write!(f, "atomic_rmw {} {addr}, {value}", op.name())
            }
            InstData::AtomicCas {
                addr,
                expected,
                replacement,
            } => {
                write!(f, "atomic_cas {addr}, {expected}, {replacement}")
            }
            InstData::Fence => write!(f, "fence"),
            InstData::CompilerFence => write!(f, "compiler_fence"),
            InstData::BrTable { index, table } => {
                let t = self.jump_table(table);
                let targets: Vec<String> = t.targets.iter().map(|&c| call(c)).collect();
                write!(
                    f,
                    "br_table {index}, {}, [{}]",
                    call(t.default),
                    targets.join(", ")
                )
            }
            InstData::TryCall { func, args, dests } => {
                let d = self.try_dests(dests);
                write!(
                    f,
                    "try_call {func}({}), {}, pad {}",
                    list(args),
                    call(d.normal),
                    call(d.pad)
                )
            }
            InstData::TryCallIndirect {
                sig,
                callee,
                args,
                dests,
            } => {
                let d = self.try_dests(dests);
                write!(
                    f,
                    "try_call_indirect {sig}, {callee}({}), {}, pad {}",
                    list(args),
                    call(d.normal),
                    call(d.pad)
                )
            }
        }
    }
}

/// Calls `g` with each destination of `inst`, if it is a branch.
pub(crate) fn for_each_target(f: &Function, inst: Inst, mut g: impl FnMut(BlockCall)) {
    match *f.inst(inst) {
        InstData::Jump { dest } => g(dest),
        InstData::Brif {
            then_dest,
            else_dest,
            ..
        } => {
            g(then_dest);
            g(else_dest);
        }
        InstData::BrTable { table, .. } => {
            let t = f.jump_table(table);
            g(t.default);
            t.targets.iter().for_each(|&c| g(c));
        }
        InstData::TryCall { dests, .. } | InstData::TryCallIndirect { dests, .. } => {
            let TryDestsData { normal, pad } = f.try_dests(dests);
            g(normal);
            g(pad);
        }
        _ => {}
    }
}
