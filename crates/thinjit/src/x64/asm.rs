//! A small x86-64 encoder: the instructions the code generator emits and nothing
//! else, written straight into a byte buffer. Jumps go to labels, patched when
//! the function is finished.
//!
//! Registers are numbered as the hardware numbers them: `n & 7` goes in the
//! ModRM or opcode byte and bit 3 in the REX prefix.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Gpr(pub u8);

pub const RAX: Gpr = Gpr(0);
pub const RCX: Gpr = Gpr(1);
pub const RDX: Gpr = Gpr(2);
pub const RSP: Gpr = Gpr(4);
pub const RBP: Gpr = Gpr(5);
pub const RSI: Gpr = Gpr(6);
pub const RDI: Gpr = Gpr(7);
pub const R8: Gpr = Gpr(8);
pub const R9: Gpr = Gpr(9);
pub const R10: Gpr = Gpr(10);
pub const R11: Gpr = Gpr(11);
pub const RBX: Gpr = Gpr(3);
pub const R12: Gpr = Gpr(12);
pub const R13: Gpr = Gpr(13);
pub const R14: Gpr = Gpr(14);
pub const R15: Gpr = Gpr(15);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Xmm(pub u8);

pub const XMM0: Xmm = Xmm(0);
pub const XMM1: Xmm = Xmm(1);

/// A memory operand `[base + disp]`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mem {
    pub base: Gpr,
    pub disp: i32,
}

pub fn mem(base: Gpr, disp: i32) -> Mem {
    Mem { base, disp }
}

/// The r/m operand of an instruction: a register's number, or memory.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rm {
    R(u8),
    M(Mem),
}

impl From<Gpr> for Rm {
    fn from(r: Gpr) -> Rm {
        Rm::R(r.0)
    }
}

impl From<Xmm> for Rm {
    fn from(r: Xmm) -> Rm {
        Rm::R(r.0)
    }
}

impl From<Mem> for Rm {
    fn from(m: Mem) -> Rm {
        Rm::M(m)
    }
}

/// An operand size for integer instructions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Size {
    S8,
    S16,
    S32,
    S64,
}

/// A condition, as `jcc`, `setcc` and `cmovcc` encode it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cond {
    O = 0x0,
    NO = 0x1,
    B = 0x2,
    AE = 0x3,
    E = 0x4,
    NE = 0x5,
    BE = 0x6,
    A = 0x7,
    P = 0xa,
    NP = 0xb,
    L = 0xc,
    GE = 0xd,
    LE = 0xe,
    G = 0xf,
}

/// What `bit_op` does, as the instruction's digit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BitOp {
    Set = 5,
    Clear = 6,
    Flip = 7,
}

impl Cond {
    /// The condition that holds exactly when this one does not.
    pub fn invert(self) -> Cond {
        match self {
            Cond::O => Cond::NO,
            Cond::NO => Cond::O,
            Cond::B => Cond::AE,
            Cond::AE => Cond::B,
            Cond::E => Cond::NE,
            Cond::NE => Cond::E,
            Cond::BE => Cond::A,
            Cond::A => Cond::BE,
            Cond::P => Cond::NP,
            Cond::NP => Cond::P,
            Cond::L => Cond::GE,
            Cond::GE => Cond::L,
            Cond::LE => Cond::G,
            Cond::G => Cond::LE,
        }
    }
}

/// The integer operations of the `op r, r/m` and `op r/m, imm32` forms: the
/// first form's opcode, and the second's `/digit`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Alu {
    Add,
    Or,
    And,
    Sub,
    Xor,
    Cmp,
}

impl Alu {
    fn opcode(self) -> u8 {
        match self {
            Alu::Add => 0x03,
            Alu::Or => 0x0b,
            Alu::And => 0x23,
            Alu::Sub => 0x2b,
            Alu::Xor => 0x33,
            Alu::Cmp => 0x3b,
        }
    }

    fn digit(self) -> u8 {
        match self {
            Alu::Add => 0,
            Alu::Or => 1,
            Alu::And => 4,
            Alu::Sub => 5,
            Alu::Xor => 6,
            Alu::Cmp => 7,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shift {
    Ror = 1,
    Shl = 4,
    Shr = 5,
    Sar = 7,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Label(u32);

const UNBOUND: u32 = u32::MAX;

#[derive(Default)]
pub struct Asm {
    pub buf: Vec<u8>,
    labels: Vec<u32>,
    /// Where a rel32 is, and the label it jumps to.
    fixups: Vec<(u32, Label)>,
    /// Where a jump table's entry is, the table's label, and the target's: the
    /// entry holds the target's offset from the table.
    entries: Vec<(u32, Label, Label)>,
}

impl Asm {
    /// Empties the assembler for another function, keeping its allocations.
    pub fn clear(&mut self) {
        self.buf.clear();
        self.labels.clear();
        self.fixups.clear();
        self.entries.clear();
    }

    pub fn pos(&self) -> usize {
        self.buf.len()
    }

    /// A bound label's offset in the code.
    pub fn offset(&self, l: Label) -> u32 {
        self.labels[l.0 as usize]
    }

    pub fn new_label(&mut self) -> Label {
        self.labels.push(UNBOUND);
        Label(self.labels.len() as u32 - 1)
    }

    /// Whether `l` is at a place in the code before.
    pub fn is_bound(&self, l: Label) -> bool {
        self.labels[l.0 as usize] != UNBOUND
    }

    pub fn bind(&mut self, l: Label) {
        self.labels[l.0 as usize] = self.buf.len() as u32;
    }

    /// Patches every jump; every label jumped to must be bound.
    pub fn finish(&mut self) {
        for &(at, l) in &self.fixups {
            let target = self.labels[l.0 as usize];
            assert_ne!(target, UNBOUND, "a jump to an unbound label");
            let rel = target as i32 - (at as i32 + 4);
            self.buf[at as usize..at as usize + 4].copy_from_slice(&rel.to_le_bytes());
        }
        for &(at, table, target) in &self.entries {
            let tbl = self.labels[table.0 as usize];
            let tgt = self.labels[target.0 as usize];
            assert_ne!(tbl, UNBOUND, "a jump table entry with an unbound table");
            assert_ne!(tgt, UNBOUND, "a jump table entry with an unbound target");
            let rel = tgt as i32 - tbl as i32;
            self.buf[at as usize..at as usize + 4].copy_from_slice(&rel.to_le_bytes());
        }
    }

    /// Pads with `int3` to a multiple of `n` bytes, where nothing runs into it.
    pub fn align(&mut self, n: usize) {
        while !self.buf.len().is_multiple_of(n) {
            self.byte(0xcc);
        }
    }

    /// A jump table's entry: `target`'s offset from `table`, 32 bits.
    pub fn table_entry(&mut self, table: Label, target: Label) {
        self.entries.push((self.buf.len() as u32, table, target));
        self.i32(0);
    }

    /// Fills up to a multiple of `to` with no-ops, as few as there can be.
    pub fn align_code(&mut self, to: usize) {
        // The forms Intel's manual recommends, of 1 to 9 bytes.
        const NOPS: [&[u8]; 9] = [
            &[0x90],
            &[0x66, 0x90],
            &[0x0f, 0x1f, 0x00],
            &[0x0f, 0x1f, 0x40, 0],
            &[0x0f, 0x1f, 0x44, 0, 0],
            &[0x66, 0x0f, 0x1f, 0x44, 0, 0],
            &[0x0f, 0x1f, 0x80, 0, 0, 0, 0],
            &[0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0],
            &[0x66, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0],
        ];
        let mut left = self.buf.len().next_multiple_of(to) - self.buf.len();
        while left > 0 {
            let nop = NOPS[left.min(NOPS.len()) - 1];
            self.buf.extend_from_slice(nop);
            left -= nop.len();
        }
    }

    fn byte(&mut self, b: u8) {
        self.buf.push(b);
    }

    fn i32(&mut self, x: i32) {
        self.buf.extend_from_slice(&x.to_le_bytes());
    }

    /// One instruction: an optional legacy prefix (`66`, `F2`, `F3`), REX if any
    /// bit of it is needed (or `byte_regs` and a register is one of `spl`, `bpl`,
    /// `sil`, `dil`, which only REX selects), the opcode, ModRM and its
    /// displacement.
    ///
    /// The bytes are put together in an array and appended as 16 at once,
    /// then the buffer is cut back to the instruction's length: one copy of a
    /// fixed size instead of a push per byte.
    #[inline]
    fn op(&mut self, prefix: u8, w: bool, byte_regs: bool, opcode: &[u8], reg: u8, rm: Rm) {
        let mut t = [0u8; 16];
        let mut n = 0;
        if prefix != 0 {
            t[0] = prefix;
            n = 1;
        }
        let b = match rm {
            Rm::R(r) => r,
            Rm::M(m) => m.base.0,
        };
        let rex = 0x40 | (w as u8) << 3 | ((reg >> 3) & 1) << 2 | ((b >> 3) & 1);
        let needs_byte_rex =
            byte_regs && ((4..8).contains(&reg) || matches!(rm, Rm::R(r) if (4..8).contains(&r)));
        if rex != 0x40 || needs_byte_rex {
            t[n] = rex;
            n += 1;
        }
        for &o in opcode {
            t[n] = o;
            n += 1;
        }
        match rm {
            Rm::R(r) => {
                t[n] = 0xc0 | (reg & 7) << 3 | (r & 7);
                n += 1;
            }
            Rm::M(m) => {
                let base = m.base.0 & 7;
                if m.disp == 0 && base != 5 {
                    t[n] = (reg & 7) << 3 | base;
                    n += 1;
                    if base == 4 {
                        t[n] = 0x24; // SIB: base only, for rsp and r12
                        n += 1;
                    }
                } else {
                    let short = i8::try_from(m.disp).is_ok();
                    let md = if short { 0x40 } else { 0x80 };
                    t[n] = md | (reg & 7) << 3 | base;
                    n += 1;
                    if base == 4 {
                        t[n] = 0x24; // SIB: base only, for rsp and r12
                        n += 1;
                    }
                    if short {
                        t[n] = m.disp as i8 as u8;
                        n += 1;
                    } else {
                        t[n..n + 4].copy_from_slice(&m.disp.to_le_bytes());
                        n += 4;
                    }
                }
            }
        }
        let at = self.buf.len();
        self.buf.extend_from_slice(&t);
        self.buf.truncate(at + n);
    }

    /// An integer instruction in the size's form: `opcode8` for bytes, `opcode`
    /// otherwise.
    #[inline]
    fn sized(&mut self, size: Size, opcode8: &[u8], opcode: &[u8], reg: u8, rm: Rm) {
        match size {
            Size::S8 => self.op(0, false, true, opcode8, reg, rm),
            Size::S16 => self.op(0x66, false, false, opcode, reg, rm),
            Size::S32 => self.op(0, false, false, opcode, reg, rm),
            Size::S64 => self.op(0, true, false, opcode, reg, rm),
        }
    }

    // ------------------------------------------------------------ moves

    /// `mov r, r/m` of the size (8 and 16 bits leave the rest of `r` alone).
    pub fn mov_load(&mut self, size: Size, dst: Gpr, src: impl Into<Rm>) {
        self.sized(size, &[0x8a], &[0x8b], dst.0, src.into());
    }

    /// `mov r/m, r` of the size.
    pub fn mov_store(&mut self, size: Size, dst: impl Into<Rm>, src: Gpr) {
        self.sized(size, &[0x88], &[0x89], src.0, dst.into());
    }

    /// `mov r64, r/m64`.
    pub fn load64(&mut self, dst: Gpr, src: Mem) {
        self.mov_load(Size::S64, dst, src);
    }

    /// `mov r/m64, r64`.
    pub fn store64(&mut self, dst: Mem, src: Gpr) {
        self.mov_store(Size::S64, dst, src);
    }

    /// `mov r/m, imm32`, sign-extended to 64 bits when `w`.
    pub fn mov_imm32(&mut self, w: bool, dst: impl Into<Rm>, imm: i32) {
        let rm = dst.into();
        if let Rm::R(r) = rm
            && (!w || imm >= 0)
        {
            if r >= 8 {
                self.byte(0x41);
            }
            self.byte(0xb8 | (r & 7));
            self.i32(imm);
            return;
        }
        self.op(0, w, false, &[0xc7], 0, rm);
        self.i32(imm);
    }

    /// `mov r64, imm64`.
    pub fn movabs(&mut self, dst: Gpr, imm: u64) {
        self.byte(0x48 | ((dst.0 >> 3) & 1));
        self.byte(0xb8 | (dst.0 & 7));
        self.buf.extend_from_slice(&imm.to_le_bytes());
    }

    /// `movzx r32, r/m8` or `r/m16`, which clears the upper 32 bits too.
    pub fn movzx(&mut self, from: Size, dst: Gpr, src: impl Into<Rm>) {
        match from {
            Size::S8 => {
                let src = src.into();
                let byte_rm = matches!(src, Rm::R(r) if (4..8).contains(&r));
                self.op(0, false, byte_rm, &[0x0f, 0xb6], dst.0, src);
            }
            Size::S16 => self.op(0, false, false, &[0x0f, 0xb7], dst.0, src.into()),
            Size::S32 => self.op(0, false, false, &[0x8b], dst.0, src.into()),
            Size::S64 => self.op(0, true, false, &[0x8b], dst.0, src.into()),
        }
    }

    /// `movsx r64, r/m8`, `r/m16`, or `movsxd r64, r/m32`.
    pub fn movsx(&mut self, from: Size, dst: Gpr, src: impl Into<Rm>) {
        match from {
            Size::S8 => self.op(0, true, true, &[0x0f, 0xbe], dst.0, src.into()),
            Size::S16 => self.op(0, true, false, &[0x0f, 0xbf], dst.0, src.into()),
            Size::S32 => self.op(0, true, false, &[0x63], dst.0, src.into()),
            Size::S64 => self.op(0, true, false, &[0x8b], dst.0, src.into()),
        }
    }

    /// `lea r64, [rip + label]`.
    pub fn lea_label(&mut self, dst: Gpr, l: Label) {
        self.byte(0x48 | ((dst.0 >> 3) & 1) << 2);
        self.byte(0x8d);
        self.byte((dst.0 & 7) << 3 | 0b101);
        self.fixups.push((self.buf.len() as u32, l));
        self.i32(0);
    }

    /// `movsxd r64, dword [base + index * 4]`; `base` is not `rbp` or `r13`.
    pub fn movsxd_index4(&mut self, dst: Gpr, base: Gpr, index: Gpr) {
        debug_assert!(base.0 & 7 != 5 && index.0 != 4);
        self.byte(0x48 | ((dst.0 >> 3) & 1) << 2 | ((index.0 >> 3) & 1) << 1 | ((base.0 >> 3) & 1));
        self.byte(0x63);
        self.byte((dst.0 & 7) << 3 | 0b100);
        self.byte(0x80 | (index.0 & 7) << 3 | (base.0 & 7));
    }

    /// `lea r, [m]` in 32 or 64 bits.
    pub fn lea(&mut self, w: bool, dst: Gpr, src: Mem) {
        self.op(0, w, false, &[0x8d], dst.0, Rm::M(src));
    }

    /// `lea r64, [index << scale + disp]`.
    pub fn lea_scaled(&mut self, dst: Gpr, index: Gpr, scale: u8, disp: i32) {
        debug_assert!(index != RSP && scale < 4);
        self.byte(0x48 | ((dst.0 >> 3) & 1) << 2 | ((index.0 >> 3) & 1) << 1);
        self.byte(0x8d);
        self.byte((dst.0 & 7) << 3 | 4);
        self.byte(scale << 6 | (index.0 & 7) << 3 | 5); // SIB: no base
        self.i32(disp);
    }

    /// One instruction with a SIB memory operand `[base + index << scale + disp]`.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn op_sib(
        &mut self,
        prefix: u8,
        w: bool,
        byte_regs: bool,
        opcode: &[u8],
        reg: u8,
        base: Gpr,
        index: Gpr,
        scale: u8,
        disp: i32,
    ) {
        debug_assert!(index != RSP && scale < 4);
        let mut t = [0u8; 16];
        let mut n = 0;
        if prefix != 0 {
            t[0] = prefix;
            n = 1;
        }
        let rex = 0x40
            | (w as u8) << 3
            | ((reg >> 3) & 1) << 2
            | ((index.0 >> 3) & 1) << 1
            | ((base.0 >> 3) & 1);
        let needs_byte_rex = byte_regs && (4..8).contains(&reg);
        if rex != 0x40 || needs_byte_rex {
            t[n] = rex;
            n += 1;
        }
        for &o in opcode {
            t[n] = o;
            n += 1;
        }
        let b = base.0 & 7;
        let (md, dlen) = if disp == 0 && b != 5 {
            (0x00, 0)
        } else if i8::try_from(disp).is_ok() {
            (0x40, 1)
        } else {
            (0x80, 4)
        };
        t[n] = md | (reg & 7) << 3 | 4;
        n += 1;
        t[n] = scale << 6 | (index.0 & 7) << 3 | b;
        n += 1;
        if dlen == 1 {
            t[n] = disp as i8 as u8;
            n += 1;
        } else if dlen == 4 {
            t[n..n + 4].copy_from_slice(&disp.to_le_bytes());
            n += 4;
        }
        let at = self.buf.len();
        self.buf.extend_from_slice(&t);
        self.buf.truncate(at + n);
    }

    /// `lea r, [base + index << scale + disp]` in 32 or 64 bits; `index != RSP`.
    pub fn lea_sib(&mut self, w: bool, dst: Gpr, base: Gpr, index: Gpr, scale: u8, disp: i32) {
        self.op_sib(0, w, false, &[0x8d], dst.0, base, index, scale, disp);
    }

    /// `movzx` from `[base + index << scale + disp]`.
    pub fn movzx_sib(&mut self, from: Size, dst: Gpr, base: Gpr, index: Gpr, scale: u8, disp: i32) {
        match from {
            Size::S8 => self.op_sib(
                0,
                false,
                false,
                &[0x0f, 0xb6],
                dst.0,
                base,
                index,
                scale,
                disp,
            ),
            Size::S16 => self.op_sib(
                0,
                false,
                false,
                &[0x0f, 0xb7],
                dst.0,
                base,
                index,
                scale,
                disp,
            ),
            Size::S32 => self.op_sib(0, false, false, &[0x8b], dst.0, base, index, scale, disp),
            Size::S64 => self.op_sib(0, true, false, &[0x8b], dst.0, base, index, scale, disp),
        }
    }

    /// `movsx` from `[base + index << scale + disp]`.
    pub fn movsx_sib(&mut self, from: Size, dst: Gpr, base: Gpr, index: Gpr, scale: u8, disp: i32) {
        match from {
            Size::S8 => self.op_sib(
                0,
                true,
                false,
                &[0x0f, 0xbe],
                dst.0,
                base,
                index,
                scale,
                disp,
            ),
            Size::S16 => self.op_sib(
                0,
                true,
                false,
                &[0x0f, 0xbf],
                dst.0,
                base,
                index,
                scale,
                disp,
            ),
            Size::S32 => self.op_sib(0, true, false, &[0x63], dst.0, base, index, scale, disp),
            Size::S64 => self.op_sib(0, true, false, &[0x8b], dst.0, base, index, scale, disp),
        }
    }

    /// `mov [base + index << scale + disp], src` of the size.
    pub fn mov_store_sib(
        &mut self,
        size: Size,
        base: Gpr,
        index: Gpr,
        scale: u8,
        disp: i32,
        src: Gpr,
    ) {
        match size {
            Size::S8 => self.op_sib(0, false, true, &[0x88], src.0, base, index, scale, disp),
            Size::S16 => self.op_sib(0x66, false, false, &[0x89], src.0, base, index, scale, disp),
            Size::S32 => self.op_sib(0, false, false, &[0x89], src.0, base, index, scale, disp),
            Size::S64 => self.op_sib(0, true, false, &[0x89], src.0, base, index, scale, disp),
        }
    }

    /// `mov [base + index << scale + disp], imm` of the size.
    pub fn mov_imm_sized_sib(
        &mut self,
        size: Size,
        base: Gpr,
        index: Gpr,
        scale: u8,
        disp: i32,
        imm: i32,
    ) {
        match size {
            Size::S8 => {
                self.op_sib(0, false, false, &[0xc6], 0, base, index, scale, disp);
                self.byte(imm as u8);
            }
            Size::S16 => {
                self.op_sib(0x66, false, false, &[0xc7], 0, base, index, scale, disp);
                self.buf.extend_from_slice(&(imm as u16).to_le_bytes());
            }
            Size::S32 => {
                self.op_sib(0, false, false, &[0xc7], 0, base, index, scale, disp);
                self.i32(imm);
            }
            Size::S64 => {
                self.op_sib(0, true, false, &[0xc7], 0, base, index, scale, disp);
                self.i32(imm);
            }
        }
    }

    /// `movsd xmm, [base + index << scale + disp]`.
    pub fn movsd_load_sib(&mut self, dst: Xmm, base: Gpr, index: Gpr, scale: u8, disp: i32) {
        self.op_sib(
            0xf2,
            false,
            false,
            &[0x0f, 0x10],
            dst.0,
            base,
            index,
            scale,
            disp,
        );
    }

    /// `movsd [base + index << scale + disp], xmm`.
    pub fn movsd_store_sib(&mut self, base: Gpr, index: Gpr, scale: u8, disp: i32, src: Xmm) {
        self.op_sib(
            0xf2,
            false,
            false,
            &[0x0f, 0x11],
            src.0,
            base,
            index,
            scale,
            disp,
        );
    }

    // ------------------------------------------------------------ integer arithmetic

    /// `op r, r/m` in 32 or 64 bits.
    pub fn alu(&mut self, w: bool, op: Alu, dst: Gpr, src: impl Into<Rm>) {
        self.op(0, w, false, &[op.opcode()], dst.0, src.into());
    }

    /// `op r, r/m` of any size.
    pub fn alu_sized(&mut self, size: Size, op: Alu, dst: Gpr, src: impl Into<Rm>) {
        let opc = op.opcode();
        self.sized(size, &[opc - 1], &[opc], dst.0, src.into());
    }

    /// `op r/m, imm32` in 32 or 64 bits.
    pub fn alu_imm(&mut self, w: bool, op: Alu, dst: impl Into<Rm>, imm: i32) {
        let rm = dst.into();
        if let Ok(imm8) = i8::try_from(imm) {
            self.op(0, w, false, &[0x83], op.digit(), rm);
            self.byte(imm8 as u8);
        } else {
            self.op(0, w, false, &[0x81], op.digit(), rm);
            self.i32(imm);
        }
    }

    /// `op r/m, imm` of any size.
    pub fn alu_imm_sized(&mut self, size: Size, op: Alu, dst: impl Into<Rm>, imm: i32) {
        let rm = dst.into();
        match size {
            Size::S8 => {
                let byte_rm = matches!(rm, Rm::R(r) if (4..8).contains(&r));
                self.op(0, false, byte_rm, &[0x80], op.digit(), rm);
                self.byte(imm as u8);
            }
            Size::S16 => {
                if let Ok(imm8) = i8::try_from(imm as i16) {
                    self.op(0x66, false, false, &[0x83], op.digit(), rm);
                    self.byte(imm8 as u8);
                } else {
                    self.op(0x66, false, false, &[0x81], op.digit(), rm);
                    self.buf.extend_from_slice(&(imm as u16).to_le_bytes());
                }
            }
            Size::S32 => self.alu_imm(false, op, rm, imm),
            Size::S64 => self.alu_imm(true, op, rm, imm),
        }
    }

    /// `imul r, r/m` in 32 or 64 bits.
    pub fn imul(&mut self, w: bool, dst: Gpr, src: impl Into<Rm>) {
        self.op(0, w, false, &[0x0f, 0xaf], dst.0, src.into());
    }

    /// `imul r, r/m, imm` in 32 or 64 bits.
    pub fn imul_imm(&mut self, w: bool, dst: Gpr, src: impl Into<Rm>, imm: i32) {
        if let Ok(imm8) = i8::try_from(imm) {
            self.op(0, w, false, &[0x6b], dst.0, src.into());
            self.byte(imm8 as u8);
        } else {
            self.op(0, w, false, &[0x69], dst.0, src.into());
            self.i32(imm);
        }
    }

    pub fn neg(&mut self, w: bool, r: Gpr) {
        self.op(0, w, false, &[0xf7], 3, r.into());
    }

    pub fn not(&mut self, w: bool, r: Gpr) {
        self.op(0, w, false, &[0xf7], 2, r.into());
    }

    /// `idiv r/m` (`signed`) or `div r/m`: `rdx:rax` divided, quotient in `rax`,
    /// remainder in `rdx`.
    pub fn div(&mut self, w: bool, signed: bool, src: impl Into<Rm>) {
        self.op(0, w, false, &[0xf7], if signed { 7 } else { 6 }, src.into());
    }

    /// `mul` or `imul` with one operand: `rdx:rax = rax * src`, the high half
    /// in `rdx`.
    pub fn mul_wide(&mut self, w: bool, signed: bool, src: Gpr) {
        self.op(0, w, false, &[0xf7], if signed { 5 } else { 4 }, src.into());
    }

    /// `cqo` (`w`) or `cdq`: sign-extends `rax` into `rdx`.
    pub fn sign_extend_rax(&mut self, w: bool) {
        if w {
            self.byte(0x48);
        }
        self.byte(0x99);
    }

    /// A shift of `r` by `cl`.
    pub fn shift_cl(&mut self, w: bool, op: Shift, r: Gpr) {
        self.op(0, w, false, &[0xd3], op as u8, r.into());
    }

    /// `shl`, `shr` or `sar` `r, imm8` in 32 or 64 bits.
    pub fn shift_imm(&mut self, w: bool, op: Shift, r: Gpr, imm: u8) {
        self.op(0, w, false, &[0xc1], op as u8, r.into());
        self.byte(imm);
    }

    /// `test r, r` of the size.
    pub fn test(&mut self, size: Size, a: Gpr, b: Gpr) {
        self.sized(size, &[0x84], &[0x85], b.0, a.into());
    }

    /// Tests for zero after masking. Narrow a register test for a byte mask.
    /// Memory accesses keep their width and fault behavior.
    pub fn test_imm(&mut self, w: bool, a: Rm, imm: i32) {
        if matches!(a, Rm::R(_))
            && let Ok(byte) = u8::try_from(imm)
        {
            self.op(0, false, true, &[0xf6], 0, a);
            self.byte(byte);
        } else {
            self.op(0, w, false, &[0xf7], 0, a);
            self.i32(imm);
        }
    }

    /// `bt r/m64, bit`: CF is the bit, ZF stays as it was.
    pub fn bt_imm(&mut self, a: Rm, bit: u8) {
        self.op(0, true, false, &[0x0f, 0xba], 4, a);
        self.byte(bit);
    }

    /// `bt a, n`: CF is bit `n` of `a`, `n` modulo the width.
    pub fn bt(&mut self, w: bool, a: Gpr, n: Gpr) {
        self.op(0, w, false, &[0x0f, 0xa3], n.0, a.into());
    }

    /// `bts`, `btr` or `btc r64, bit`: sets, clears or flips the bit.
    pub fn bit_op(&mut self, op: BitOp, r: Gpr, bit: u8) {
        self.op(0, true, false, &[0x0f, 0xba], op as u8, r.into());
        self.byte(bit);
    }

    /// `mov r/m, imm` of the size, the immediate truncated to it (for 64 bits,
    /// sign-extended from 32).
    pub fn mov_imm_sized(&mut self, size: Size, dst: impl Into<Rm>, imm: i32) {
        let dst = dst.into();
        match size {
            Size::S8 => {
                self.op(0, false, true, &[0xc6], 0, dst);
                self.byte(imm as u8);
            }
            Size::S16 => {
                self.op(0x66, false, false, &[0xc7], 0, dst);
                self.buf.extend_from_slice(&(imm as u16).to_le_bytes());
            }
            Size::S32 => self.mov_imm32(false, dst, imm),
            Size::S64 => self.mov_imm32(true, dst, imm),
        }
    }

    /// `setcc r8`.
    pub fn setcc(&mut self, cc: Cond, r: Gpr) {
        self.op(0, false, true, &[0x0f, 0x90 | cc as u8], 0, r.into());
    }

    /// `cmovcc r64, r/m64`.
    pub fn cmov(&mut self, cc: Cond, dst: Gpr, src: impl Into<Rm>) {
        self.op(0, true, false, &[0x0f, 0x40 | cc as u8], dst.0, src.into());
    }

    /// `btc r64, imm8` (`complement`) or `btr r64, imm8`.
    pub fn bit_clear_or_flip(&mut self, complement: bool, r: Gpr, bit: u8) {
        self.op(
            0,
            true,
            false,
            &[0x0f, 0xba],
            if complement { 7 } else { 6 },
            r.into(),
        );
        self.byte(bit);
    }

    // ------------------------------------------------------------ floats (SSE2)

    /// `movsd xmm, m64`.
    pub fn movsd_load(&mut self, dst: Xmm, src: Mem) {
        self.op(0xf2, false, false, &[0x0f, 0x10], dst.0, Rm::M(src));
    }

    /// `movsd m64, xmm`.
    pub fn movsd_store(&mut self, dst: Mem, src: Xmm) {
        self.op(0xf2, false, false, &[0x0f, 0x11], src.0, Rm::M(dst));
    }

    /// `movaps xmm, xmm`: a whole register, for a double that lives in one.
    pub fn movaps(&mut self, dst: Xmm, src: Xmm) {
        self.op(0, false, false, &[0x0f, 0x28], dst.0, src.into());
    }

    /// `xorps xmm, xmm`.
    pub fn xorps(&mut self, dst: Xmm, src: Xmm) {
        self.op(0, false, false, &[0x0f, 0x57], dst.0, src.into());
    }

    /// `andps xmm, xmm`.
    pub fn andps(&mut self, dst: Xmm, src: Xmm) {
        self.op(0, false, false, &[0x0f, 0x54], dst.0, src.into());
    }

    /// `pcmpeqd xmm, xmm` (sets all bits to 1 when `dst == src`).
    pub fn pcmpeqd(&mut self, dst: Xmm, src: Xmm) {
        self.op(0x66, false, false, &[0x0f, 0x76], dst.0, src.into());
    }

    /// `psllq xmm, imm8` (`left`) or `psrlq xmm, imm8`.
    pub fn pshiftq_imm(&mut self, left: bool, dst: Xmm, imm: u8) {
        self.op(
            0x66,
            false,
            false,
            &[0x0f, 0x73],
            if left { 6 } else { 2 },
            dst.into(),
        );
        self.byte(imm);
    }

    /// `movq xmm, r64`.
    pub fn movq_to_xmm(&mut self, dst: Xmm, src: Gpr) {
        self.op(0x66, true, false, &[0x0f, 0x6e], dst.0, src.into());
    }

    /// `movq r64, xmm`.
    pub fn movq_from_xmm(&mut self, dst: Gpr, src: Xmm) {
        self.op(0x66, true, false, &[0x0f, 0x7e], src.0, dst.into());
    }

    /// A scalar double operation `op xmm, xmm/m64`: `0x58` add, `0x59` mul,
    /// `0x5c` sub, `0x5e` div, `0x51` sqrt.
    pub fn sse(&mut self, opcode: u8, dst: Xmm, src: impl Into<Rm>) {
        self.op(0xf2, false, false, &[0x0f, opcode], dst.0, src.into());
    }

    /// `roundsd xmm, xmm/m64, imm8` (SSE4.1).
    pub fn roundsd(&mut self, dst: Xmm, src: impl Into<Rm>, mode: u8) {
        self.op(0x66, false, false, &[0x0f, 0x3a, 0x0b], dst.0, src.into());
        self.byte(mode);
    }

    /// `ucomisd xmm, xmm/m64`.
    pub fn ucomisd(&mut self, a: Xmm, b: impl Into<Rm>) {
        self.op(0x66, false, false, &[0x0f, 0x2e], a.0, b.into());
    }

    /// `cvtsi2sd xmm, r/m64`.
    pub fn cvtsi2sd(&mut self, dst: Xmm, src: impl Into<Rm>) {
        self.op(0xf2, true, false, &[0x0f, 0x2a], dst.0, src.into());
    }

    /// `cvttsd2si r, xmm/m64`, to 64 bits when `w`.
    pub fn cvttsd2si(&mut self, w: bool, dst: Gpr, src: impl Into<Rm>) {
        self.op(0xf2, w, false, &[0x0f, 0x2c], dst.0, src.into());
    }

    // ------------------------------------------------------------ control

    pub fn jmp(&mut self, l: Label) {
        let target = self.labels[l.0 as usize];
        if target != UNBOUND {
            let rel = target as isize - (self.buf.len() as isize + 2);
            if let Ok(rel8) = i8::try_from(rel) {
                self.buf.extend_from_slice(&[0xeb, rel8 as u8]);
                return;
            }
        }
        self.jmp_near(l);
    }

    /// `jmp rel32` (5 bytes), however near the label is.
    pub fn jmp_near(&mut self, l: Label) {
        self.byte(0xe9);
        self.fixups.push((self.buf.len() as u32, l));
        self.i32(0);
    }

    pub fn jcc(&mut self, cc: Cond, l: Label) {
        let target = self.labels[l.0 as usize];
        if target != UNBOUND {
            let rel = target as isize - (self.buf.len() as isize + 2);
            if let Ok(rel8) = i8::try_from(rel) {
                self.buf.extend_from_slice(&[0x70 | cc as u8, rel8 as u8]);
                return;
            }
        }
        self.byte(0x0f);
        self.byte(0x80 | cc as u8);
        self.fixups.push((self.buf.len() as u32, l));
        self.i32(0);
    }

    /// `jmp r64`.
    pub fn jmp_reg(&mut self, r: Gpr) {
        self.op(0, false, false, &[0xff], 4, r.into());
    }

    // ------------------------------------------------------------ atomics

    /// `xchg [m], r` of the size; locked by the processor without a prefix.
    pub fn xchg(&mut self, size: Size, m: Mem, r: Gpr) {
        self.sized(size, &[0x86], &[0x87], r.0, Rm::M(m));
    }

    /// `lock xadd [m], r` of the size: `r` gets the old value.
    pub fn lock_xadd(&mut self, size: Size, m: Mem, r: Gpr) {
        self.byte(0xf0);
        self.sized(size, &[0x0f, 0xc0], &[0x0f, 0xc1], r.0, Rm::M(m));
    }

    /// `lock cmpxchg [m], r` of the size: compares with `rax`, which gets the
    /// old value; ZF is set if they were equal and `r` was stored.
    pub fn lock_cmpxchg(&mut self, size: Size, m: Mem, r: Gpr) {
        self.byte(0xf0);
        self.sized(size, &[0x0f, 0xb0], &[0x0f, 0xb1], r.0, Rm::M(m));
    }

    pub fn mfence(&mut self) {
        self.buf.extend_from_slice(&[0x0f, 0xae, 0xf0]);
    }

    /// `call [rax]`, in its two-byte form (`FF 10`), which installing may turn
    /// into `call rax` (`FF D0`).
    pub fn call_through_rax(&mut self) {
        self.buf.extend_from_slice(&[0xff, 0x10]);
    }

    /// `call rel32` (`E8`), its displacement zero until installed.
    pub fn call_rel32(&mut self) {
        self.buf.extend_from_slice(&[0xe8, 0, 0, 0, 0]);
    }

    /// `call r/m64`.
    pub fn call(&mut self, target: impl Into<Rm>) {
        self.op(0, false, false, &[0xff], 2, target.into());
    }

    pub fn push_rbp(&mut self) {
        self.byte(0x55);
    }

    /// `mov rbp, rsp`.
    pub fn mov_rbp_rsp(&mut self) {
        self.op(0, true, false, &[0x89], RSP.0, RBP.into());
    }

    /// `leave; ret`.
    pub fn leave_ret(&mut self) {
        self.byte(0xc9);
        self.ret();
    }

    pub fn ret(&mut self) {
        self.byte(0xc3);
    }

    pub fn ud2(&mut self) {
        self.byte(0x0f);
        self.byte(0x0b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// x86 encodes a condition's opposite with the low bit flipped.
    #[test]
    fn inverted_conditions_flip_the_low_bit() {
        use Cond::*;
        for c in [O, NO, B, AE, E, NE, BE, A, P, NP, L, GE, LE, G] {
            assert_eq!((c, c.invert() as u8), (c, c as u8 ^ 1));
        }
    }

    fn enc(f: impl FnOnce(&mut Asm)) -> Vec<u8> {
        let mut a = Asm::default();
        f(&mut a);
        a.finish();
        a.buf
    }

    // Expected bytes from GNU as (Intel syntax).
    #[test]
    fn encodings() {
        assert_eq!(
            [BitOp::Set, BitOp::Clear, BitOp::Flip].map(|op| enc(|a| a.bit_op(op, R10, 62))),
            [0xea, 0xf2, 0xfa].map(|rm| [0x49, 0x0f, 0xba, rm, 0x3e])
        );
        assert_eq!(enc(|a| a.bt(true, R10, RCX)), [0x49, 0x0f, 0xa3, 0xca]);
        assert_eq!(enc(|a| a.bt(false, RAX, R9)), [0x44, 0x0f, 0xa3, 0xc8]);
        assert_eq!(
            enc(|a| a.bt_imm(R10.into(), 62)),
            [0x49, 0x0f, 0xba, 0xe2, 0x3e]
        );
        assert_eq!(
            enc(|a| a.bt_imm(mem(RSP, 8).into(), 33)),
            [0x48, 0x0f, 0xba, 0x64, 0x24, 0x08, 0x21]
        );
        assert_eq!(
            enc(|a| a.load64(RAX, mem(RBP, -8))),
            [0x48, 0x8b, 0x45, 0xf8]
        ); // mov rax, [rbp-8]
        assert_eq!(
            enc(|a| a.store64(mem(RBP, -1024), RCX)),
            [0x48, 0x89, 0x8d, 0x00, 0xfc, 0xff, 0xff]
        );
        assert_eq!(
            enc(|a| a.load64(R8, mem(RSP, 16))),
            [0x4c, 0x8b, 0x44, 0x24, 0x10]
        ); // mov r8, [rsp+16]
        assert_eq!(
            enc(|a| a.mov_store(Size::S8, mem(RCX, 3), RAX)),
            [0x88, 0x41, 0x03]
        ); // mov [rcx+3], al
        assert_eq!(
            enc(|a| a.mov_store(Size::S8, mem(RCX, 0), RSI)),
            [0x40, 0x88, 0x31]
        ); // mov [rcx], sil
        assert_eq!(
            enc(|a| a.mov_store(Size::S16, mem(RCX, 0), RAX)),
            [0x66, 0x89, 0x01]
        ); // mov [rcx], ax
        assert_eq!(
            enc(|a| a.alu(true, Alu::Add, RAX, mem(RBP, -16))),
            [0x48, 0x03, 0x45, 0xf0]
        ); // add rax, [rbp-16]
        assert_eq!(enc(|a| a.alu(false, Alu::Cmp, RAX, RCX)), [0x3b, 0xc1]); // cmp eax, ecx
        assert_eq!(
            enc(|a| a.imul_imm(true, RAX, mem(RBP, -16), 31)),
            [0x48, 0x6b, 0x45, 0xf0, 0x1f]
        ); // imul rax, [rbp-16], 31
        assert_eq!(
            enc(|a| a.imul_imm(true, RAX, RCX, 1000)),
            [0x48, 0x69, 0xc1, 0xe8, 0x03, 0x00, 0x00]
        ); // imul rax, rcx, 1000
        assert_eq!(
            enc(|a| a.shift_imm(true, Shift::Shl, RAX, 3)),
            [0x48, 0xc1, 0xe0, 0x03]
        ); // shl rax, 3
        assert_eq!(
            enc(|a| a.shift_imm(false, Shift::Sar, RCX, 5)),
            [0xc1, 0xf9, 0x05]
        ); // sar ecx, 5
        assert_eq!(
            enc(|a| a.shift_imm(true, Shift::Ror, R10, 3)),
            [0x49, 0xc1, 0xca, 0x03]
        ); // ror r10, 3
        assert_eq!(enc(|a| a.mov_load(Size::S64, RCX, RAX)), [0x48, 0x8b, 0xc8]); // mov rcx, rax
        assert_eq!(
            enc(|a| a.alu_imm(false, Alu::And, RCX, 7)),
            [0x83, 0xe1, 0x07]
        ); // and ecx, 7
        assert_eq!(
            enc(|a| a.alu_imm_sized(Size::S8, Alu::Cmp, RAX, 5)),
            [0x80, 0xf8, 5]
        ); // cmp al, 5
        assert_eq!(
            enc(|a| a.alu_imm_sized(Size::S8, Alu::Cmp, RSI, 5)),
            [0x40, 0x80, 0xfe, 5]
        ); // cmp sil, 5
        assert_eq!(
            enc(|a| a.alu_imm_sized(Size::S16, Alu::Cmp, RAX, 5)),
            [0x66, 0x83, 0xf8, 5]
        ); // cmp ax, 5
        assert_eq!(
            enc(|a| a.alu_imm_sized(Size::S16, Alu::Cmp, RAX, 1000)),
            [0x66, 0x81, 0xf8, 0xe8, 0x03]
        ); // cmp ax, 1000
        assert_eq!(
            enc(|a| a.alu_imm(true, Alu::Sub, Gpr(4), 4096)),
            [0x48, 0x81, 0xec, 0x00, 0x10, 0x00, 0x00]
        );
        assert_eq!(
            enc(|a| a.mov_imm32(true, mem(RBP, -8), -1)),
            [0x48, 0xc7, 0x45, 0xf8, 0xff, 0xff, 0xff, 0xff]
        );
        assert_eq!(enc(|a| a.mov_imm32(true, RAX, 42)), [0xb8, 42, 0, 0, 0]); // mov eax, 42 (zero-extends to 64 bits)
        assert_eq!(
            enc(|a| a.mov_imm32(true, R8, 42)),
            [0x41, 0xb8, 42, 0, 0, 0]
        ); // mov r8d, 42
        assert_eq!(
            enc(|a| a.mov_imm32(true, RAX, -1)),
            [0x48, 0xc7, 0xc0, 0xff, 0xff, 0xff, 0xff]
        ); // mov rax, -1 (sign-extended)
        assert_eq!(
            enc(|a| a.mov_imm32(false, RAX, -1)),
            [0xb8, 0xff, 0xff, 0xff, 0xff]
        ); // mov eax, -1
        assert_eq!(enc(|a| a.movzx(Size::S8, RSI, RAX)), [0x0f, 0xb6, 0xf0]); // movzx esi, al (no redundant REX)
        assert_eq!(
            enc(|a| a.movzx(Size::S8, RAX, RSI)),
            [0x40, 0x0f, 0xb6, 0xc6]
        ); // movzx eax, sil
        assert_eq!(
            enc(|a| a.movabs(RAX, 0x1122334455667788)),
            [0x48, 0xb8, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]
        );
        assert_eq!(enc(|a| a.imul(true, RAX, RCX)), [0x48, 0x0f, 0xaf, 0xc1]);
        assert_eq!(enc(|a| a.div(true, true, RCX)), [0x48, 0xf7, 0xf9]); // idiv rcx
        assert_eq!(enc(|a| a.shift_cl(false, Shift::Sar, RAX)), [0xd3, 0xf8]); // sar eax, cl
        assert_eq!(enc(|a| a.setcc(Cond::L, RAX)), [0x0f, 0x9c, 0xc0]); // setl al
        assert_eq!(enc(|a| a.movzx(Size::S8, RAX, RAX)), [0x0f, 0xb6, 0xc0]); // movzx eax, al
        assert_eq!(
            enc(|a| a.movsx(Size::S32, RAX, mem(RBP, -8))),
            [0x48, 0x63, 0x45, 0xf8]
        ); // movsxd rax, [rbp-8]
        assert_eq!(enc(|a| a.test(Size::S8, RAX, RAX)), [0x84, 0xc0]);
        assert_eq!(enc(|a| a.mul_wide(true, false, RCX)), [0x48, 0xf7, 0xe1]); // mul rcx
        assert_eq!(enc(|a| a.mul_wide(false, true, R10)), [0x41, 0xf7, 0xea]); // imul r10d
        assert_eq!(
            enc(|a| a.test_imm(true, R10.into(), 1)),
            [0x41, 0xf6, 0xc2, 1]
        );
        assert_eq!(
            enc(|a| a.test_imm(false, RSI.into(), 255)),
            [0x40, 0xf6, 0xc6, 255]
        );
        assert_eq!(
            enc(|a| a.test_imm(true, R10.into(), 256)),
            [0x49, 0xf7, 0xc2, 0, 1, 0, 0]
        );
        assert_eq!(
            enc(|a| a.mov_imm_sized(Size::S8, mem(RCX, 8), 5)),
            [0xc6, 0x41, 0x08, 5]
        );
        assert_eq!(
            enc(|a| a.mov_imm_sized(Size::S16, mem(RCX, 8), 5)),
            [0x66, 0xc7, 0x41, 0x08, 5, 0]
        );
        assert_eq!(enc(|a| a.cmov(Cond::E, RAX, RCX)), [0x48, 0x0f, 0x44, 0xc1]); // cmove rax, rcx
        assert_eq!(
            enc(|a| a.movsd_load(XMM1, mem(RBP, -8))),
            [0xf2, 0x0f, 0x10, 0x4d, 0xf8]
        );
        assert_eq!(
            enc(|a| a.sse(0x58, XMM0, mem(RBP, -8))),
            [0xf2, 0x0f, 0x58, 0x45, 0xf8]
        ); // addsd
        assert_eq!(enc(|a| a.ucomisd(XMM0, XMM1)), [0x66, 0x0f, 0x2e, 0xc1]);
        assert_eq!(
            enc(|a| a.cvtsi2sd(XMM0, RAX)),
            [0xf2, 0x48, 0x0f, 0x2a, 0xc0]
        );
        assert_eq!(
            enc(|a| a.cvttsd2si(true, RAX, mem(RBP, -8))),
            [0xf2, 0x48, 0x0f, 0x2c, 0x45, 0xf8]
        );
        assert_eq!(
            enc(|a| a.bit_clear_or_flip(true, RAX, 63)),
            [0x48, 0x0f, 0xba, 0xf8, 0x3f]
        ); // btc rax, 63
        assert_eq!(enc(|a| a.call(RAX)), [0xff, 0xd0]);
        assert_eq!(enc(|a| a.call(mem(RAX, 0))), [0xff, 0x10]);
        assert_eq!(enc(|a| a.mov_rbp_rsp()), [0x48, 0x89, 0xe5]);
        assert_eq!(
            enc(|a| a.lea(true, RAX, mem(RBP, -32))),
            [0x48, 0x8d, 0x45, 0xe0]
        );
        assert_eq!(
            enc(|a| a.lea(false, R10, mem(RBX, 8))),
            [0x44, 0x8d, 0x53, 0x08]
        );
        assert_eq!(
            enc(|a| a.movsxd_index4(RAX, RCX, RAX)),
            [0x48, 0x63, 0x04, 0x81]
        ); // movsxd rax, [rcx+rax*4]
        assert_eq!(
            enc(|a| a.movsxd_index4(RDX, R8, R9)),
            [0x4b, 0x63, 0x14, 0x88]
        ); // movsxd rdx, [r8+r9*4]
        assert_eq!(
            enc(|a| a.lea_scaled(R10, R9, 3, 11)),
            [0x4e, 0x8d, 0x14, 0xcd, 0x0b, 0, 0, 0]
        ); // lea r10, [r9*8+11]
        assert_eq!(
            enc(|a| a.lea_sib(true, RAX, RBX, RCX, 0, 0)),
            [0x48, 0x8d, 0x04, 0x0b]
        ); // lea rax, [rbx+rcx]
        assert_eq!(
            enc(|a| a.lea_sib(true, R10, R13, R14, 3, 0)),
            [0x4f, 0x8d, 0x54, 0xf5, 0x00]
        ); // lea r10, [r13+r14*8+0]
        assert_eq!(enc(|a| a.xorps(XMM0, XMM1)), [0x0f, 0x57, 0xc1]);
        assert_eq!(enc(|a| a.andps(XMM0, XMM1)), [0x0f, 0x54, 0xc1]);
        assert_eq!(enc(|a| a.pcmpeqd(XMM1, XMM1)), [0x66, 0x0f, 0x76, 0xc9]);
        assert_eq!(
            enc(|a| a.pshiftq_imm(true, XMM1, 63)),
            [0x66, 0x0f, 0x73, 0xf1, 63]
        );
        assert_eq!(
            enc(|a| a.pshiftq_imm(false, XMM1, 1)),
            [0x66, 0x0f, 0x73, 0xd1, 1]
        );
        assert_eq!(enc(|a| a.jmp_reg(RAX)), [0xff, 0xe0]);
        assert_eq!(
            enc(|a| a.xchg(Size::S64, mem(RCX, 0), RAX)),
            [0x48, 0x87, 0x01]
        );
        assert_eq!(enc(|a| a.xchg(Size::S8, mem(RCX, 0), RAX)), [0x86, 0x01]);
        assert_eq!(
            enc(|a| a.lock_xadd(Size::S32, mem(RCX, 0), RAX)),
            [0xf0, 0x0f, 0xc1, 0x01]
        );
        assert_eq!(
            enc(|a| a.lock_xadd(Size::S16, mem(RCX, 0), RAX)),
            [0xf0, 0x66, 0x0f, 0xc1, 0x01]
        );
        assert_eq!(
            enc(|a| a.lock_cmpxchg(Size::S64, mem(RCX, 0), RDX)),
            [0xf0, 0x48, 0x0f, 0xb1, 0x11]
        );
        assert_eq!(enc(|a| a.mfence()), [0x0f, 0xae, 0xf0]);
        assert_eq!(
            enc(|a| a.roundsd(XMM0, XMM1, 3)),
            [0x66, 0x0f, 0x3a, 0x0b, 0xc1, 0x03]
        );
        assert_eq!(
            enc(|a| a.roundsd(XMM0, mem(RBP, -8), 9)),
            [0x66, 0x0f, 0x3a, 0x0b, 0x45, 0xf8, 0x09]
        );
    }

    #[test]
    fn tables_and_rip_relative() {
        let code = enc(|a| {
            let table = a.new_label();
            let target = a.new_label();
            a.lea_label(RCX, table); // 7 bytes
            a.bind(target);
            a.ud2(); // 2 bytes
            a.bind(table);
            a.table_entry(table, target);
        });
        assert_eq!(
            code,
            [
                0x48, 0x8d, 0x0d, 0x02, 0, 0, 0, 0x0f, 0x0b, 0xfe, 0xff, 0xff, 0xff
            ]
        );
    }

    #[test]
    fn jumps_are_patched() {
        let code = enc(|a| {
            let top = a.new_label();
            let end = a.new_label();
            a.bind(top);
            a.jcc(Cond::E, end); // forward: 6 bytes
            a.jmp(top); // backward: 2 bytes (eb f8)
            a.bind(end);
        });
        assert_eq!(code, [0x0f, 0x84, 0x02, 0, 0, 0, 0xeb, 0xf8]);
    }

    #[test]
    fn short_backward_branch_boundaries() {
        // Backward -128 (short) vs -129 (long).
        for (pad, want_short) in [(126usize, true), (127, false)] {
            let code = enc(|a| {
                let top = a.new_label();
                a.bind(top);
                for _ in 0..pad {
                    a.byte(0x90);
                }
                a.jmp(top);
            });
            assert_eq!(
                (pad, code[pad], code.len()),
                (
                    pad,
                    if want_short { 0xeb } else { 0xe9 },
                    pad + if want_short { 2 } else { 5 }
                )
            );
        }
    }
}
