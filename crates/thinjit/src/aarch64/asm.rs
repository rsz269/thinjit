//! A small AArch64 (ARMv8.0-A) encoder: the instructions the code generator
//! emits and nothing else.
//!
//! Every instruction is a 32-bit little-endian word. Labels are patched in one
//! pass at `finish()`.

/// An integer register (`0..=30`, or `31` for `SP`/`XZR` depending on the
/// instruction).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Gpr(pub(crate) u8);

pub(crate) const X0: Gpr = Gpr(0);
pub(crate) const X1: Gpr = Gpr(1);
pub(crate) const X2: Gpr = Gpr(2);
pub(crate) const X3: Gpr = Gpr(3);
pub(crate) const X4: Gpr = Gpr(4);
pub(crate) const X5: Gpr = Gpr(5);
pub(crate) const X6: Gpr = Gpr(6);
pub(crate) const X7: Gpr = Gpr(7);
pub(crate) const X8: Gpr = Gpr(8);
pub(crate) const X9: Gpr = Gpr(9);
pub(crate) const X10: Gpr = Gpr(10);
pub(crate) const X11: Gpr = Gpr(11);
pub(crate) const X12: Gpr = Gpr(12);
pub(crate) const X13: Gpr = Gpr(13);
pub(crate) const X14: Gpr = Gpr(14);
pub(crate) const X15: Gpr = Gpr(15);
pub(crate) const X16: Gpr = Gpr(16);
pub(crate) const X17: Gpr = Gpr(17);
// x18 is platform-reserved on macOS and Windows ARM64: never allocated.
pub(crate) const X19: Gpr = Gpr(19);
pub(crate) const X20: Gpr = Gpr(20);
pub(crate) const X21: Gpr = Gpr(21);
pub(crate) const X22: Gpr = Gpr(22);
pub(crate) const X23: Gpr = Gpr(23);
pub(crate) const X24: Gpr = Gpr(24);
pub(crate) const X25: Gpr = Gpr(25);
pub(crate) const X26: Gpr = Gpr(26);
pub(crate) const X27: Gpr = Gpr(27);
pub(crate) const X28: Gpr = Gpr(28);
pub(crate) const FP: Gpr = Gpr(29);
pub(crate) const LR: Gpr = Gpr(30);
pub(crate) const SP: Gpr = Gpr(31);
pub(crate) const XZR: Gpr = Gpr(31);

/// A floating-point / SIMD register (`d0`..`d31`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Fpr(pub(crate) u8);

pub(crate) const D0: Fpr = Fpr(0);
pub(crate) const D1: Fpr = Fpr(1);
pub(crate) const D2: Fpr = Fpr(2);
pub(crate) const D3: Fpr = Fpr(3);
pub(crate) const D4: Fpr = Fpr(4);
pub(crate) const D5: Fpr = Fpr(5);
pub(crate) const D6: Fpr = Fpr(6);
pub(crate) const D7: Fpr = Fpr(7);
pub(crate) const D8: Fpr = Fpr(8);
pub(crate) const D9: Fpr = Fpr(9);
pub(crate) const D10: Fpr = Fpr(10);
pub(crate) const D11: Fpr = Fpr(11);
pub(crate) const D12: Fpr = Fpr(12);
pub(crate) const D13: Fpr = Fpr(13);
pub(crate) const D14: Fpr = Fpr(14);
pub(crate) const D15: Fpr = Fpr(15);
pub(crate) const D16: Fpr = Fpr(16);
pub(crate) const D17: Fpr = Fpr(17);
pub(crate) const D18: Fpr = Fpr(18);
pub(crate) const D19: Fpr = Fpr(19);
pub(crate) const D20: Fpr = Fpr(20);
pub(crate) const D21: Fpr = Fpr(21);
pub(crate) const D22: Fpr = Fpr(22);
pub(crate) const D23: Fpr = Fpr(23);
pub(crate) const D24: Fpr = Fpr(24);
pub(crate) const D25: Fpr = Fpr(25);
pub(crate) const D26: Fpr = Fpr(26);
pub(crate) const D27: Fpr = Fpr(27);
pub(crate) const D28: Fpr = Fpr(28);
pub(crate) const D29: Fpr = Fpr(29);
pub(crate) const D30: Fpr = Fpr(30);
pub(crate) const D31: Fpr = Fpr(31);

/// Access width for loads, stores, and atomics.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Size {
    S8 = 0,
    S16 = 1,
    S32 = 2,
    S64 = 3,
}

impl Size {
    pub(crate) fn bytes(self) -> u32 {
        1 << (self as u32)
    }
}

/// AArch64 condition codes. Inverting flips the low bit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Cond(pub(crate) u8);

impl Cond {
    pub(crate) const EQ: Cond = Cond(0x0);
    pub(crate) const NE: Cond = Cond(0x1);
    pub(crate) const HS: Cond = Cond(0x2); // unsigned >= (CS)
    pub(crate) const LO: Cond = Cond(0x3); // unsigned <  (CC)
    pub(crate) const MI: Cond = Cond(0x4); // negative / float <
    pub(crate) const VS: Cond = Cond(0x6); // overflow / float unordered
    pub(crate) const VC: Cond = Cond(0x7); // no overflow / float ordered
    pub(crate) const HI: Cond = Cond(0x8); // unsigned >
    pub(crate) const LS: Cond = Cond(0x9); // unsigned <= / float <=
    pub(crate) const GE: Cond = Cond(0xa); // signed >= / float >=
    pub(crate) const LT: Cond = Cond(0xb); // signed <
    pub(crate) const GT: Cond = Cond(0xc); // signed > / float >
    pub(crate) const LE: Cond = Cond(0xd); // signed <=

    #[inline]
    pub(crate) const fn invert(self) -> Cond {
        Cond(self.0 ^ 1)
    }

    /// Flags (N, Z, C, V from bit 3 down) under which the condition is `truth`.
    pub(crate) const fn nzcv(self, truth: bool) -> u32 {
        const N: u32 = 8;
        const Z: u32 = 4;
        const C: u32 = 2;
        const V: u32 = 1;
        // For when it holds and when not, the even one of each two.
        let (yes, no) = match self.0 >> 1 {
            0 => (Z, 0),
            1 => (C, 0),
            2 => (N, 0),
            3 => (V, 0),
            4 => (C, 0),
            5 => (0, N),
            _ => (0, Z),
        };
        if truth == (self.0 & 1 == 0) { yes } else { no }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Label(u32);

#[derive(Clone, Copy, Debug)]
enum FixupKind {
    /// 26-bit word-offset branch (`b`, `bl`).
    B26,
    /// 19-bit word-offset branch (`b.cond`, `cbz`, `cbnz`).
    B19,
    /// 14-bit word-offset branch (`tbz`, `tbnz`).
    B14,
    /// 21-bit byte-offset `adr`.
    Adr21,
    /// 32-bit signed byte offset from `base` (for jump tables).
    TableEntry { base: u32 },
}

#[derive(Clone, Copy, Debug)]
struct Fixup {
    at: u32,
    target: Label,
    kind: FixupKind,
}

#[derive(Default)]
pub(crate) struct Asm {
    code: Vec<u8>,
    labels: Vec<Option<u32>>,
    fixups: Vec<Fixup>,
    /// The literal pool, placed after the code: each entry's label, its
    /// value, and whether loads of the same value may share it.
    lits: Vec<(Label, u64, bool)>,
    /// A `tbz` did not reach its target (`finish_into`).
    pub(crate) too_far: bool,
}

#[inline]
const fn sf(w64: bool) -> u32 {
    if w64 { 1 << 31 } else { 0 }
}

impl Asm {
    pub(crate) fn clear(&mut self) {
        self.code.clear();
        self.labels.clear();
        self.fixups.clear();
        self.lits.clear();
        self.too_far = false;
    }

    /// Byte offset where `label` was bound.
    #[inline]
    pub(crate) fn offset(&self, label: Label) -> u32 {
        self.labels[label.0 as usize].expect("label must be bound")
    }

    /// `ldr rt, =value` from the literal pool: `xN` (`fp` false) or `dN`.
    /// Literals that are `shared` are given once per function (looked up
    /// among the first 64); a call target is not, so that it can be patched.
    pub(crate) fn ldr_lit(&mut self, rt: u8, fp: bool, value: u64, shared: bool) {
        let found = if shared {
            self.lits
                .iter()
                .take(64)
                .find(|&&(_, v, s)| s && v == value)
                .map(|&(l, _, _)| l)
        } else {
            None
        };
        let label = match found {
            Some(l) => l,
            None => {
                let l = self.new_label();
                self.lits.push((l, value, shared));
                l
            }
        };
        self.fixups.push(Fixup {
            at: self.pos(),
            target: label,
            kind: FixupKind::B19,
        });
        let op = if fp { 0x5c00_0000 } else { 0x5800_0000 };
        self.emit(op | rt as u32);
    }

    /// Places the literal pool, 8-byte aligned, after the code; gives where
    /// it is, if there is one.
    pub(crate) fn emit_pool(&mut self) -> Option<(u32, u32)> {
        if self.lits.is_empty() {
            return None;
        }
        let start = self.pos();
        if !start.is_multiple_of(8) {
            self.emit(0); // udf
        }
        for k in 0..self.lits.len() {
            let (l, v, _) = self.lits[k];
            self.bind(l);
            self.code.extend_from_slice(&v.to_le_bytes());
        }
        Some((start, self.pos()))
    }

    #[inline]
    pub(crate) fn pos(&self) -> u32 {
        self.code.len() as u32
    }

    #[inline]
    pub(crate) fn emit(&mut self, inst: u32) {
        self.code.extend_from_slice(&inst.to_le_bytes());
    }

    pub(crate) fn new_label(&mut self) -> Label {
        let id = self.labels.len() as u32;
        self.labels.push(None);
        Label(id)
    }

    /// Whether `label` is at a place in the code before.
    pub(crate) fn is_bound(&self, label: Label) -> bool {
        self.labels[label.0 as usize].is_some()
    }

    pub(crate) fn bind(&mut self, label: Label) {
        debug_assert!(self.labels[label.0 as usize].is_none());
        self.labels[label.0 as usize] = Some(self.pos());
    }

    /// Patches all label fixups and copies the finished code into `out`.
    pub(crate) fn finish_into(&mut self, out: &mut Vec<u8>) -> Result<(), crate::Error> {
        for &f in &self.fixups {
            let target = self.labels[f.target.0 as usize].expect("unbound label");
            let at = f.at as usize;
            match f.kind {
                FixupKind::B26 => {
                    let diff = (target as i64 - f.at as i64) >> 2;
                    if !(-(1 << 25)..(1 << 25)).contains(&diff) {
                        return Err(crate::Error::Unsupported(
                            "branch target out of 26-bit range".into(),
                        ));
                    }
                    let mut w = u32::from_le_bytes(self.code[at..at + 4].try_into().unwrap());
                    w |= (diff as u32) & 0x03ff_ffff;
                    self.code[at..at + 4].copy_from_slice(&w.to_le_bytes());
                }
                FixupKind::B19 => {
                    let diff = (target as i64 - f.at as i64) >> 2;
                    if !(-(1 << 18)..(1 << 18)).contains(&diff) {
                        return Err(crate::Error::Unsupported(
                            "conditional branch target out of 19-bit range".into(),
                        ));
                    }
                    let mut w = u32::from_le_bytes(self.code[at..at + 4].try_into().unwrap());
                    w |= ((diff as u32) & 0x7ffff) << 5;
                    self.code[at..at + 4].copy_from_slice(&w.to_le_bytes());
                }
                FixupKind::B14 => {
                    let diff = (target as i64 - f.at as i64) >> 2;
                    if !(-(1 << 13)..(1 << 13)).contains(&diff) {
                        self.too_far = true;
                        return Err(crate::Error::Unsupported(
                            "bit test target out of 14-bit range".into(),
                        ));
                    }
                    let mut w = u32::from_le_bytes(self.code[at..at + 4].try_into().unwrap());
                    w |= ((diff as u32) & 0x3fff) << 5;
                    self.code[at..at + 4].copy_from_slice(&w.to_le_bytes());
                }
                FixupKind::Adr21 => {
                    let diff = target as i64 - f.at as i64;
                    if !(-(1 << 20)..(1 << 20)).contains(&diff) {
                        return Err(crate::Error::Unsupported(
                            "adr target out of 21-bit range".into(),
                        ));
                    }
                    let u = diff as u32;
                    let mut w = u32::from_le_bytes(self.code[at..at + 4].try_into().unwrap());
                    w |= ((u & 3) << 29) | (((u >> 2) & 0x7ffff) << 5);
                    self.code[at..at + 4].copy_from_slice(&w.to_le_bytes());
                }
                FixupKind::TableEntry { base } => {
                    let diff = (target as i64 - base as i64) as i32;
                    self.code[at..at + 4].copy_from_slice(&diff.to_le_bytes());
                }
            }
        }
        out.clear();
        out.extend_from_slice(&self.code);
        Ok(())
    }

    // ---- Integer add / sub ----

    #[inline]
    pub(crate) fn add_reg(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x0b00_0000 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn adds_reg(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x2b00_0000 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn sub_reg(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x4b00_0000 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn subs_reg(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x6b00_0000 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn add_imm(&mut self, w64: bool, rd: Gpr, rn: Gpr, imm12: u32, shift12: bool) {
        debug_assert!(imm12 < 4096);
        let sh = if shift12 { 1 << 22 } else { 0 };
        self.emit(sf(w64) | 0x1100_0000 | sh | (imm12 << 10) | ((rn.0 as u32) << 5) | rd.0 as u32);
    }

    #[inline]
    pub(crate) fn adds_imm(&mut self, w64: bool, rd: Gpr, rn: Gpr, imm12: u32, shift12: bool) {
        debug_assert!(imm12 < 4096);
        let sh = if shift12 { 1 << 22 } else { 0 };
        self.emit(sf(w64) | 0x3100_0000 | sh | (imm12 << 10) | ((rn.0 as u32) << 5) | rd.0 as u32);
    }

    #[inline]
    pub(crate) fn sub_imm(&mut self, w64: bool, rd: Gpr, rn: Gpr, imm12: u32, shift12: bool) {
        debug_assert!(imm12 < 4096);
        let sh = if shift12 { 1 << 22 } else { 0 };
        self.emit(sf(w64) | 0x5100_0000 | sh | (imm12 << 10) | ((rn.0 as u32) << 5) | rd.0 as u32);
    }

    #[inline]
    pub(crate) fn subs_imm(&mut self, w64: bool, rd: Gpr, rn: Gpr, imm12: u32, shift12: bool) {
        debug_assert!(imm12 < 4096);
        let sh = if shift12 { 1 << 22 } else { 0 };
        self.emit(sf(w64) | 0x7100_0000 | sh | (imm12 << 10) | ((rn.0 as u32) << 5) | rd.0 as u32);
    }

    #[inline]
    pub(crate) fn cmp_reg(&mut self, w64: bool, rn: Gpr, rm: Gpr) {
        self.subs_reg(w64, XZR, rn, rm);
    }

    #[inline]
    pub(crate) fn cmp_imm(&mut self, w64: bool, rn: Gpr, imm12: u32) {
        self.subs_imm(w64, XZR, rn, imm12, false);
    }

    /// `ccmn rn, #imm5, #nzcv, on`: compares with `-imm5` if `on` holds, else
    /// sets the flags to `nzcv`, as `ccmp` does.
    #[inline]
    pub(crate) fn ccmn_imm(&mut self, w64: bool, rn: Gpr, imm5: u32, nzcv: u32, on: Cond) {
        self.cond_compare(0x3a40_0800, w64, rn, imm5, nzcv, on);
    }

    /// `ccmp rn, rm, #nzcv, on`.
    #[inline]
    pub(crate) fn ccmp_reg(&mut self, w64: bool, rn: Gpr, rm: Gpr, nzcv: u32, on: Cond) {
        self.cond_compare(0x7a40_0000, w64, rn, rm.0 as u32, nzcv, on);
    }

    #[inline]
    fn cond_compare(&mut self, op: u32, w64: bool, rn: Gpr, y: u32, nzcv: u32, on: Cond) {
        debug_assert!(y < 32 && nzcv < 16);
        self.emit(sf(w64) | op | y << 16 | u32::from(on.0) << 12 | (rn.0 as u32) << 5 | nzcv);
    }

    /// `fccmp dn, dm, #nzcv, on`.
    #[inline]
    pub(crate) fn fccmp(&mut self, dn: Fpr, dm: Fpr, nzcv: u32, on: Cond) {
        debug_assert!(nzcv < 16);
        let regs = u32::from(dm.0) << 16 | u32::from(dn.0) << 5;
        self.emit(0x1e60_0400 | u32::from(on.0) << 12 | regs | nzcv);
    }

    #[inline]
    pub(crate) fn cmn_imm(&mut self, w64: bool, rn: Gpr, imm12: u32) {
        self.adds_imm(w64, XZR, rn, imm12, false);
    }

    #[inline]
    pub(crate) fn neg(&mut self, w64: bool, rd: Gpr, rm: Gpr) {
        self.sub_reg(w64, rd, XZR, rm);
    }

    // ---- Logical ----

    #[inline]
    pub(crate) fn and_reg(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x0a00_0000 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn orr_reg(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x2a00_0000 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn eor_reg(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x4a00_0000 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn mvn(&mut self, w64: bool, rd: Gpr, rm: Gpr) {
        // ORN rd, xzr, rm
        self.emit(sf(w64) | 0x2a20_03e0 | ((rm.0 as u32) << 16) | rd.0 as u32);
    }

    #[inline]
    pub(crate) fn orr_imm_raw(&mut self, w64: bool, rd: Gpr, rn: Gpr, n: u8, immr: u8, imms: u8) {
        debug_assert!((w64 || n == 0) && n < 2 && immr < 64 && imms < 64);
        self.emit(
            sf(w64)
                | 0x3200_0000
                | ((n as u32) << 22)
                | ((immr as u32) << 16)
                | ((imms as u32) << 10)
                | ((rn.0 as u32) << 5)
                | rd.0 as u32,
        );
    }

    /// An add/sub/logical instruction on a shifted register:
    /// `op rd, rn, rm, shift #amount`, `base` its opcode (`ADD_SH` and so on).
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn alu_shifted(
        &mut self,
        base: u32,
        w64: bool,
        rd: Gpr,
        rn: Gpr,
        rm: Gpr,
        shift: Shift,
        amount: u8,
    ) {
        debug_assert!(amount < if w64 { 64 } else { 32 });
        debug_assert!(
            shift != Shift::Ror || !matches!(base, ADD_SH | SUB_SH | 0x6b00_0000),
            "ROR is unallocated for ADD/SUB/CMP shifted register"
        );
        self.emit(
            sf(w64)
                | base
                | ((shift as u32) << 22)
                | ((rm.0 as u32) << 16)
                | ((amount as u32) << 10)
                | ((rn.0 as u32) << 5)
                | rd.0 as u32,
        );
    }

    /// `lsl rd, rn, #shift` (`ubfm`).
    #[inline]
    pub(crate) fn lsl_imm(&mut self, w64: bool, rd: Gpr, rn: Gpr, shift: u8) {
        let bits = if w64 { 64 } else { 32 };
        let s = shift & (bits - 1);
        if s == 0 {
            self.mov_reg(w64, rd, rn);
        } else {
            self.ubfm(w64, rd, rn, (bits - s) & (bits - 1), bits - 1 - s);
        }
    }

    /// `lsr rd, rn, #shift` (`ubfm`).
    #[inline]
    pub(crate) fn lsr_imm(&mut self, w64: bool, rd: Gpr, rn: Gpr, shift: u8) {
        let bits = if w64 { 64 } else { 32 };
        let s = shift & (bits - 1);
        if s == 0 {
            self.mov_reg(w64, rd, rn);
        } else {
            self.ubfm(w64, rd, rn, s, bits - 1);
        }
    }

    /// A logical instruction with a bitmask immediate: `base` is `AND_IMM`,
    /// `ORR_IMM`, `EOR_IMM` or `ANDS_IMM`; `(n, immr, imms)` from
    /// `encode_logical_imm`.
    #[inline]
    pub(crate) fn logical_imm(
        &mut self,
        base: u32,
        w64: bool,
        rd: Gpr,
        rn: Gpr,
        (n, immr, imms): (u8, u8, u8),
    ) {
        debug_assert!((w64 || n == 0) && n < 2 && immr < 64 && imms < 64);
        self.emit(
            sf(w64)
                | base
                | ((n as u32) << 22)
                | ((immr as u32) << 16)
                | ((imms as u32) << 10)
                | ((rn.0 as u32) << 5)
                | rd.0 as u32,
        );
    }

    /// `cmp rn, rm, shift #amount`.
    #[inline]
    pub(crate) fn cmp_shifted(&mut self, w64: bool, rn: Gpr, rm: Gpr, shift: Shift, amount: u8) {
        self.alu_shifted(0x6b00_0000, w64, XZR, rn, rm, shift, amount);
    }

    /// `cmp xn, wm, sxtw`: `xn` against the sign extension of `wm`'s low half.
    #[inline]
    pub(crate) fn cmp_extended_sxtw(&mut self, rn: Gpr, rm: Gpr) {
        self.emit(0xeb20_c000 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | 0x1f);
    }

    /// `tst rn, rm` (`ands xzr, rn, rm`).
    #[inline]
    pub(crate) fn tst_reg(&mut self, w64: bool, rn: Gpr, rm: Gpr) {
        self.alu_shifted(ANDS_SH, w64, XZR, rn, rm, Shift::Lsl, 0);
    }

    /// `umulh rd, rn, rm`.
    #[inline]
    pub(crate) fn umulh(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(0x9bc0_7c00 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32);
    }

    /// `csinc rd, rn, rm, cc`: `cc ? rn : rm + 1`.
    #[inline]
    pub(crate) fn csinc(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr, cc: Cond) {
        self.emit(
            sf(w64)
                | 0x1a80_0400
                | ((rm.0 as u32) << 16)
                | ((cc.0 as u32) << 12)
                | ((rn.0 as u32) << 5)
                | rd.0 as u32,
        );
    }

    /// `fmov dd, #imm` for a double `encode_fmov_imm` accepts.
    #[inline]
    pub(crate) fn fmov_imm(&mut self, dd: Fpr, imm8: u8) {
        self.emit(0x1e60_1000 | ((imm8 as u32) << 13) | dd.0 as u32);
    }

    /// Stores `size` bytes from `rt` to `[rn + rm (<< size, if scaled)]`.
    pub(crate) fn str_reg(&mut self, size: Size, rt: Gpr, rn: Gpr, rm: Gpr, scaled: bool) {
        let sz = size as u32;
        let s = if scaled { 1 << 12 } else { 0 };
        self.emit(
            (sz << 30)
                | 0x3820_6800
                | ((rm.0 as u32) << 16)
                | s
                | ((rn.0 as u32) << 5)
                | rt.0 as u32,
        );
    }

    /// `ldr dt, [rn + rm (<< 3, if scaled)]`.
    pub(crate) fn fldr_reg(&mut self, dt: Fpr, rn: Gpr, rm: Gpr, scaled: bool) {
        let s = if scaled { 1 << 12 } else { 0 };
        self.emit(0xfc60_6800 | ((rm.0 as u32) << 16) | s | ((rn.0 as u32) << 5) | dt.0 as u32);
    }

    /// `str dt, [rn + rm (<< 3, if scaled)]`.
    pub(crate) fn fstr_reg(&mut self, dt: Fpr, rn: Gpr, rm: Gpr, scaled: bool) {
        let s = if scaled { 1 << 12 } else { 0 };
        self.emit(0xfc20_6800 | ((rm.0 as u32) << 16) | s | ((rn.0 as u32) << 5) | dt.0 as u32);
    }

    // ---- Moves & immediates ----

    /// `mov rd, rm` for general registers (not SP).
    #[inline]
    pub(crate) fn mov_reg(&mut self, w64: bool, rd: Gpr, rm: Gpr) {
        if w64 && rd == rm {
            return;
        }
        self.orr_reg(w64, rd, XZR, rm);
    }

    /// `mov rd, rn` where either register may be `SP`.
    #[inline]
    pub(crate) fn mov_sp(&mut self, rd: Gpr, rn: Gpr) {
        self.add_imm(true, rd, rn, 0, false);
    }

    #[inline]
    pub(crate) fn movz(&mut self, w64: bool, rd: Gpr, imm16: u16, hw: u8) {
        debug_assert!(hw < if w64 { 4 } else { 2 });
        self.emit(
            sf(w64) | 0x5280_0000 | ((hw as u32) << 21) | ((imm16 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn movn(&mut self, w64: bool, rd: Gpr, imm16: u16, hw: u8) {
        debug_assert!(hw < if w64 { 4 } else { 2 });
        self.emit(
            sf(w64) | 0x1280_0000 | ((hw as u32) << 21) | ((imm16 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn movk(&mut self, w64: bool, rd: Gpr, imm16: u16, hw: u8) {
        debug_assert!(hw < if w64 { 4 } else { 2 });
        self.emit(
            sf(w64) | 0x7280_0000 | ((hw as u32) << 21) | ((imm16 as u32) << 5) | rd.0 as u32,
        );
    }

    /// Materializes any 64-bit constant into `rd` in 1..=4 instructions.
    pub(crate) fn mov_imm64(&mut self, rd: Gpr, val: u64) {
        debug_assert!(imm64_insts(val) >= 1);
        if let Some((n, immr, imms)) = encode_logical_imm(true, val) {
            self.orr_imm_raw(true, rd, XZR, n, immr, imms);
            return;
        }
        let chunks = [
            val as u16,
            (val >> 16) as u16,
            (val >> 32) as u16,
            (val >> 48) as u16,
        ];
        let zeros = chunks.iter().filter(|&&c| c == 0).count();
        let ones = chunks.iter().filter(|&&c| c == 0xffff).count();
        if ones > zeros {
            let mut first = true;
            for (i, &c) in chunks.iter().enumerate() {
                if c != 0xffff {
                    if first {
                        self.movn(true, rd, !c, i as u8);
                        first = false;
                    } else {
                        self.movk(true, rd, c, i as u8);
                    }
                }
            }
            if first {
                self.movn(true, rd, 0, 0);
            }
        } else {
            let mut first = true;
            for (i, &c) in chunks.iter().enumerate() {
                if c != 0 {
                    if first {
                        self.movz(true, rd, c, i as u8);
                        first = false;
                    } else {
                        self.movk(true, rd, c, i as u8);
                    }
                }
            }
            if first {
                self.movz(true, rd, 0, 0);
            }
        }
    }

    /// Materializes a 32-bit constant into `wd` (zeroing the upper 32 bits).
    pub(crate) fn mov_imm32(&mut self, rd: Gpr, val: u32) {
        let lo = val as u16;
        let hi = (val >> 16) as u16;
        if hi == 0 {
            self.movz(false, rd, lo, 0);
        } else if lo == 0 {
            self.movz(false, rd, hi, 1);
        } else if hi == 0xffff {
            self.movn(false, rd, !lo, 0);
        } else if let Some((n, immr, imms)) = encode_logical_imm(false, val as u64) {
            self.orr_imm_raw(false, rd, XZR, n, immr, imms);
        } else {
            self.movz(false, rd, lo, 0);
            self.movk(false, rd, hi, 1);
        }
    }

    /// Adds a signed byte offset to `rn` into `rd` (`rn` may be `SP` or `FP`).
    /// Uses `scratch` if the offset does not fit in a single `add`/`sub` imm.
    pub(crate) fn add_offset(&mut self, rd: Gpr, rn: Gpr, offset: i64, scratch: Gpr) {
        if offset == 0 {
            if rd != rn {
                self.mov_sp(rd, rn);
            }
            return;
        }
        let abs = offset.unsigned_abs();
        if abs < 4096 {
            if offset > 0 {
                self.add_imm(true, rd, rn, abs as u32, false);
            } else {
                self.sub_imm(true, rd, rn, abs as u32, false);
            }
        } else if abs < (4096 << 12) && (abs & 0xfff) == 0 {
            if offset > 0 {
                self.add_imm(true, rd, rn, (abs >> 12) as u32, true);
            } else {
                self.sub_imm(true, rd, rn, (abs >> 12) as u32, true);
            }
        } else if abs < (4096 << 12) {
            // Two-step add/sub: high 12 bits then low 12 bits.
            let hi = (abs >> 12) as u32;
            let lo = (abs & 0xfff) as u32;
            if offset > 0 {
                self.add_imm(true, rd, rn, hi, true);
                self.add_imm(true, rd, rd, lo, false);
            } else {
                self.sub_imm(true, rd, rn, hi, true);
                self.sub_imm(true, rd, rd, lo, false);
            }
        } else {
            debug_assert!(scratch != SP && rn != scratch);
            self.mov_imm64(scratch, offset as u64);
            // Extended-register `add rd, rn, scratch, uxtx` so `rd`/`rn == 31`
            // always refers to `SP`, never `XZR`.
            self.emit(
                0x8b20_6000 | ((scratch.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
            );
        }
    }

    // ---- Multiply / Divide ----

    #[inline]
    pub(crate) fn mul(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x1b00_7c00 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    /// `rd = ra + rn * rm`.
    #[inline]
    pub(crate) fn madd(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr, ra: Gpr) {
        self.emit(
            sf(w64)
                | 0x1b00_0000
                | u32::from(rm.0) << 16
                | u32::from(ra.0) << 10
                | u32::from(rn.0) << 5
                | u32::from(rd.0),
        );
    }

    #[inline]
    pub(crate) fn msub(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr, ra: Gpr) {
        self.emit(
            sf(w64)
                | 0x1b00_8000
                | ((rm.0 as u32) << 16)
                | ((ra.0 as u32) << 10)
                | ((rn.0 as u32) << 5)
                | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn smull(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(0x9b20_7c00 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32);
    }

    #[inline]
    pub(crate) fn umull(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(0x9ba0_7c00 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32);
    }

    #[inline]
    pub(crate) fn smulh(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(0x9b40_7c00 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32);
    }

    #[inline]
    pub(crate) fn sdiv(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x1ac0_0c00 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn udiv(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x1ac0_0800 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    // ---- Shifts & Extensions ----

    #[inline]
    pub(crate) fn lslv(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x1ac0_2000 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn lsrv(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x1ac0_2400 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn rorv(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x1ac0_2c00 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn asrv(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr) {
        self.emit(
            sf(w64) | 0x1ac0_2800 | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn ubfm(&mut self, w64: bool, rd: Gpr, rn: Gpr, immr: u8, imms: u8) {
        let limit = if w64 { 64 } else { 32 };
        debug_assert!(immr < limit && imms < limit);
        let n = if w64 { 1 << 22 } else { 0 };
        self.emit(
            sf(w64)
                | 0x5300_0000
                | n
                | ((immr as u32) << 16)
                | ((imms as u32) << 10)
                | ((rn.0 as u32) << 5)
                | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn sbfm(&mut self, w64: bool, rd: Gpr, rn: Gpr, immr: u8, imms: u8) {
        let limit = if w64 { 64 } else { 32 };
        debug_assert!(immr < limit && imms < limit);
        let n = if w64 { 1 << 22 } else { 0 };
        self.emit(
            sf(w64)
                | 0x1300_0000
                | n
                | ((immr as u32) << 16)
                | ((imms as u32) << 10)
                | ((rn.0 as u32) << 5)
                | rd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn asr_imm(&mut self, w64: bool, rd: Gpr, rn: Gpr, shift: u8) {
        let bits = if w64 { 64 } else { 32 };
        let s = shift & (bits - 1);
        if s == 0 {
            self.mov_reg(w64, rd, rn);
        } else {
            self.sbfm(w64, rd, rn, s, bits - 1);
        }
    }

    #[inline]
    pub(crate) fn uxtb(&mut self, rd: Gpr, rn: Gpr) {
        self.ubfm(false, rd, rn, 0, 7);
    }

    #[inline]
    pub(crate) fn uxth(&mut self, rd: Gpr, rn: Gpr) {
        self.ubfm(false, rd, rn, 0, 15);
    }

    #[inline]
    pub(crate) fn sxtb(&mut self, w64: bool, rd: Gpr, rn: Gpr) {
        self.sbfm(w64, rd, rn, 0, 7);
    }

    #[inline]
    pub(crate) fn sxth(&mut self, w64: bool, rd: Gpr, rn: Gpr) {
        self.sbfm(w64, rd, rn, 0, 15);
    }

    #[inline]
    pub(crate) fn sxtw(&mut self, rd: Gpr, rn: Gpr) {
        self.sbfm(true, rd, rn, 0, 31);
    }

    // ---- Conditional select ----

    #[inline]
    pub(crate) fn cset(&mut self, w64: bool, rd: Gpr, cc: Cond) {
        let inv = cc.invert().0 as u32;
        self.emit(sf(w64) | 0x1a9f_07e0 | (inv << 12) | rd.0 as u32);
    }

    #[inline]
    pub(crate) fn csel(&mut self, w64: bool, rd: Gpr, rn: Gpr, rm: Gpr, cc: Cond) {
        self.emit(
            sf(w64)
                | 0x1a80_0000
                | ((rm.0 as u32) << 16)
                | ((cc.0 as u32) << 12)
                | ((rn.0 as u32) << 5)
                | rd.0 as u32,
        );
    }

    // ---- Memory ----

    /// Loads `size` bytes from `[rn + offset]` into `rt`, optionally sign-extending
    /// to 64-bit (`signed && size != S64`). Uses `scratch` if `offset` does not
    /// fit in `ldr` (unsigned scaled) or `ldur` (signed 9-bit).
    pub(crate) fn ldr_off(
        &mut self,
        size: Size,
        signed: bool,
        rt: Gpr,
        rn: Gpr,
        offset: i32,
        scratch: Gpr,
    ) {
        let sz = size as u32;
        let opc: u32 = if signed && size != Size::S64 { 2 } else { 1 };
        let scale = size.bytes() as i32;
        if offset >= 0 && (offset % scale) == 0 && (offset / scale) < 4096 {
            let imm12 = (offset / scale) as u32;
            self.emit(
                (sz << 30)
                    | 0x3900_0000
                    | (opc << 22)
                    | (imm12 << 10)
                    | ((rn.0 as u32) << 5)
                    | rt.0 as u32,
            );
        } else if (-256..=255).contains(&offset) {
            let imm9 = (offset as u32) & 0x1ff;
            self.emit(
                (sz << 30)
                    | 0x3800_0000
                    | (opc << 22)
                    | (imm9 << 12)
                    | ((rn.0 as u32) << 5)
                    | rt.0 as u32,
            );
        } else {
            self.add_offset(scratch, rn, offset as i64, scratch);
            self.emit(
                (sz << 30) | 0x3900_0000 | (opc << 22) | ((scratch.0 as u32) << 5) | rt.0 as u32,
            );
        }
    }

    /// Stores `size` bytes from `rt` to `[rn + offset]`.
    pub(crate) fn str_off(&mut self, size: Size, rt: Gpr, rn: Gpr, offset: i32, scratch: Gpr) {
        let sz = size as u32;
        let scale = size.bytes() as i32;
        if offset >= 0 && (offset % scale) == 0 && (offset / scale) < 4096 {
            let imm12 = (offset / scale) as u32;
            self.emit(
                (sz << 30) | 0x3900_0000 | (imm12 << 10) | ((rn.0 as u32) << 5) | rt.0 as u32,
            );
        } else if (-256..=255).contains(&offset) {
            let imm9 = (offset as u32) & 0x1ff;
            self.emit((sz << 30) | 0x3800_0000 | (imm9 << 12) | ((rn.0 as u32) << 5) | rt.0 as u32);
        } else {
            self.add_offset(scratch, rn, offset as i64, scratch);
            self.emit((sz << 30) | 0x3900_0000 | ((scratch.0 as u32) << 5) | rt.0 as u32);
        }
    }

    /// Register-offset load: `ldr rt, [rn, rm (, lsl #size)]`.
    pub(crate) fn ldr_reg(
        &mut self,
        size: Size,
        signed: bool,
        rt: Gpr,
        rn: Gpr,
        rm: Gpr,
        scaled: bool,
    ) {
        let sz = size as u32;
        let opc: u32 = if signed && size != Size::S64 { 2 } else { 1 };
        let s = if scaled { 1 << 12 } else { 0 };
        self.emit(
            (sz << 30)
                | 0x3820_6800
                | (opc << 22)
                | ((rm.0 as u32) << 16)
                | s
                | ((rn.0 as u32) << 5)
                | rt.0 as u32,
        );
    }

    /// `stp rt1, rt2, [rn, #offset]!` (64-bit, pre-indexed, `offset` multiple of 8 in -512..=504).
    #[inline]
    pub(crate) fn stp_pre(&mut self, rt1: Gpr, rt2: Gpr, rn: Gpr, offset: i32) {
        debug_assert!(offset % 8 == 0 && (-512..=504).contains(&offset));
        let imm7 = ((offset / 8) as u32) & 0x7f;
        self.emit(
            0xa980_0000
                | (imm7 << 15)
                | ((rt2.0 as u32) << 10)
                | ((rn.0 as u32) << 5)
                | rt1.0 as u32,
        );
    }

    /// `ldp rt1, rt2, [rn], #offset` (64-bit, post-indexed, `offset` multiple of 8 in -512..=504).
    #[inline]
    pub(crate) fn ldp_post(&mut self, rt1: Gpr, rt2: Gpr, rn: Gpr, offset: i32) {
        debug_assert!(rt1 != rt2 && offset % 8 == 0 && (-512..=504).contains(&offset));
        let imm7 = ((offset / 8) as u32) & 0x7f;
        self.emit(
            0xa8c0_0000
                | (imm7 << 15)
                | ((rt2.0 as u32) << 10)
                | ((rn.0 as u32) << 5)
                | rt1.0 as u32,
        );
    }

    /// `stp rt1, rt2, [rn, #offset]` (64-bit, signed offset multiple of 8 in -512..=504).
    #[inline]
    pub(crate) fn stp_off(&mut self, rt1: Gpr, rt2: Gpr, rn: Gpr, offset: i32) {
        debug_assert!(offset % 8 == 0 && (-512..=504).contains(&offset));
        let imm7 = ((offset / 8) as u32) & 0x7f;
        self.emit(
            0xa900_0000
                | (imm7 << 15)
                | ((rt2.0 as u32) << 10)
                | ((rn.0 as u32) << 5)
                | rt1.0 as u32,
        );
    }

    /// `ldp rt1, rt2, [rn, #offset]` (64-bit, signed offset multiple of 8 in -512..=504).
    #[inline]
    pub(crate) fn ldp_off(&mut self, rt1: Gpr, rt2: Gpr, rn: Gpr, offset: i32) {
        debug_assert!(rt1 != rt2 && offset % 8 == 0 && (-512..=504).contains(&offset));
        let imm7 = ((offset / 8) as u32) & 0x7f;
        self.emit(
            0xa940_0000
                | (imm7 << 15)
                | ((rt2.0 as u32) << 10)
                | ((rn.0 as u32) << 5)
                | rt1.0 as u32,
        );
    }

    // ---- Float memory & arithmetic (`f64`) ----

    /// `stp dt1, dt2, [rn, #offset]` (signed offset multiple of 8 in -512..=504).
    #[inline]
    pub(crate) fn fstp_off(&mut self, dt1: Fpr, dt2: Fpr, rn: Gpr, offset: i32) {
        debug_assert!(offset % 8 == 0 && (-512..=504).contains(&offset));
        let imm7 = ((offset / 8) as u32) & 0x7f;
        self.emit(
            0x6d00_0000
                | (imm7 << 15)
                | ((dt2.0 as u32) << 10)
                | ((rn.0 as u32) << 5)
                | dt1.0 as u32,
        );
    }

    /// `ldp dt1, dt2, [rn, #offset]` (signed offset multiple of 8 in -512..=504).
    #[inline]
    pub(crate) fn fldp_off(&mut self, dt1: Fpr, dt2: Fpr, rn: Gpr, offset: i32) {
        debug_assert!(dt1 != dt2 && offset % 8 == 0 && (-512..=504).contains(&offset));
        let imm7 = ((offset / 8) as u32) & 0x7f;
        self.emit(
            0x6d40_0000
                | (imm7 << 15)
                | ((dt2.0 as u32) << 10)
                | ((rn.0 as u32) << 5)
                | dt1.0 as u32,
        );
    }

    pub(crate) fn fldr_off(&mut self, dt: Fpr, rn: Gpr, offset: i32, scratch: Gpr) {
        if offset >= 0 && (offset % 8) == 0 && (offset / 8) < 4096 {
            let imm12 = (offset / 8) as u32;
            self.emit(0xfd40_0000 | (imm12 << 10) | ((rn.0 as u32) << 5) | dt.0 as u32);
        } else if (-256..=255).contains(&offset) {
            let imm9 = (offset as u32) & 0x1ff;
            self.emit(0xfc40_0000 | (imm9 << 12) | ((rn.0 as u32) << 5) | dt.0 as u32);
        } else {
            self.add_offset(scratch, rn, offset as i64, scratch);
            self.emit(0xfd40_0000 | ((scratch.0 as u32) << 5) | dt.0 as u32);
        }
    }

    pub(crate) fn fstr_off(&mut self, dt: Fpr, rn: Gpr, offset: i32, scratch: Gpr) {
        if offset >= 0 && (offset % 8) == 0 && (offset / 8) < 4096 {
            let imm12 = (offset / 8) as u32;
            self.emit(0xfd00_0000 | (imm12 << 10) | ((rn.0 as u32) << 5) | dt.0 as u32);
        } else if (-256..=255).contains(&offset) {
            let imm9 = (offset as u32) & 0x1ff;
            self.emit(0xfc00_0000 | (imm9 << 12) | ((rn.0 as u32) << 5) | dt.0 as u32);
        } else {
            self.add_offset(scratch, rn, offset as i64, scratch);
            self.emit(0xfd00_0000 | ((scratch.0 as u32) << 5) | dt.0 as u32);
        }
    }

    #[inline]
    pub(crate) fn fadd(&mut self, dd: Fpr, dn: Fpr, dm: Fpr) {
        self.emit(0x1e60_2800 | ((dm.0 as u32) << 16) | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn fsub(&mut self, dd: Fpr, dn: Fpr, dm: Fpr) {
        self.emit(0x1e60_3800 | ((dm.0 as u32) << 16) | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn fmul(&mut self, dd: Fpr, dn: Fpr, dm: Fpr) {
        self.emit(0x1e60_0800 | ((dm.0 as u32) << 16) | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn fdiv(&mut self, dd: Fpr, dn: Fpr, dm: Fpr) {
        self.emit(0x1e60_1800 | ((dm.0 as u32) << 16) | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn fmov_reg(&mut self, dd: Fpr, dn: Fpr) {
        if dd == dn {
            return;
        }
        self.emit(0x1e60_4000 | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn fabs(&mut self, dd: Fpr, dn: Fpr) {
        self.emit(0x1e60_c000 | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn fneg(&mut self, dd: Fpr, dn: Fpr) {
        self.emit(0x1e61_4000 | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn fsqrt(&mut self, dd: Fpr, dn: Fpr) {
        self.emit(0x1e61_c000 | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn frintn(&mut self, dd: Fpr, dn: Fpr) {
        self.emit(0x1e64_4000 | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn frintp(&mut self, dd: Fpr, dn: Fpr) {
        self.emit(0x1e64_c000 | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn frintm(&mut self, dd: Fpr, dn: Fpr) {
        self.emit(0x1e65_4000 | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn frintz(&mut self, dd: Fpr, dn: Fpr) {
        self.emit(0x1e65_c000 | ((dn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn fcmp(&mut self, dn: Fpr, dm: Fpr) {
        self.emit(0x1e60_2000 | ((dm.0 as u32) << 16) | ((dn.0 as u32) << 5));
    }

    #[inline]
    pub(crate) fn fcsel(&mut self, dd: Fpr, dn: Fpr, dm: Fpr, cc: Cond) {
        self.emit(
            0x1e60_0c00
                | ((dm.0 as u32) << 16)
                | ((cc.0 as u32) << 12)
                | ((dn.0 as u32) << 5)
                | dd.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn fmov_from_gpr(&mut self, dd: Fpr, rn: Gpr) {
        self.emit(0x9e67_0000 | ((rn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn fmov_to_gpr(&mut self, rd: Gpr, dn: Fpr) {
        self.emit(0x9e66_0000 | ((dn.0 as u32) << 5) | rd.0 as u32);
    }

    #[inline]
    pub(crate) fn scvtf(&mut self, w64: bool, dd: Fpr, rn: Gpr) {
        self.emit(sf(w64) | 0x1e62_0000 | ((rn.0 as u32) << 5) | dd.0 as u32);
    }

    #[inline]
    pub(crate) fn fcvtzs(&mut self, w64: bool, rd: Gpr, dn: Fpr) {
        self.emit(sf(w64) | 0x1e78_0000 | ((dn.0 as u32) << 5) | rd.0 as u32);
    }

    // ---- Atomics (ARMv8.0-A) ----

    #[inline]
    pub(crate) fn ldar(&mut self, size: Size, rt: Gpr, rn: Gpr) {
        self.emit(((size as u32) << 30) | 0x08df_fc00 | ((rn.0 as u32) << 5) | rt.0 as u32);
    }

    /// ARMv8.3-A `ldapr`: load-acquire RCpc without sequential-consistency
    /// ordering against prior `stlr`.
    #[inline]
    pub(crate) fn ldapr(&mut self, size: Size, rt: Gpr, rn: Gpr) {
        self.emit(((size as u32) << 30) | 0x38bf_c000 | ((rn.0 as u32) << 5) | rt.0 as u32);
    }

    /// ARMv8.4-A `ldapur`: load-acquire RCpc with a signed 9-bit unscaled
    /// immediate offset (`-256..=255`).
    #[inline]
    pub(crate) fn ldapur(&mut self, size: Size, rt: Gpr, rn: Gpr, imm9: i32) {
        debug_assert!((-256..=255).contains(&imm9));
        self.emit(
            ((size as u32) << 30)
                | 0x1940_0000
                | (((imm9 as u32) & 0x1ff) << 12)
                | ((rn.0 as u32) << 5)
                | rt.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn stlr(&mut self, size: Size, rt: Gpr, rn: Gpr) {
        self.emit(((size as u32) << 30) | 0x089f_fc00 | ((rn.0 as u32) << 5) | rt.0 as u32);
    }

    /// ARMv8.4-A `stlur`: store-release with a signed 9-bit unscaled immediate
    /// offset (`-256..=255`).
    #[inline]
    pub(crate) fn stlur(&mut self, size: Size, rt: Gpr, rn: Gpr, imm9: i32) {
        debug_assert!((-256..=255).contains(&imm9));
        self.emit(
            ((size as u32) << 30)
                | 0x1900_0000
                | (((imm9 as u32) & 0x1ff) << 12)
                | ((rn.0 as u32) << 5)
                | rt.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn ldaxr(&mut self, size: Size, rt: Gpr, rn: Gpr) {
        self.emit(((size as u32) << 30) | 0x085f_fc00 | ((rn.0 as u32) << 5) | rt.0 as u32);
    }

    #[inline]
    pub(crate) fn stlxr(&mut self, size: Size, rs: Gpr, rt: Gpr, rn: Gpr) {
        debug_assert!(rs != rt && rs != rn);
        self.emit(
            ((size as u32) << 30)
                | 0x0800_fc00
                | ((rs.0 as u32) << 16)
                | ((rn.0 as u32) << 5)
                | rt.0 as u32,
        );
    }

    #[inline]
    pub(crate) fn dmb_ish(&mut self) {
        self.emit(0xd503_3bbf);
    }

    // ---- Control flow & system ----

    pub(crate) fn b(&mut self, target: Label) {
        let at = self.pos();
        self.emit(0x1400_0000);
        self.fixups.push(Fixup {
            at,
            target,
            kind: FixupKind::B26,
        });
    }

    pub(crate) fn b_cond(&mut self, cc: Cond, target: Label) {
        let at = self.pos();
        self.emit(0x5400_0000 | cc.0 as u32);
        self.fixups.push(Fixup {
            at,
            target,
            kind: FixupKind::B19,
        });
    }

    pub(crate) fn cbz(&mut self, w64: bool, rt: Gpr, target: Label) {
        let at = self.pos();
        self.emit(sf(w64) | 0x3400_0000 | rt.0 as u32);
        self.fixups.push(Fixup {
            at,
            target,
            kind: FixupKind::B19,
        });
    }

    pub(crate) fn cbnz(&mut self, w64: bool, rt: Gpr, target: Label) {
        let at = self.pos();
        self.emit(sf(w64) | 0x3500_0000 | rt.0 as u32);
        self.fixups.push(Fixup {
            at,
            target,
            kind: FixupKind::B19,
        });
    }

    /// `tbz rt, #bit, target` (`clear`), or `tbnz`.
    #[inline]
    pub(crate) fn tbz(&mut self, rt: Gpr, bit: u8, clear: bool, target: Label) {
        debug_assert!(bit < 64);
        self.fixups.push(Fixup {
            at: self.pos(),
            target,
            kind: FixupKind::B14,
        });
        let op = if clear { 0x3600_0000 } else { 0x3700_0000 };
        let b = u32::from(bit);
        self.emit(op | (b >> 5) << 31 | (b & 31) << 19 | u32::from(rt.0));
    }

    /// `ccmp rn, #imm5, #nzcv, cc`: if `cc` holds, compares; else the flags
    /// are `nzcv`.
    pub(crate) fn ccmp_imm(&mut self, w64: bool, rn: Gpr, imm5: u32, nzcv: u32, cc: Cond) {
        self.cond_compare(0x7a40_0800, w64, rn, imm5, nzcv, cc);
    }

    /// Short backward `cbnz` with a known negative word offset (for LL/SC loops).
    #[inline]
    pub(crate) fn cbnz_rel(&mut self, w64: bool, rt: Gpr, word_offset: i32) {
        debug_assert!((-(1 << 18)..(1 << 18)).contains(&word_offset));
        self.emit(sf(w64) | 0x3500_0000 | (((word_offset as u32) & 0x7ffff) << 5) | rt.0 as u32);
    }

    pub(crate) fn adr(&mut self, rd: Gpr, target: Label) {
        let at = self.pos();
        self.emit(0x1000_0000 | rd.0 as u32);
        self.fixups.push(Fixup {
            at,
            target,
            kind: FixupKind::Adr21,
        });
    }

    pub(crate) fn table_entry(&mut self, base: u32, target: Label) {
        let at = self.pos();
        self.emit(0);
        self.fixups.push(Fixup {
            at,
            target,
            kind: FixupKind::TableEntry { base },
        });
    }

    #[inline]
    pub(crate) fn br(&mut self, rn: Gpr) {
        self.emit(0xd61f_0000 | ((rn.0 as u32) << 5));
    }

    #[inline]
    /// `bl`, to where the module makes it go.
    pub(crate) fn bl(&mut self) {
        self.emit(0x9400_0000);
    }

    pub(crate) fn blr(&mut self, rn: Gpr) {
        self.emit(0xd63f_0000 | ((rn.0 as u32) << 5));
    }

    #[inline]
    pub(crate) fn ret(&mut self) {
        self.emit(0xd65f_03c0);
    }

    #[inline]
    pub(crate) fn nop(&mut self) {
        self.emit(0xd503_201f);
    }

    /// Pads with `nop` up to a multiple of `to` bytes.
    pub(crate) fn align_code(&mut self, to: u32) {
        debug_assert!(to > 0 && to.is_multiple_of(4));
        while !self.pos().is_multiple_of(to) {
            self.nop();
        }
    }

    #[inline]
    pub(crate) fn brk(&mut self, imm16: u16) {
        self.emit(0xd420_0000 | ((imm16 as u32) << 5));
    }
}

/// Opcodes of shifted-register instructions, for `Asm::alu_shifted`.
pub(crate) const ADD_SH: u32 = 0x0b00_0000;
pub(crate) const SUB_SH: u32 = 0x4b00_0000;
pub(crate) const AND_SH: u32 = 0x0a00_0000;
pub(crate) const ORR_SH: u32 = 0x2a00_0000;
pub(crate) const EOR_SH: u32 = 0x4a00_0000;
pub(crate) const ANDS_SH: u32 = 0x6a00_0000;

/// Opcodes of bitmask-immediate instructions, for `Asm::logical_imm`.
pub(crate) const AND_IMM: u32 = 0x1200_0000;
pub(crate) const ORR_IMM: u32 = 0x3200_0000;
pub(crate) const EOR_IMM: u32 = 0x5200_0000;
pub(crate) const ANDS_IMM: u32 = 0x7200_0000;

/// The shift of a shifted-register operand.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Shift {
    Lsl = 0,
    Lsr = 1,
    Asr = 2,
    /// Logical operations only.
    Ror = 3,
}

/// The 8-bit immediate `fmov d, #imm` takes for `bits`, if it has one: a
/// double of the form ±(1 + m/16) × 2^e, with 0 ≤ m < 16 and -3 ≤ e ≤ 4.
pub(crate) fn encode_fmov_imm(bits: u64) -> Option<u8> {
    if bits & 0x0000_ffff_ffff_ffff != 0 {
        return None;
    }
    let b = (bits >> 61) & 1;
    let rep = (bits >> 54) & 0xff;
    if rep != if b == 1 { 0xff } else { 0 } || (bits >> 62) & 1 == b {
        return None;
    }
    let sign = (bits >> 63) as u8;
    Some((sign << 7) | ((b as u8) << 6) | ((bits >> 48) & 0x3f) as u8)
}

/// The `add`/`sub` immediate for `v`: 12 bits, possibly shifted left by 12.
pub(crate) fn arith_imm(v: u64) -> Option<(u32, bool)> {
    if v < 4096 {
        Some((v as u32, false))
    } else if v & 0xfff == 0 && v < (4096 << 12) {
        Some(((v >> 12) as u32, true))
    } else {
        None
    }
}

/// How many instructions `Asm::mov_imm64` takes to build `val`.
pub(crate) fn imm64_insts(val: u64) -> u32 {
    if encode_logical_imm(true, val).is_some() {
        return 1;
    }
    let chunks = [
        val as u16,
        (val >> 16) as u16,
        (val >> 32) as u16,
        (val >> 48) as u16,
    ];
    let zeros = chunks.iter().filter(|&&c| c == 0).count() as u32;
    let ones = chunks.iter().filter(|&&c| c == 0xffff).count() as u32;
    (4 - zeros.max(ones)).max(1)
}

/// Encodes a 32- or 64-bit AArch64 logical bitmask immediate as `(N, immr, imms)`.
/// Returns `None` if `val` is all zeros, all ones, or not a rotated repeating
/// contiguous run of 1-bits.
pub(crate) fn encode_logical_imm(w64: bool, val: u64) -> Option<(u8, u8, u8)> {
    let val = if w64 {
        val
    } else {
        let v32 = val as u32 as u64;
        v32 | (v32 << 32)
    };
    if val == 0 || val == u64::MAX {
        return None;
    }
    // It must be a run of ones in an element of 2, 4, 8, 16, 32 or 64 bits,
    // repeated and rotated. The run at the bottom may be the end of one that
    // wraps around: without it, the lowest bit set is where a run starts.
    // That rotated to the bottom, there is the run at the one end and the
    // element's zeros at the other.
    let start = (val & val.wrapping_add(1)).trailing_zeros() % 64;
    let norm = val.rotate_right(start);
    let ones = norm.trailing_ones();
    let size = norm.leading_zeros() + ones;
    if val.rotate_right(size % 64) != val {
        return None;
    }
    // `imms` encodes both `size` (in the upper bits) and `ones - 1` (in the
    // lower bits): 64/32 -> 0x00, 16 -> 0x20, 8 -> 0x30, 4 -> 0x38, 2 -> 0x3c.
    let imms = (size * 2).wrapping_neg() & 0x3f | (ones - 1);
    let immr = start.wrapping_neg() & (size - 1);
    Some(((size >> 6) as u8, immr as u8, imms as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(f: impl FnOnce(&mut Asm)) -> u32 {
        let mut a = Asm::default();
        f(&mut a);
        let mut out = Vec::new();
        a.finish_into(&mut out).unwrap();
        assert_eq!(out.len(), 4);
        u32::from_le_bytes(out.try_into().unwrap())
    }

    /// `nzcv` against what each condition is of the flags.
    #[test]
    fn flags_that_make_a_condition() {
        for code in 0..14 {
            for truth in [false, true] {
                let f = Cond(code).nzcv(truth);
                let [v, c, z, n] = [0, 1, 2, 3].map(|bit| f >> bit & 1 == 1);
                let even = match code >> 1 {
                    0 => z,
                    1 => c,
                    2 => n,
                    3 => v,
                    4 => c && !z,
                    5 => n == v,
                    _ => !z && n == v,
                };
                assert_eq!((code, truth, even != (code & 1 == 1)), (code, truth, truth));
            }
        }
    }

    /// The instructions of the instruction selection, against `llvm-mc`.
    #[test]
    fn selection_encodings() {
        type Emit<'a> = &'a dyn Fn(&mut Asm);
        let cases: [(u32, Emit); 36] = [
            (0x6d36_a7a8, &|a| a.fstp_off(D8, D9, FP, -152)), // stp d8, d9, [x29, #-152]
            (0x6d77_afaa, &|a| a.fldp_off(D10, D11, FP, -136)), // ldp d10, d11, [x29, #-136]
            (0x6d1f_bc2e, &|a| a.fstp_off(D14, D15, X1, 504)), // stp d14, d15, [x1, #504]
            (0xfa5f_0824, &|a| a.ccmp_imm(true, X1, 31, 4, Cond::EQ)), // ccmp x1, #31, #4, eq
            (0x3a41_b848, &|a| a.ccmn_imm(false, X2, 1, 8, Cond::LT)), // ccmn w2, #1, #8, lt
            (0xfa44_8060, &|a| a.ccmp_reg(true, X3, X4, 0, Cond::HI)), // ccmp x3, x4, #0, hi
            (0x7a46_10af, &|a| a.ccmp_reg(false, X5, X6, 15, Cond::NE)), // ccmp w5, w6, #15, ne
            (0x1e62_c421, &|a| a.fccmp(D1, D2, 1, Cond::GT)), // fccmp d1, d2, #1, gt
            (0xaac1_f7e0, &|a| {
                a.alu_shifted(ORR_SH, true, X0, XZR, X1, Shift::Ror, 61)
            }), // orr x0, xzr, x1, ror #61
            (0x2ac3_17e2, &|a| {
                a.alu_shifted(ORR_SH, false, X2, XZR, X3, Shift::Ror, 5)
            }), // orr w2, wzr, w3, ror #5
            (0xd37d_f8a4, &|a| a.ubfm(true, X4, X5, 61, 62)), // ubfx x4, x5, #61, #2
            (0x8a4a_1d28, &|a| {
                a.alu_shifted(AND_SH, true, X8, X9, X10, Shift::Lsr, 7)
            }), // and x8, x9, x10, lsr #7
            (0x8b02_0c20, &|a| {
                a.alu_shifted(ADD_SH, true, X0, X1, X2, Shift::Lsl, 3)
            }), // add x0, x1, x2, lsl #3
            (0x4b45_0483, &|a| {
                a.alu_shifted(SUB_SH, false, X3, X4, X5, Shift::Lsr, 1)
            }), // sub w3, w4, w5, lsr #1
            (0x8b88_fce6, &|a| {
                a.alu_shifted(ADD_SH, true, X6, X7, X8, Shift::Asr, 63)
            }), // add x6, x7, x8, asr #63
            (0xca0b_0149, &|a| {
                a.alu_shifted(EOR_SH, true, X9, X10, X11, Shift::Lsl, 0)
            }), // eor x9, x10, x11
            (0xea02_003f, &|a| a.tst_reg(true, X1, X2)),      // tst x1, x2
            (0xd37b_e820, &|a| a.lsl_imm(true, X0, X1, 5)),   // lsl x0, x1, #5
            (0x5301_0020, &|a| a.lsl_imm(false, X0, X1, 31)), // lsl w0, w1, #31
            (0xd347_fc62, &|a| a.lsr_imm(true, X2, X3, 7)),   // lsr x2, x3, #7
            (0x5301_7c62, &|a| a.lsr_imm(false, X2, X3, 1)),  // lsr w2, w3, #1
            (0x9240_1c20, &|a| {
                a.logical_imm(
                    AND_IMM,
                    true,
                    X0,
                    X1,
                    encode_logical_imm(true, 0xff).unwrap(),
                )
            }), // and x0, x1, #0xff
            (0x321f_0462, &|a| {
                a.logical_imm(
                    ORR_IMM,
                    false,
                    X2,
                    X3,
                    encode_logical_imm(false, 6).unwrap(),
                )
            }), // orr w2, w3, #0x6
            (0xd27c_eca4, &|a| {
                a.logical_imm(
                    EOR_IMM,
                    true,
                    X4,
                    X5,
                    encode_logical_imm(true, 0xffff_ffff_ffff_fff0).unwrap(),
                )
            }), // eor x4, x5, #-16
            (0xeb82_fc3f, &|a| {
                a.cmp_shifted(true, X1, X2, Shift::Asr, 63)
            }), // cmp x1, x2, asr #63
            (0xeb28_c21f, &|a| a.cmp_extended_sxtw(X16, X8)), // cmp x16, w8, sxtw
            (0x9bc2_7c20, &|a| a.umulh(X0, X1, X2)),          // umulh x0, x1, x2
            (0x1a9f_1420, &|a| a.csinc(false, X0, X1, XZR, Cond::NE)), // csinc w0, w1, wzr, ne
            (0x9a85_b483, &|a| a.csinc(true, X3, X4, X5, Cond::LT)), // csinc x3, x4, x5, lt
            (0x1e6e_1000, &|a| {
                a.fmov_imm(D0, encode_fmov_imm(1.0f64.to_bits()).unwrap())
            }), // fmov d0, #1.0
            (0x1e70_9001, &|a| {
                a.fmov_imm(D1, encode_fmov_imm((-2.5f64).to_bits()).unwrap())
            }), // fmov d1, #-2.5
            (0x1e68_1002, &|a| {
                a.fmov_imm(D2, encode_fmov_imm(0.125f64.to_bits()).unwrap())
            }), // fmov d2, #0.125
            (0xb823_7841, &|a| a.str_reg(Size::S32, X1, X2, X3, true)), // str w1, [x2, x3, lsl #2]
            (0x3823_6841, &|a| a.str_reg(Size::S8, X1, X2, X3, false)), // strb w1, [x2, x3]
            (0xfc66_78a4, &|a| a.fldr_reg(D4, X5, X6, true)), // ldr d4, [x5, x6, lsl #3]
            (0xfc29_6907, &|a| a.fstr_reg(D7, X8, X9, false)), // str d7, [x8, x9]
        ];
        for (want, f) in cases {
            assert_eq!(enc(f), want, "{want:#x}");
        }
        // ands w6, w7, #0xff
        assert_eq!(
            enc(|a| a.logical_imm(
                ANDS_IMM,
                false,
                X6,
                X7,
                encode_logical_imm(false, 0xff).unwrap()
            )),
            0x7200_1ce6
        );
        // Not encodable as `fmov` immediates.
        for x in [0.0f64, 0.1, 1e10, 33.0, f64::NAN, f64::INFINITY] {
            assert_eq!(encode_fmov_imm(x.to_bits()), None, "{x}");
        }
    }

    #[test]
    fn encodings() {
        // add x0, x1, x2
        assert_eq!(enc(|a| a.add_reg(true, X0, X1, X2)), 0x8b02_0020);
        // sub sp, sp, #32
        assert_eq!(enc(|a| a.sub_imm(true, SP, SP, 32, false)), 0xd100_83ff);
        // stp x29, x30, [sp, #-16]!
        assert_eq!(enc(|a| a.stp_pre(FP, LR, SP, -16)), 0xa9bf_7bfd);
        // mov x29, sp  (add x29, sp, #0)
        assert_eq!(enc(|a| a.mov_sp(FP, SP)), 0x9100_03fd);
        // ldp x29, x30, [sp], #16
        assert_eq!(enc(|a| a.ldp_post(FP, LR, SP, 16)), 0xa8c1_7bfd);
        // ret
        assert_eq!(enc(|a| a.ret()), 0xd65f_03c0);
        // nop
        assert_eq!(enc(|a| a.nop()), 0xd503_201f);
        // movz x16, #0x1234
        assert_eq!(enc(|a| a.movz(true, X16, 0x1234, 0)), 0xd282_4690);
        // ldr x16, [x16]
        assert_eq!(
            enc(|a| a.ldr_off(Size::S64, false, X16, X16, 0, X17)),
            0xf940_0210
        );
        // blr x16
        assert_eq!(enc(|a| a.blr(X16)), 0xd63f_0200);
        // fadd d0, d1, d2
        assert_eq!(enc(|a| a.fadd(D0, D1, D2)), 0x1e62_2820);
        // frintz d0, d1
        assert_eq!(enc(|a| a.frintz(D0, D1)), 0x1e65_c020);
        // cset x0, eq  (csinc x0, xzr, xzr, ne)
        assert_eq!(enc(|a| a.cset(true, X0, Cond::EQ)), 0x9a9f_17e0);
        // dmb ish
        assert_eq!(enc(|a| a.dmb_ish()), 0xd503_3bbf);
    }

    #[test]
    fn logical_immediates() {
        // Common masks: 1, 0xff, 0xffff, 0xffff_ffff, 1 << 63, 0x5555_5555_5555_5555
        for &v in &[
            1u64,
            0xff,
            0xffff,
            0xffff_ffff,
            1u64 << 63,
            0x5555_5555_5555_5555,
            0x8000_0000_0000_0001,
            !0xffu64,
        ] {
            assert!(
                encode_logical_imm(true, v).is_some(),
                "should encode {v:#x}"
            );
        }
        assert!(encode_logical_imm(true, 0).is_none());
        assert!(encode_logical_imm(true, u64::MAX).is_none());
        assert!(encode_logical_imm(true, 0x1234_5678).is_none());

        // Every one there is: what its encoding stands for is the value.
        let mut all = std::collections::HashSet::new();
        for size in [2u32, 4, 8, 16, 32, 64] {
            for (ones, rot) in (1..size).flat_map(|o| (0..size).map(move |r| (o, r))) {
                let run = u64::MAX >> (64 - ones);
                let one = run >> rot | (run << ((size - rot) % size)) & (u64::MAX >> (64 - size));
                let v = (0..64 / size).fold(0, |v, k| v | one << (k * size));
                let imms = (size * 2).wrapping_neg() & 0x3f | (ones - 1);
                let want = Some(((size == 64) as u8, rot as u8, imms as u8));
                assert_eq!((v, encode_logical_imm(true, v)), (v, want));
                if size < 64 {
                    assert_eq!((v, encode_logical_imm(false, v)), (v, want));
                }
                all.insert(v);
            }
        }
        assert_eq!(all.len(), 5334);
        // Nothing else is, nor one with a bit or two changed.
        for &v in &all {
            for (a, b) in (0..64).flat_map(|a| [(a, a), (a, (a * 7 + 3) % 64)]) {
                let v = v ^ (1 << a) ^ if a == b { 0 } else { 1 << b };
                let got = encode_logical_imm(true, v).is_some();
                assert_eq!((v, got), (v, all.contains(&v)));
            }
        }
    }

    /// `add_offset` with `rn == SP` and `|offset| >= 16 MiB` must use an
    /// extended-register `add` where `rn = 31` means `SP`, not shifted-register
    /// `add_reg` where `rn = 31` means `XZR`.
    #[test]
    fn add_offset_large_from_sp_preserves_sp() {
        let mut a = Asm::default();
        a.add_offset(X17, SP, 20_000_000, X17);
        let mut out = Vec::new();
        a.finish_into(&mut out).unwrap();
        let last = u32::from_le_bytes(out[out.len() - 4..].try_into().unwrap());
        // `add x17, sp, x17, uxtx` (0x8b31_63f1), not `add x17, xzr, x17` (0x8b11_03f1).
        assert_eq!((20_000_000i64, last), (20_000_000i64, 0x8b31_63f1));
    }

    #[test]
    fn rcpc_atomic_encodings() {
        let mut a = Asm::default();
        a.ldapr(Size::S8, X1, X2);
        a.ldapr(Size::S16, X1, X2);
        a.ldapr(Size::S32, X1, X2);
        a.ldapr(Size::S64, X1, X2);
        a.ldapur(Size::S8, X1, X2, -1);
        a.ldapur(Size::S16, X1, X2, 16);
        a.ldapur(Size::S32, X1, X2, -256);
        a.ldapur(Size::S64, X1, X2, 248);
        a.ldapur(Size::S64, X1, X2, -8);
        a.stlur(Size::S8, X1, X2, -1);
        a.stlur(Size::S16, X1, X2, 16);
        a.stlur(Size::S32, X1, X2, -256);
        a.stlur(Size::S64, X1, X2, 248);
        a.stlur(Size::S64, X1, X2, -8);
        let mut out = Vec::new();
        a.finish_into(&mut out).unwrap();
        let got: Vec<u32> = out
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| u32::from_le_bytes(c))
            .collect();
        assert_eq!(
            got,
            vec![
                0x38bf_c041,
                0x78bf_c041,
                0xb8bf_c041,
                0xf8bf_c041,
                0x195f_f041,
                0x5941_0041,
                0x9950_0041,
                0xd94f_8041,
                0xd95f_8041,
                0x191f_f041,
                0x5901_0041,
                0x9910_0041,
                0xd90f_8041,
                0xd91f_8041,
            ]
        );
    }
}
