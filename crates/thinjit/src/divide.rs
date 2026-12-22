//! Division by a constant without `div`: shifts for powers of two, otherwise
//! a multiply by a "magic" number and shifts (Granlund and Montgomery, 1994).
//! Each kind is checked against Rust's division in the tests below, through a
//! model of the code `binary` emits for it.
//!
//! `signed` and `unsigned` are derived from libdivide
//! (<https://libdivide.com>): `libdivide_internal_s32_gen`, `_s64_gen`,
//! `_u32_gen` and `_u64_gen`, rewritten in Rust and altered. This is not the
//! original software. libdivide is used here under the zlib License:
//!
//! > Copyright (C) 2010 - 2019 ridiculous_fish, <libdivide@ridiculousfish.com>
//! > Copyright (C) 2016 - 2019 Kim Walisch, <kim.walisch@gmail.com>
//! >
//! > This software is provided 'as-is', without any express or implied
//! > warranty.  In no event will the authors be held liable for any damages
//! > arising from the use of this software.
//! >
//! > Permission is granted to anyone to use this software for any purpose,
//! > including commercial applications, and to alter it and redistribute it
//! > freely, subject to the following restrictions:
//! >
//! > 1. The origin of this software must not be misrepresented; you must not
//! >    claim that you wrote the original software. If you use this software
//! >    in a product, an acknowledgment in the product documentation would be
//! >    appreciated but is not required.
//! > 2. Altered source versions must be plainly marked as such, and must not be
//! >    misrepresented as being the original software.
//! > 3. This notice may not be removed or altered from any source distribution.

/// How to divide by a signed constant `d` of `bits` (32 or 64) bits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Signed {
    /// `|d| = 2^k`, `k >= 1`; `neg` if `d < 0`.
    Pow2 { k: u32, neg: bool },
    /// `q = mulhi(magic, n)`, then `q += n` (or `-= n` if `neg`) when `add`,
    /// then `q >>= shift` (arithmetic), then `q += 1` if `q < 0`.
    Magic {
        magic: i64,
        shift: u32,
        add: bool,
        neg: bool,
    },
}

/// How to divide by an unsigned constant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Unsigned {
    /// `d = 2^k`.
    Pow2 { k: u32 },
    /// `q = mulhi(magic, n)`; with `add`, `q = ((n - q) >> 1) + q`; then
    /// `q >>= shift`.
    Magic { magic: u64, shift: u32, add: bool },
}

/// For a signed divisor other than 0, 1 and -1.
pub(crate) fn signed(d: i64, bits: u32) -> Option<Signed> {
    let d = if bits == 32 { d as i32 as i64 } else { d };
    if matches!(d, -1..=1) {
        return None;
    }
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let abs = d.unsigned_abs() & mask;
    let l = 63 - abs.leading_zeros();
    if abs.is_power_of_two() {
        return Some(Signed::Pow2 { k: l, neg: d < 0 });
    }
    // 2^(bits + l - 1) / |d|, in bits-bit arithmetic as libdivide does it.
    let num = 1u128 << (bits + l - 1);
    let mut m = (num / abs as u128) as u64 & mask;
    let rem = (num % abs as u128) as u64;
    let e = abs - rem;
    let (shift, add) = if e < (1u64 << l) {
        (l - 1, false)
    } else {
        m = m.wrapping_add(m) & mask;
        let twice = rem as u128 * 2;
        if twice >= abs as u128 {
            m = (m + 1) & mask;
        }
        (l, true)
    };
    m = (m + 1) & mask;
    let mut magic = if bits == 32 {
        m as u32 as i32 as i64
    } else {
        m as i64
    };
    if d < 0 {
        magic = if bits == 32 {
            (magic as i32).wrapping_neg() as i64
        } else {
            magic.wrapping_neg()
        };
    }
    Some(Signed::Magic {
        magic,
        shift,
        add,
        neg: d < 0,
    })
}

/// For an unsigned divisor other than 0 and 1.
pub(crate) fn unsigned(d: u64, bits: u32) -> Option<Unsigned> {
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let d = d & mask;
    if d < 2 {
        return None;
    }
    let l = 63 - d.leading_zeros();
    if d.is_power_of_two() {
        return Some(Unsigned::Pow2 { k: l });
    }
    let num = 1u128 << (bits + l);
    let mut m = (num / d as u128) as u64 & mask;
    let rem = (num % d as u128) as u64;
    let e = d - rem;
    let add = if e < (1u64 << l) {
        false
    } else {
        m = m.wrapping_add(m) & mask;
        if rem as u128 * 2 >= d as u128 {
            m = (m + 1) & mask;
        }
        true
    };
    m = (m + 1) & mask;
    Some(Unsigned::Magic {
        magic: m,
        shift: l,
        add,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the emitted code computes for `n / d`, signed, in `bits` bits.
    fn run_signed(how: Signed, n: i64, bits: u32) -> i64 {
        let wrap = |x: i64| if bits == 32 { x as i32 as i64 } else { x };
        let n = wrap(n);
        match how {
            Signed::Pow2 { k, neg } => {
                let bias = if n < 0 {
                    (1i64 << k).wrapping_sub(1)
                } else {
                    0
                };
                let q = wrap(n.wrapping_add(bias)) >> k;
                if neg { wrap(q.wrapping_neg()) } else { q }
            }
            Signed::Magic {
                magic,
                shift,
                add,
                neg,
            } => {
                let hi = if bits == 32 {
                    ((magic as i32 as i64 * n) >> 32) as i32 as i64
                } else {
                    ((magic as i128 * n as i128) >> 64) as i64
                };
                let mut q = hi;
                if add {
                    q = wrap(if neg {
                        q.wrapping_sub(n)
                    } else {
                        q.wrapping_add(n)
                    });
                }
                q >>= shift;
                wrap(q + (q < 0) as i64)
            }
        }
    }

    fn run_unsigned(how: Unsigned, n: u64, bits: u32) -> u64 {
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        let n = n & mask;
        match how {
            Unsigned::Pow2 { k } => n >> k,
            Unsigned::Magic { magic, shift, add } => {
                let q = ((magic as u128 * n as u128) >> bits) as u64;
                if add {
                    (((n - q) >> 1) + q) >> (shift)
                } else {
                    q >> shift
                }
            }
        }
    }

    fn numerators() -> Vec<i64> {
        let mut ns = vec![0, 1, -1, 2, -2, 3, 7, -7, 100, -100, 12345, -12345];
        for k in 0..64 {
            let p = 1i64 << k;
            ns.extend([
                p,
                p.wrapping_sub(1),
                p.wrapping_add(1),
                p.wrapping_neg(),
                p.wrapping_neg().wrapping_add(1),
                p.wrapping_neg().wrapping_sub(1),
                !p,
            ]);
        }
        ns.extend([i64::MAX, i64::MIN, i64::MAX - 1, i64::MIN + 1]);
        ns.extend([i32::MAX as i64, i32::MIN as i64, u32::MAX as i64]);
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..2000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ns.push(x as i64);
            ns.push((x as i64) >> (x % 64));
        }
        ns
    }

    fn divisors() -> Vec<i64> {
        let mut ds: Vec<i64> = (2..300).flat_map(|d| [d, -d]).collect();
        for k in 1..64 {
            let p = 1i64 << k;
            ds.extend([
                p,
                p.wrapping_neg(),
                p.wrapping_sub(1),
                p.wrapping_add(1),
                p.wrapping_sub(1).wrapping_neg(),
                p.wrapping_add(1).wrapping_neg(),
            ]);
        }
        ds.extend([
            i64::MAX,
            i64::MIN,
            i64::MIN + 1,
            i32::MAX as i64,
            i32::MIN as i64,
            1000003,
            1000000007,
            -1000000007,
            7,
            10,
            641,
        ]);
        ds
    }

    #[test]
    fn signed_64() {
        for d in divisors() {
            let Some(how) = signed(d, 64) else {
                assert!(matches!(d, -1..=1));
                continue;
            };
            for n in numerators() {
                let got = run_signed(how, n, 64);
                assert_eq!((d, n, got), (d, n, n.wrapping_div(d)));
            }
        }
    }

    #[test]
    fn signed_32() {
        for d in divisors() {
            let d32 = d as i32;
            if matches!(d32, -1..=1) {
                continue;
            }
            let how = signed(d, 32).expect("a divisor");
            for n in numerators() {
                let n32 = n as i32;
                let got = run_signed(how, n, 32) as i32;
                assert_eq!((d32, n32, got), (d32, n32, n32.wrapping_div(d32)));
            }
        }
    }

    #[test]
    fn unsigned_64_and_32() {
        for d in divisors() {
            for bits in [32, 64] {
                let du = if bits == 32 {
                    d as u32 as u64
                } else {
                    d as u64
                };
                let Some(how) = unsigned(du, bits) else {
                    assert!(du < 2);
                    continue;
                };
                for n in numerators() {
                    let nu = if bits == 32 {
                        n as u32 as u64
                    } else {
                        n as u64
                    };
                    let got = run_unsigned(how, nu, bits);
                    assert_eq!((bits, du, nu, got), (bits, du, nu, nu / du));
                }
            }
        }
    }

    #[test]
    fn small_divisors_are_not_magic() {
        assert_eq!(signed(1, 64), None);
        assert_eq!(signed(-1, 64), None);
        assert_eq!(signed(0, 64), None);
        assert_eq!(unsigned(1, 64), None);
        assert_eq!(signed(4, 64), Some(Signed::Pow2 { k: 2, neg: false }));
        assert_eq!(
            signed(i64::MIN, 64),
            Some(Signed::Pow2 { k: 63, neg: true })
        );
        assert_eq!(unsigned(8, 32), Some(Unsigned::Pow2 { k: 3 }));
    }
}
