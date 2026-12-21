//! Registers by exact live ranges (`place_exact`).
//!
//! Each position (a block's start, an instruction, as `analyze` numbers them)
//! has three points: `3q` where its operands are read, `3q + 1` where it works
//! (a call clobbers registers there), `3q + 2` where its results are written.
//! A value is live at the points from its definition to its uses, walking back
//! from each use to the definition over the blocks' predecessors. Where it is
//! not, in blocks laid out between those it is live in, its register is free
//! for others. A block parameter is also written at the end of each block that
//! branches to it, after that branch has read its arguments.
//!
//! An operand that dies where a result is written may share its register only
//! if the instruction reads it before writing the result (`dying`); any other
//! is taken as read where the result is written, so the two never share.
//!
//! Values are taken in the order their ranges start. Each takes a register
//! that is free at all its points and that nothing there forbids (`forbid`):
//! callee-saved ones across a call, none across a `try_call`, no argument
//! register where a call or atomic sets them up, no `rdx` where an instruction
//! uses it. It prefers the register of a value a move would copy it from or
//! to: an operand it can take over, an argument passed for it or the
//! parameter it is passed for. With none free, it takes one from values used
//! less, which go to slots, or goes to a slot itself.

use super::*;

/// Bits of `busy` and `forbid`: `REGS` indexes for integers, `XMM` up for
/// `xmm8` up.
const XMM: u32 = 16;
/// `rsi`, `rdi`, `r8`, `r9`, `rdx`: what setting up a call writes.
const ARG_BITS: u32 = 0xf80;
/// What a call clobbers: `r10`, `r11` and the argument registers; every `xmm`.
const CALL_BITS: u32 = 0xf83 | 0xff << XMM;
const RDX_BIT: u32 = 1 << 11;
const CALLEE_SAVED_BITS: u32 = 0x7c;


#[derive(Default)]
pub(super) struct Exact {
    /// Whether `place_values` uses this (`THINJIT_OLD_RA` unset).
    pub(super) on: bool,
    /// Whether code is being emitted, for the check that what is read is live.
    pub(super) emitting: bool,
    /// For each value: its first range in `ranges`, and how many it has.
    at: Vec<(u32, u32)>,
    /// Ranges of points, `(lo, hi)` inclusive, sorted and apart, by value.
    ranges: Vec<(u32, u32)>,
    /// Reads as `(value, block, point)`; then sorted.
    uses: Vec<(u32, u32, u32)>,
    /// A parameter written at the end of a block: `(value, point)`; sorted.
    edge_defs: Vec<(u32, u32)>,
    /// Predecessors of block `b`: `preds[pred_at[b]..pred_at[b + 1]]`.
    pred_at: Vec<u32>,
    preds: Vec<u32>,
    /// Each block's last point.
    end: Vec<u32>,
    /// Each instruction's position and block.
    pos: Vec<u32>,
    blk: Vec<u32>,
    stamp: Vec<u32>,
    stack: Vec<u32>,
    tmp: Vec<(u32, u32)>,
    shareable: Vec<Value>,
    /// Registers in use at each point, and those forbidden there.
    busy: Vec<u32>,
    forbid: Vec<u32>,
    /// Moves a register for both would save: `(weight, value, value)`, the
    /// weight 8 in a loop, else 1.
    copies: Vec<(u32, u32, u32)>,
    /// Groups: each value's parent (`u32::MAX` if it takes no part), the next
    /// in its group (a ring), and for a group's root its ranges in `ranges`,
    /// the registers it may have, the one it would best have, and its weight.
    parent: Vec<u32>,
    next: Vec<u32>,
    gat: Vec<(u32, u32)>,
    allowed: Vec<u32>,
    hint: Vec<u32>,
    weight: Vec<u32>,
    /// Each value's own `allowed` and `hint`, for a group split again.
    own: Vec<(u32, u32)>,
    heap: std::collections::BinaryHeap<(u32, std::cmp::Reverse<u32>, u32)>,
}

/// Whether the switch back to the old allocator is set.
pub(super) fn old_allocator() -> bool {
    static OLD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OLD.get_or_init(|| std::env::var_os("THINJIT_OLD_RA").is_some())
}

/// (Measuring) `TJ_RA_SHADOW` set with the old allocator: the new one runs
/// too, and its result is dropped, so that compile time is about the same.
pub(super) fn shadow() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("TJ_RA_SHADOW").is_some())
}

/// (Debugging) `TJ_RA_DEBUG` set: what each value gets is printed.
fn debug() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("TJ_RA_DEBUG").is_some())
}

/// (Debugging) `TJ_RA_MAX`: only so many values get registers.
fn max_placed() -> usize {
    static MAX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("TJ_RA_MAX")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(usize::MAX)
    })
}

impl Codegen {
    /// Each value's live ranges (`Exact::ranges`), for those that may get a
    /// register.
    pub(super) fn exact_liveness(&mut self, f: &Function) {
        let nb = f.num_blocks();
        let mut e = std::mem::take(&mut self.exact);
        // Predecessors.
        refill(&mut e.pred_at, nb + 1, 0);
        for &b in f.layout() {
            if let Some(&t) = f.block_insts(b).last() {
                for_each_target(f, t, |c| e.pred_at[c.block.index() + 1] += 1);
            }
        }
        for k in 0..nb {
            e.pred_at[k + 1] += e.pred_at[k];
        }
        refill(&mut e.preds, e.pred_at[nb] as usize, 0);
        refill(&mut e.stamp, nb, 0);
        for &b in f.layout() {
            if let Some(&t) = f.block_insts(b).last() {
                for_each_target(f, t, |c| {
                    let k = c.block.index();
                    let at = e.pred_at[k] + e.stamp[k];
                    e.preds[at as usize] = b.index() as u32;
                    e.stamp[k] += 1;
                });
            }
        }
        e.stamp.fill(0);
        // Reads, and parameters written on edges.
        refill(&mut e.end, nb, 0);
        refill(&mut e.pos, f.num_insts(), UNSEEN);
        refill(&mut e.blk, f.num_insts(), UNSEEN);
        e.uses.clear();
        e.edge_defs.clear();
        e.copies.clear();
        let mut shareable = std::mem::take(&mut e.shareable);
        let mut points = 0;
        for &b in f.layout() {
            let bs = self.block_start[b.index()];
            let insts = f.block_insts(b);
            e.end[b.index()] = 3 * (bs + insts.len() as u32) + 2;
            points = points.max(e.end[b.index()] + 1);
            let bi = b.index() as u32;
            for (k, &inst) in insts.iter().enumerate() {
                let q = bs + 1 + k as u32;
                e.pos[inst.index()] = q;
                e.blk[inst.index()] = bi;
                if self.no_code[inst.index()] {
                    continue;
                }
                shareable.clear();
                let results = f.inst_results(inst);
                if let Some(&r) = results.first() {
                    // (At most two: `x`, or `y` where they commute.)
                    if let Some(x) = self.dying(f, r, Some) {
                        shareable.push(x);
                        if let Some(y) = self.dying(f, r, |y| (y != x).then_some(y)) {
                            shareable.push(y);
                        }
                    }
                    // A division by a register reads both operands into
                    // place before it writes either result.
                    if let InstData::Binary {
                        op: BinaryOp::Sdiv | BinaryOp::Srem | BinaryOp::Udiv | BinaryOp::Urem,
                        args: [x, y],
                    } = *f.inst(inst)
                        && self.konst[y.index()].is_none()
                    {
                        shareable.extend([x, y]);
                    }
                }
                let late = if results.is_empty() { 3 * q } else { 3 * q + 2 };
                let w = if self.in_loop(q) { 8 } else { 1 };
                if let Some(&r) = results.first() {
                    for &x in &shareable {
                        e.copies.push((w, r.index() as u32, x.index() as u32));
                    }
                }
                let uses = &mut e.uses;
                for_each_operand(f, inst, |x| {
                    let at = if shareable.contains(&x) { 3 * q } else { late };
                    uses.push((x.index() as u32, bi, at));
                    // What a folded address reads in its place.
                    self.each_read(f, x, 2, &mut |y| {
                        if y != x {
                            uses.push((y.index() as u32, bi, late));
                        }
                    });
                });
                if let Some(v) = self.forwarded(inst) {
                    let at = if shareable.contains(&v) { 3 * q } else { late };
                    uses.push((v.index() as u32, bi, at));
                }
                // A `try_call`'s results are the first parameters of its normal
                // block, and the arguments go to the rest.
                let returns = match *f.inst(inst) {
                    InstData::TryCall { func, dests, .. } => {
                        Some((f.func_ref(func).sig.returns.len(), dests))
                    }
                    InstData::TryCallIndirect { sig, dests, .. } => {
                        Some((f.sig_ref(sig).returns.len(), dests))
                    }
                    _ => None,
                };
                let normal = returns.map(|(n, dests)| (n, f.try_dests(dests).normal.block));
                for_each_target(f, inst, |c| {
                    let mut params = f.block_params(c.block);
                    if let Some((n, normal)) = normal
                        && normal == c.block
                    {
                        for &p in &params[..n.min(params.len())] {
                            e.edge_defs.push((p.index() as u32, 3 * q + 2));
                        }
                        params = &params[n.min(params.len())..];
                    }
                    for (&x, &p) in f.list(c.args).iter().zip(params) {
                        e.edge_defs.push((p.index() as u32, 3 * q + 2));
                        if x != p {
                            e.copies.push((w, x.index() as u32, p.index() as u32));
                        }
                    }
                });
            }
        }
        e.shareable = shareable;
        e.uses.sort_unstable();
        e.edge_defs.sort_unstable();
        // Ranges, walking back from each use.
        refill(&mut e.at, f.num_values(), (0, 0));
        e.ranges.clear();
        let mut round = 0u32;
        let (mut u, mut d) = (0, 0);
        while u < e.uses.len() {
            let v = e.uses[u].0;
            let mut n = u;
            while n < e.uses.len() && e.uses[n].0 == v {
                n += 1;
            }
            let vi = v as usize;
            let val = Value::new(vi);
            while d < e.edge_defs.len() && e.edge_defs[d].0 < v {
                d += 1;
            }
            let skip = self.span[vi].uses == 0
                || self.konst[vi].is_some()
                || self.reg[vi] != NO_REG
                || self.xreg[vi] != NO_REG;
            if skip {
                u = n;
                continue;
            }
            let (def_b, def_pt) = match f.value_def(val) {
                ValueDef::Param(b, _) => (b.index() as u32, 3 * self.block_start[b.index()] + 2),
                ValueDef::Result(i, _) => {
                    let q = e.pos[i.index()];
                    (e.blk[i.index()], if q == UNSEEN { 0 } else { 3 * q + 2 })
                }
            };
            round += 1;
            e.tmp.clear();
            e.tmp.push((def_pt, def_pt));
            for k in u..n {
                let (_, b, pt) = e.uses[k];
                if b == def_b && pt >= def_pt {
                    e.tmp.push((def_pt, pt));
                    continue;
                }
                e.tmp.push((3 * self.block_start[b as usize], pt));
                let (lo, hi) = (e.pred_at[b as usize], e.pred_at[b as usize + 1]);
                e.stack.extend_from_slice(&e.preds[lo as usize..hi as usize]);
                while let Some(p) = e.stack.pop() {
                    let pi = p as usize;
                    if e.stamp[pi] == round {
                        continue;
                    }
                    e.stamp[pi] = round;
                    if p == def_b {
                        e.tmp.push((def_pt, e.end[pi]));
                        continue;
                    }
                    e.tmp.push((3 * self.block_start[pi], e.end[pi]));
                    let (lo, hi) = (e.pred_at[pi], e.pred_at[pi + 1]);
                    e.stack.extend_from_slice(&e.preds[lo as usize..hi as usize]);
                }
            }
            while d < e.edge_defs.len() && e.edge_defs[d].0 == v {
                let pt = e.edge_defs[d].1;
                e.tmp.push((pt, pt));
                d += 1;
            }
            e.tmp.sort_unstable();
            let first = e.ranges.len();
            for k in 0..e.tmp.len() {
                let (lo, hi) = e.tmp[k];
                let n = e.ranges.len();
                if n > first && lo <= e.ranges[n - 1].1 + 1 {
                    e.ranges[n - 1].1 = e.ranges[n - 1].1.max(hi);
                } else {
                    e.ranges.push((lo, hi));
                }
            }
            e.at[vi] = (first as u32, (e.ranges.len() - first) as u32);
            u = n;
        }
        // Values counted as used that nothing reads (such as one stored to a
        // slot whose stores make no code, all its loads forwarded) are still
        // written where they are made.
        for vi in 0..f.num_values() {
            if e.at[vi].1 > 0
                || self.span[vi].uses == 0
                || self.konst[vi].is_some()
                || self.reg[vi] != NO_REG
                || self.xreg[vi] != NO_REG
            {
                continue;
            }
            let pt = match f.value_def(Value::new(vi)) {
                ValueDef::Param(b, _) if self.block_start[b.index()] != UNSEEN => {
                    3 * self.block_start[b.index()] + 2
                }
                ValueDef::Result(i, _) if e.pos[i.index()] != UNSEEN => 3 * e.pos[i.index()] + 2,
                _ => continue,
            };
            e.at[vi] = (e.ranges.len() as u32, 1);
            e.ranges.push((pt, pt));
        }
        // What each point forbids.
        refill(&mut e.forbid, points as usize, 0);
        refill(&mut e.busy, points as usize, 0);
        let mut set = |pt: u32, bits: u32| {
            if let Some(m) = e.forbid.get_mut(pt as usize) {
                *m |= bits;
            }
        };
        for &c in &self.calls {
            set(3 * c + 1, CALL_BITS);
        }
        for &c in &self.try_calls {
            set(3 * c + 1, u32::MAX);
        }
        for &c in &self.clobbers {
            set(3 * c, ARG_BITS);
            set(3 * c + 1, ARG_BITS);
        }
        for &c in &self.rdx_clobbers {
            for k in 0..3 {
                set(3 * c + k, RDX_BIT);
            }
        }
        self.exact = e;
    }

    /// Whether position `q` is inside a loop, by the layout (`loops`).
    fn in_loop(&self, q: u32) -> bool {
        let k = self.loops.partition_point(|&(start, _)| start <= q);
        k > 0 && self.loops[k - 1].1 >= q
    }

    /// The ranges of `v`.
    fn ranges_of(&self, v: usize) -> &[(u32, u32)] {
        let (at, n) = self.exact.at[v];
        &self.exact.ranges[at as usize..(at + n) as usize]
    }

    /// Whether `v` is live at a point of position `ord` (for the check in
    /// debug builds that what code reads is live there).
    #[cfg(debug_assertions)]
    pub(super) fn live_near(&self, v: Value, ord: u32) -> bool {
        let r = self.ranges_of(v.index());
        let k = r.partition_point(|&(_, hi)| hi < 3 * ord);
        r.get(k).is_some_and(|&(lo, _)| lo <= 3 * ord + 2)
    }

    /// In debug builds: panics if code reads `v`, which has a register by its
    /// ranges, where it is not live.
    #[cfg(debug_assertions)]
    pub(super) fn check_live(&self, v: Value) {
        let e = &self.exact;
        if e.on
            && e.emitting
            && self.block.is_some()
            && e.at.get(v.index()).is_some_and(|a| a.1 > 0)
            && !self.live_near(v, self.ord)
        {
            panic!(
                "{v} is read at {} where it is not live: {:?}",
                self.ord,
                self.ranges_of(v.index())
            );
        }
    }

    /// The registers `v` may have over its ranges: of its class, not forbidden
    /// at any of its points (`forbid`), and for an entry's parameter no
    /// argument register but the one it arrives in. Also the register it would
    /// best have, as a bit: the one it arrives in, or the one a call it dies
    /// at takes it in.
    fn own_mask(&self, f: &Function, vi: usize, gprs: u16, xmms: usize) -> (u32, u32) {
        let e = &self.exact;
        let v = Value::new(vi);
        let (hint_r, hint_ord) = self.span[vi].arg_hint;
        let r = self.ranges_of(vi);
        let last = r.last().map_or(0, |x| x.1);
        let at_call = hint_r != NO_REG && last == 3 * hint_ord;
        let mut forb = 0;
        for &(lo, hi) in r {
            let hi = if at_call { hi.min(last - 1) } else { hi };
            for pt in lo..=hi {
                forb |= e.forbid[pt as usize];
            }
        }
        let mut hint = 0;
        if at_call {
            // It may be in the register it is passed in.
            forb |= e.forbid[last as usize] & !(1 << hint_r);
            hint = 1 << hint_r;
        }
        let float = f.value_type(v) == Type::F64;
        let class = if float {
            ((1u32 << xmms) - 1) << XMM
        } else {
            u32::from(gprs)
        };
        let mut allowed = class & !forb;
        if !float && matches!(f.value_def(v), ValueDef::Param(b, _) if f.is_entry(b)) {
            let a = arrives_in(f, v);
            let bit = 1u32.checked_shl(u32::from(a)).unwrap_or(0);
            allowed &= !ARG_BITS | bit;
            hint |= bit;
        }
        (allowed, hint & allowed)
    }

    /// Gives registers to the values that `exact_liveness` gave ranges; those
    /// left over go to `unplaced`. `gprs` are the integer registers values may
    /// have, `xmms` how many of `xmm8` up.
    ///
    /// First, values a move would copy one to the other (`copies`, those in
    /// loops first) are joined into groups where none of one group is live
    /// where one of the other is, and both may have some register. Then each
    /// group, those used most first, takes a register free over all its
    /// ranges. A group that finds none is split into its values again.
    pub(super) fn place_exact(
        &mut self,
        f: &Function,
        gprs: u16,
        xmms: usize,
        used: &mut u16,
        unplaced: &mut Vec<u32>,
    ) {
        let n = f.num_values();
        let mut e = std::mem::take(&mut self.exact);
        refill(&mut e.parent, n, u32::MAX);
        refill(&mut e.next, n, 0);
        refill(&mut e.gat, n, (0, 0));
        refill(&mut e.allowed, n, 0);
        refill(&mut e.own, n, (0, 0));
        refill(&mut e.weight, n, 0);
        refill(&mut e.hint, n, 0);
        self.exact = e;
        let max = max_placed();
        let mut members = 0;
        for vi in 0..n {
            if self.exact.at[vi].1 == 0 {
                if self.span[vi].uses > 0
                    && self.konst[vi].is_none()
                    && self.reg[vi] == NO_REG
                    && self.xreg[vi] == NO_REG
                {
                    unplaced.push(vi as u32);
                }
                continue;
            }
            if self.span[vi].slot_only || members >= max {
                unplaced.push(vi as u32);
                continue;
            }
            members += 1;
            let own = self.own_mask(f, vi, gprs, xmms);
            let w = self.spill_weight(Value::new(vi));
            let e = &mut self.exact;
            e.parent[vi] = vi as u32;
            e.next[vi] = vi as u32;
            e.gat[vi] = e.at[vi];
            e.own[vi] = own;
            (e.allowed[vi], e.hint[vi]) = own;
            e.weight[vi] = w;
        }
        let mut e = std::mem::take(&mut self.exact);
        // Groups.
        e.copies.sort_by_key(|c| std::cmp::Reverse(c.0));
        for k in 0..e.copies.len() {
            let (_, a, b) = e.copies[k];
            let (ra, rb) = (find(&mut e.parent, a), find(&mut e.parent, b));
            if ra == u32::MAX || rb == u32::MAX || ra == rb {
                continue;
            }
            let (ra, rb) = (ra as usize, rb as usize);
            let both = e.allowed[ra] & e.allowed[rb];
            if both == 0 || overlap(&e.ranges, e.gat[ra], e.gat[rb]) {
                continue;
            }
            // The two ranges merged, at the end of `ranges`.
            let start = e.ranges.len();
            let (mut i, mut j) = (e.gat[ra].0 as usize, e.gat[rb].0 as usize);
            let (ie, je) = (i + e.gat[ra].1 as usize, j + e.gat[rb].1 as usize);
            while i < ie || j < je {
                let r = if j >= je || i < ie && e.ranges[i] < e.ranges[j] {
                    i += 1;
                    e.ranges[i - 1]
                } else {
                    j += 1;
                    e.ranges[j - 1]
                };
                let len = e.ranges.len();
                if len > start && r.0 <= e.ranges[len - 1].1 + 1 {
                    e.ranges[len - 1].1 = e.ranges[len - 1].1.max(r.1);
                } else {
                    e.ranges.push(r);
                }
            }
            e.gat[ra] = (start as u32, (e.ranges.len() - start) as u32);
            e.parent[rb] = ra as u32;
            e.allowed[ra] = both;
            e.hint[ra] = (e.hint[ra] | e.hint[rb]) & both;
            e.weight[ra] += e.weight[rb];
            e.next.swap(ra, rb);
        }
        // Registers, by groups' weight.
        e.heap.clear();
        for vi in 0..n {
            if e.parent[vi] == vi as u32 {
                let start = e.ranges[e.gat[vi].0 as usize].0;
                e.heap.push((e.weight[vi], std::cmp::Reverse(start), vi as u32));
            }
        }
        while let Some((_, _, g)) = e.heap.pop() {
            let g = g as usize;
            let (at, cnt) = e.gat[g];
            let mut busy = 0;
            for &(lo, hi) in &e.ranges[at as usize..(at + cnt) as usize] {
                for pt in lo..=hi {
                    busy |= e.busy[pt as usize];
                }
            }
            let cand = e.allowed[g] & !busy;
            if cand == 0 {
                if e.next[g] == g as u32 {
                    unplaced.push(g as u32);
                    continue;
                }
                // Split into its values again.
                let mut m = g;
                loop {
                    let nx = e.next[m] as usize;
                    e.parent[m] = m as u32;
                    e.next[m] = m as u32;
                    e.gat[m] = e.at[m];
                    (e.allowed[m], e.hint[m]) = e.own[m];
                    let w = self.spill_weight(Value::new(m));
                    let start = e.ranges[e.at[m].0 as usize].0;
                    e.heap.push((w, std::cmp::Reverse(start), m as u32));
                    if nx == g {
                        break;
                    }
                    m = nx;
                }
                continue;
            }
            let hinted = e.hint[g] & cand;
            let cheap = cand & !CALLEE_SAVED_BITS;
            let k = if hinted != 0 {
                hinted
            } else if cheap != 0 {
                cheap
            } else {
                cand
            }
            .trailing_zeros();
            for &(lo, hi) in &e.ranges[at as usize..(at + cnt) as usize] {
                for pt in lo..=hi {
                    e.busy[pt as usize] |= 1 << k;
                }
            }
            let mut m = g;
            loop {
                if debug() {
                    eprintln!("v{m}: {:?} -> bit {k} (group of v{g})", {
                        let (a, c) = e.at[m];
                        &e.ranges[a as usize..(a + c) as usize]
                    });
                }
                if k >= XMM {
                    self.xreg[m] = 8 + (k - XMM) as u8;
                } else {
                    *used |= 1 << k;
                    self.reg[m] = REGS[k as usize].0;
                }
                m = e.next[m] as usize;
                if m == g {
                    break;
                }
            }
        }
        self.exact = e;
    }
}

/// The root of `v`'s group, or `u32::MAX` if it has none.
fn find(parent: &mut [u32], v: u32) -> u32 {
    let mut r = v;
    while r != u32::MAX && parent[r as usize] != r {
        r = parent[r as usize];
    }
    // Halve the path.
    let mut x = v;
    while x != u32::MAX && parent[x as usize] != r {
        let up = parent[x as usize];
        parent[x as usize] = r;
        x = up;
    }
    r
}

/// Whether ranges `a` and `b` of `ranges` (each `(first, count)`) share a point.
fn overlap(ranges: &[(u32, u32)], a: (u32, u32), b: (u32, u32)) -> bool {
    let ra = &ranges[a.0 as usize..(a.0 + a.1) as usize];
    let rb = &ranges[b.0 as usize..(b.0 + b.1) as usize];
    let (mut i, mut j) = (0, 0);
    while i < ra.len() && j < rb.len() {
        if ra[i].1 < rb[j].0 {
            i += 1;
        } else if rb[j].1 < ra[i].0 {
            j += 1;
        } else {
            return true;
        }
    }
    false
}
