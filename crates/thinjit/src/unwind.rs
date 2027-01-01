//! What Windows needs to know to unwind compiled code on x86-64: how each
//! function's prologue made its frame. With it a fault in compiled code, or a
//! panic in a function it calls, finds the handlers further up the stack, and
//! debuggers see past it. Elsewhere only the host walks compiled frames
//! (`Module::frame_at`).

use crate::module::win;

/// What the prologue of a function did, for whoever undoes it. A function with
/// several entries has the same prologue at each; Windows takes the later ones
/// for part of the body, so they alone cannot be unwound half way through.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Prologue {
    /// Whether it starts with `push rbp`.
    pub rbp: bool,
    /// What it takes off `rsp` then, and the offset in the code after that.
    pub frame: u32,
    pub made: u32,
    /// The registers it saves, by number, the first `num_saved`, one after the
    /// other from `saved_at` bytes above `rsp`; and the offset after that.
    pub saved: [u8; 5],
    pub num_saved: usize,
    pub saved_at: u32,
    pub end: u32,
}

impl Prologue {
    /// Adds its `UNWIND_INFO` to `out`: what was done, last first, each with the
    /// offset of the code after it.
    fn encode(&self, out: &mut Vec<u8>) {
        const PUSH_NONVOL: u8 = 0;
        const ALLOC_LARGE: u8 = 1;
        const ALLOC_SMALL: u8 = 2;
        const SAVE_NONVOL: u8 = 4;
        const SAVE_NONVOL_FAR: u8 = 5;
        /// What a scaled 16-bit field does not hold.
        const FAR: u32 = 8 << 16;
        const RBP: u8 = 5;
        let offset = |at: u32| u8::try_from(at).expect("a prologue is short");
        let start = out.len();
        // Version 1, no handler; no frame register.
        out.extend([1, offset(self.end), 0, 0]);
        for k in (0..self.num_saved).rev() {
            let at = self.saved_at + 8 * k as u32;
            let (op, far) = match at < FAR {
                true => (SAVE_NONVOL, false),
                false => (SAVE_NONVOL_FAR, true),
            };
            out.extend([offset(self.end), op | self.saved[k] << 4]);
            match far {
                false => out.extend(((at / 8) as u16).to_le_bytes()),
                true => out.extend(at.to_le_bytes()),
            }
        }
        match self.frame {
            0 => {}
            n @ 1..=128 => out.extend([offset(self.made), ALLOC_SMALL | ((n / 8 - 1) as u8) << 4]),
            n if n < FAR => {
                out.extend([offset(self.made), ALLOC_LARGE]);
                out.extend(((n / 8) as u16).to_le_bytes());
            }
            n => {
                out.extend([offset(self.made), ALLOC_LARGE | 1 << 4]);
                out.extend(n.to_le_bytes());
            }
        }
        if self.rbp {
            out.extend([1, PUSH_NONVOL | RBP << 4]);
        }
        out[start + 2] = ((out.len() - start - 4) / 2) as u8;
        out.resize(out.len().next_multiple_of(4), 0);
    }
}

/// The unwind information of pending code (`Module::pending`).
#[derive(Default)]
pub(crate) struct Pending {
    functions: Vec<win::RuntimeFunction>,
    infos: Vec<u8>,
}

impl Pending {
    /// Adds the function at `start..end` of the pending code.
    pub fn add(&mut self, start: usize, end: usize, prologue: &Prologue) {
        self.functions.push(win::RuntimeFunction {
            start: start as u32,
            end: end as u32,
            info: self.infos.len() as u32,
        });
        prologue.encode(&mut self.infos);
    }

    /// Puts the `UNWIND_INFO`s after the code, as they are found by their
    /// distance from where it starts.
    pub fn append_to(&mut self, code: &mut Vec<u8>) {
        code.resize(code.len().next_multiple_of(4), 0xcc);
        let at = code.len() as u32;
        code.extend_from_slice(&self.infos);
        self.functions.iter_mut().for_each(|f| f.info += at);
    }

    /// Tells Windows of the functions, whose code `append_to` was given is at
    /// `base` now.
    pub fn register(&mut self, base: usize) -> std::io::Result<Table> {
        let functions = self.functions.as_slice().into();
        let table = Table(functions);
        // SAFETY: the table stays where it is until `Table::drop`, which takes
        // it back; what it describes is at `base` until after that
        // (`Module::tables`).
        let ok = unsafe {
            win::RtlAddFunctionTable(table.0.as_ptr(), table.0.len() as u32, base as u64)
        };
        match ok {
            0 => Err(std::io::Error::other(
                "Windows did not take the code's unwind information",
            )),
            _ => Ok(table),
        }
    }

    pub fn clear(&mut self) {
        self.functions.clear();
        self.infos.clear();
    }
}

/// What Windows was told of the code of one `finalize`.
pub(crate) struct Table(Box<[win::RuntimeFunction]>);

impl Drop for Table {
    fn drop(&mut self) {
        // SAFETY: added by `Pending::register` (or refused, and then this finds
        // nothing to take back).
        unsafe { win::RtlDeleteFunctionTable(self.0.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(p: Prologue) -> Vec<u8> {
        let mut out = Vec::new();
        p.encode(&mut out);
        out
    }

    #[test]
    fn the_codes_windows_reads() {
        let internal = |frame| Prologue {
            frame,
            made: 7,
            end: 7,
            ..Prologue::default()
        };
        assert_eq!(encoded(internal(8)), [1, 7, 1, 0, 7, 0x02, 0, 0]);
        assert_eq!(encoded(internal(128)), [1, 7, 1, 0, 7, 0xf2, 0, 0]);
        assert_eq!(encoded(internal(136)), [1, 7, 2, 0, 7, 0x01, 17, 0]);
        assert_eq!(
            encoded(internal(0x7fff8)),
            [1, 7, 2, 0, 7, 0x01, 0xff, 0xff]
        );
        assert_eq!(
            encoded(internal(0x80000)),
            [1, 7, 3, 0, 7, 0x11, 0, 0, 8, 0, 0, 0]
        );
        let p = Prologue {
            rbp: true,
            frame: 32,
            made: 8,
            saved: [3, 12, 0, 0, 0],
            num_saved: 2,
            saved_at: 16,
            end: 16,
        };
        assert_eq!(
            encoded(p),
            [
                1, 16, 6, 0, 16, 0xc4, 3, 0, 16, 0x34, 2, 0, 8, 0x32, 1, 0x50
            ]
        );
    }
}
