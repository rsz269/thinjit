//! PROTOTYPE, for measuring only: keeps the 8-byte slots at constant offsets
//! from the second pinned parameter (a VM's registers) in SSA values. Loads of
//! a value known are dropped and stores deferred: what may differ from memory
//! is written back before calls, returns, traps and atomics, and on the edges
//! into cold blocks. Assumes that nothing but accesses through that parameter
//! (or it plus a constant) touches the slots, and that calls may.

use crate::ir::{
    BinaryOp, Block, BlockCall, Function, Inst, InstData, Type, Value, ValueDef, for_each_target,
};

const NONE: Value = Value(u32::MAX);
const MEM: Value = Value(u32::MAX - 1);

#[derive(Clone, Copy)]
enum Kind {
    Load(usize),
    Store(usize, Value),
    Barrier,
    Other,
}

struct Phi {
    block: Block,
    loc: usize,
    value: Value,
    ops: Vec<Value>,
    live: bool,
}

struct P<'a> {
    f: &'a mut Function,
    frame: Value,
    offs: Vec<i64>,
    n: usize,
    hot: Vec<bool>,
    mem_block: Vec<bool>,
    preds: Vec<Vec<Block>>,
    left: Vec<u32>,
    sealed: Vec<bool>,
    entry_def: Vec<Value>,
    end_def: Vec<Value>,
    end_load: Vec<Value>,
    phis: Vec<Phi>,
    incomplete: Vec<Vec<usize>>,
    alias: Vec<Value>,
}

fn is_barrier(d: &InstData) -> bool {
    matches!(
        d,
        InstData::Call { .. }
            | InstData::CallIndirect { .. }
            | InstData::TryCall { .. }
            | InstData::TryCallIndirect { .. }
            | InstData::Return { .. }
            | InstData::Trap
            | InstData::AtomicLoad { .. }
            | InstData::AtomicStore { .. }
            | InstData::AtomicRmw { .. }
            | InstData::AtomicCas { .. }
            | InstData::Fence
    )
}

/// Each edge of `inst`, a branch, to be changed.
fn edges_mut(f: &mut Function, inst: Inst, mut g: impl FnMut(&mut Function, &mut BlockCall)) {
    let mut data = *f.inst(inst);
    match &mut data {
        InstData::Jump { dest } => g(f, dest),
        InstData::Brif {
            then_dest,
            else_dest,
            ..
        } => {
            g(f, then_dest);
            g(f, else_dest);
        }
        InstData::BrTable { table, .. } => {
            let t = table.index();
            let mut d = f.jump_tables[t].default;
            g(f, &mut d);
            f.jump_tables[t].default = d;
            for k in 0..f.jump_tables[t].targets.len() {
                let mut c = f.jump_tables[t].targets[k];
                g(f, &mut c);
                f.jump_tables[t].targets[k] = c;
            }
        }
        InstData::TryCall { dests, .. } | InstData::TryCallIndirect { dests, .. } => {
            let k = dests.index();
            let mut d = f.try_dests[k];
            g(f, &mut d.normal);
            g(f, &mut d.pad);
            f.try_dests[k] = d;
        }
        _ => {}
    }
    f.insts[inst.index()] = data;
}

impl P<'_> {
    fn resolve(&self, mut v: Value) -> Value {
        while v.index() < self.alias.len() && self.alias[v.index()] != NONE {
            v = self.alias[v.index()];
        }
        v
    }

    fn new_phi(&mut self, b: Block, loc: usize) -> usize {
        let value = self
            .f
            .make_value(Type::I64, ValueDef::Param(b, u32::MAX));
        self.alias.resize(self.f.num_values(), NONE);
        self.phis.push(Phi {
            block: b,
            loc,
            value,
            ops: Vec::new(),
            live: true,
        });
        self.phis.len() - 1
    }

    fn fill(&mut self, k: usize) {
        let (b, loc) = (self.phis[k].block, self.phis[k].loc);
        for j in 0..self.preds[b.index()].len() {
            let p = self.preds[b.index()][j];
            let v = self.read_end(p, loc);
            self.phis[k].ops.push(v);
        }
    }

    /// The value of `loc` where `b` starts, or `MEM` if memory has it.
    fn read_entry(&mut self, b: Block, loc: usize) -> Value {
        let at = b.index() * self.n + loc;
        if self.entry_def[at] != NONE {
            return self.entry_def[at];
        }
        if self.mem_block[b.index()] {
            self.entry_def[at] = MEM;
            return MEM;
        }
        if !self.sealed[b.index()] {
            let k = self.new_phi(b, loc);
            self.incomplete[b.index()].push(k);
            self.entry_def[at] = self.phis[k].value;
            return self.phis[k].value;
        }
        if self.preds[b.index()].len() == 1 {
            let p = self.preds[b.index()][0];
            let v = self.read_end_raw(p, loc);
            self.entry_def[at] = v;
            return v;
        }
        let k = self.new_phi(b, loc);
        self.entry_def[at] = self.phis[k].value;
        self.fill(k);
        self.phis[k].value
    }

    /// The value of `loc` where `p` ends, or `MEM`.
    fn read_end_raw(&mut self, p: Block, loc: usize) -> Value {
        if !self.hot[p.index()] {
            return MEM;
        }
        let at = p.index() * self.n + loc;
        if self.end_def[at] == NONE {
            let v = self.read_entry(p, loc);
            self.end_def[at] = v;
        }
        self.end_def[at]
    }

    /// The value of `loc` where `p` ends, loaded there if memory has it.
    fn read_end(&mut self, p: Block, loc: usize) -> Value {
        let v = self.read_end_raw(p, loc);
        if v != MEM {
            return v;
        }
        let at = p.index() * self.n + loc;
        if self.end_load[at] == NONE {
            let pos = self.f.block_insts(p).len() - 1;
            let term = self.f.block_insts(p)[pos];
            let loc_ = self.f.srcloc(term);
            let i = self.f.insert_inst(
                p,
                pos,
                InstData::Load {
                    ty: Type::I64,
                    access: Type::I64,
                    signed: false,
                    notrap: true,
                    addr: self.frame,
                    offset: self.offs[loc] as i32,
                },
                &[Type::I64],
                loc_,
            );
            self.end_load[at] = self.f.inst_results(i)[0];
            self.alias.resize(self.f.num_values(), NONE);
        }
        self.end_load[at]
    }

    fn store(&mut self, b: Block, v: Value, loc: usize, srcloc: crate::ir::SourceLoc) -> Inst {
        let i = self.f.append_inst(
            b,
            InstData::Store {
                access: Type::I64,
                value: v,
                addr: self.frame,
                offset: self.offs[loc] as i32,
            },
            &[],
            srcloc,
        );
        self.f.blocks[b.index()].insts.pop();
        i
    }
}

static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn promote(f: &mut Function) -> bool {
    let Some(frame) = f.pinned_values()[1] else {
        return false;
    };
    if let Some(only) = std::env::var("PROMOTE_ONLY").ok().and_then(|m| m.parse::<usize>().ok()) {
        let k = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if k != only {
            return false;
        }
    }
    if let Some(max) = std::env::var("PROMOTE_MAX").ok().and_then(|m| m.parse::<usize>().ok()) {
        let k = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if k >= max {
            return false;
        }
        if k + 1 == max {
            eprintln!("promote: function {k}, {} blocks, {} insts", f.num_blocks(), f.num_insts());
        }
    }
    let nv = f.num_values();
    let layout = f.layout.clone();
    let mut konst: Vec<Option<i64>> = vec![None; nv];
    let mut off: Vec<Option<i64>> = vec![None; nv];
    let mut dynamic = vec![false; nv];
    off[frame.index()] = Some(0);
    // HOST-SPECIFIC (prototype): the register file's base and the frame
    // pointer as the host keeps them in its context (`ctx + 120`, `ctx +
    // 144`); accesses through them may touch the slots.
    let ctx = f.pinned_values()[0];
    for &b in &layout {
        for &i in f.block_insts(b) {
            let r = f.inst_results(i).first().map(|v| v.index());
            match *f.inst(i) {
                InstData::Load { addr, offset, .. }
                    if Some(addr) == ctx && (offset == 120 || offset == 144) =>
                {
                    dynamic[r.unwrap()] = true;
                }
                InstData::Iconst { imm, .. } => konst[r.unwrap()] = Some(imm),
                InstData::Binary {
                    op: BinaryOp::Iadd,
                    args: [x, y],
                } if off[x.index()].is_some() || off[y.index()].is_some() => {
                    let r = r.unwrap();
                    match (off[x.index()], konst[y.index()], off[y.index()], konst[x.index()]) {
                        (Some(a), Some(k), _, _) | (_, _, Some(a), Some(k)) => off[r] = Some(a + k),
                        _ => dynamic[r] = true,
                    }
                }
                InstData::Binary { args: [x, y], .. } => {
                    let d = |v: Value| off[v.index()].is_some() || dynamic[v.index()];
                    if d(x) || d(y) {
                        dynamic[r.unwrap()] = true;
                    }
                }
                _ => {}
            }
        }
    }
    // The slots: 8-byte loads and stores of i64 at constant offsets, which no
    // other access overlaps.
    let mut good = Vec::new();
    let mut bad = Vec::new();
    for &b in &layout {
        for &i in f.block_insts(b) {
            match *f.inst(i) {
                InstData::Load {
                    ty,
                    access,
                    addr,
                    offset,
                    ..
                } => {
                    if let Some(a) = off[addr.index()] {
                        let o = a + offset as i64;
                        if ty == Type::I64 && access == Type::I64 {
                            good.push(o);
                        } else {
                            bad.push((o, access.bytes() as i64));
                        }
                    }
                }
                InstData::Store {
                    access,
                    value,
                    addr,
                    offset,
                } => {
                    if let Some(a) = off[addr.index()] {
                        let o = a + offset as i64;
                        if access == Type::I64 && f.value_type(value) == Type::I64 {
                            good.push(o);
                        } else {
                            bad.push((o, access.bytes() as i64));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    good.sort_unstable();
    good.dedup();
    let mut offs: Vec<i64> = Vec::new();
    for (k, &o) in good.iter().enumerate() {
        let overlaps_good = (k > 0 && good[k - 1] + 8 > o) || good.get(k + 1).is_some_and(|&p| o + 8 > p);
        if !overlaps_good && !bad.iter().any(|&(b, n)| b < o + 8 && o < b + n) {
            offs.push(o);
        }
    }
    // The graph.
    let nb = f.num_blocks();
    let hot: Vec<bool> = (0..nb).map(|b| !f.is_cold(Block::new(b))).collect();
    let mut preds: Vec<Vec<Block>> = vec![Vec::new(); nb];
    let mut mem_block = vec![false; nb];
    mem_block[layout[0].index()] = true;
    for &(b, _) in f.entries() {
        mem_block[b.index()] = true;
    }
    for &b in &layout {
        let Some(&t) = f.block_insts(b).last() else {
            continue;
        };
        let is_try = matches!(
            f.inst(t),
            InstData::TryCall { .. } | InstData::TryCallIndirect { .. }
        );
        for_each_target(f, t, |c| {
            let s = c.block.index();
            if !preds[s].contains(&b) {
                preds[s].push(b);
            }
            if is_try {
                mem_block[s] = true;
            }
        });
    }
    let succs = |f: &Function, b: Block| {
        let mut v: Vec<Block> = Vec::new();
        if let Some(&t) = f.block_insts(b).last() {
            for_each_target(f, t, |c| {
                if !v.contains(&c.block) {
                    v.push(c.block);
                }
            });
        }
        v
    };
    // Reverse postorder of the hot blocks.
    let mut rpo = Vec::new();
    {
        let mut seen = vec![false; nb];
        let mut starts = vec![layout[0]];
        starts.extend(f.entries().iter().map(|&(b, _)| b));
        for s in starts {
            if !hot[s.index()] || seen[s.index()] {
                continue;
            }
            seen[s.index()] = true;
            let mut stack = vec![(s, succs(f, s), 0usize)];
            while let Some((b, ss, k)) = stack.last_mut() {
                if *k < ss.len() {
                    let c = ss[*k];
                    *k += 1;
                    if hot[c.index()] && !seen[c.index()] {
                        seen[c.index()] = true;
                        let cs = succs(f, c);
                        stack.push((c, cs, 0));
                    }
                } else {
                    rpo.push(*b);
                    stack.pop();
                }
            }
        }
        rpo.reverse();
    }
    // (Prototype) Loop-carried slots only: read in the hot code before they
    // are written, where a back edge comes in, and stored in the hot code.
    if offs.len() > 64 {
        return false;
    }
    {
        let at = |o: i64| offs.binary_search(&o).ok();
        let mut pos = vec![usize::MAX; nb];
        for (k, &b) in rpo.iter().enumerate() {
            pos[b.index()] = k;
        }
        let all = if offs.len() == 64 { u64::MAX } else { (1u64 << offs.len()) - 1 };
        let mut uses = vec![0u64; nb];
        let mut defs = vec![0u64; nb];
        let mut stored = 0u64;
        for &b in &rpo {
            let (mut u, mut d) = (0u64, 0u64);
            for &i in f.block_insts(b) {
                match *f.inst(i) {
                    InstData::Load { ty: Type::I64, access: Type::I64, addr, offset, .. } if off[addr.index()].is_some() => {
                        if let Some(l) = at(off[addr.index()].unwrap() + offset as i64) {
                            u |= (1 << l) & !d;
                        }
                    }
                    InstData::Store { access: Type::I64, addr, offset, .. } if off[addr.index()].is_some() => {
                        if let Some(l) = at(off[addr.index()].unwrap() + offset as i64) {
                            d |= 1 << l;
                            stored |= 1 << l;
                        }
                    }
                    InstData::Load { addr, .. } | InstData::Store { addr, .. } if dynamic[addr.index()] => d = all,
                    ref x if is_barrier(x) => d = all,
                    _ => {}
                }
            }
            uses[b.index()] = u;
            defs[b.index()] = d;
        }
        let mut live_in = vec![0u64; nb];
        loop {
            let mut changed = false;
            for &b in rpo.iter().rev() {
                let mut out = 0;
                for s in succs(f, b) {
                    if hot[s.index()] {
                        out |= live_in[s.index()];
                    }
                }
                let li = uses[b.index()] | (out & !defs[b.index()]);
                if li != live_in[b.index()] {
                    live_in[b.index()] = li;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut carried = 0u64;
        for &b in &rpo {
            if preds[b.index()].iter().any(|p| hot[p.index()] && pos[p.index()] >= pos[b.index()]) {
                carried |= live_in[b.index()];
            }
        }
        carried &= stored;
        // (Prototype) At most `PROMOTE_CAP` (3) of them, those read most.
        let cap: u32 = std::env::var("PROMOTE_CAP").ok().and_then(|c| c.parse().ok()).unwrap_or(3);
        if carried.count_ones() > cap {
            let mut reads = vec![0u32; offs.len()];
            for &b in &rpo {
                for &i in f.block_insts(b) {
                    if let InstData::Load { ty: Type::I64, access: Type::I64, addr, offset, .. } = *f.inst(i)
                        && let Some(a) = off[addr.index()]
                        && let Some(l) = at(a + offset as i64)
                    {
                        reads[l] += 1;
                    }
                }
            }
            let mut ls: Vec<usize> = (0..offs.len()).filter(|&l| carried & 1 << l != 0).collect();
            ls.sort_by_key(|&l| std::cmp::Reverse(reads[l]));
            carried = ls[..cap as usize].iter().fold(0, |m, &l| m | 1 << l);
        }
        if std::env::var_os("PROMOTE_ALL_SLOTS").is_none() {
            let mut k = 0;
            offs.retain(|_| {
                k += 1;
                carried & 1 << (k - 1) != 0
            });
        }
    }
    if let Some(mask) = std::env::var("PROMOTE_MASK").ok().and_then(|m| u64::from_str_radix(&m, 2).ok()) {
        let mut k = 0;
        offs.retain(|_| {
            k += 1;
            mask & 1 << (k - 1) != 0
        });
    }
    let n = offs.len();
    if n == 0 || n > 64 {
        return false;
    }
    let loc_of = |o: i64| offs.binary_search(&o).ok();
    let kind = |f: &Function, i: Inst| -> Kind {
        let d = f.inst(i);
        match *d {
            InstData::Load {
                ty: Type::I64,
                access: Type::I64,
                addr,
                offset,
                ..
            } if off[addr.index()].is_some() => {
                match loc_of(off[addr.index()].unwrap() + offset as i64) {
                    Some(l) => Kind::Load(l),
                    None => Kind::Other,
                }
            }
            InstData::Store {
                access: Type::I64,
                value,
                addr,
                offset,
            } if off[addr.index()].is_some() && f.value_type(value) == Type::I64 => {
                match loc_of(off[addr.index()].unwrap() + offset as i64) {
                    Some(l) => Kind::Store(l, value),
                    None => Kind::Other,
                }
            }
            InstData::Load { addr, .. } | InstData::Store { addr, .. } if dynamic[addr.index()] => {
                Kind::Barrier
            }
            _ if is_barrier(d) => Kind::Barrier,
            _ => Kind::Other,
        }
    };

    // (Prototype restriction) Only where the hot code calls nothing.
    if std::env::var_os("PROMOTE_ANY").is_none()
        && layout.iter().any(|&b| {
            hot[b.index()]
                && f.block_insts(b).iter().any(|&i| {
                    !matches!(f.inst(i), InstData::Return { .. }) && matches!(kind(f, i), Kind::Barrier)
                })
        })
    {
        return false;
    }
    // What may differ from memory where each hot block starts.
    let mut dirty_in = vec![0u64; nb];
    let mut dirty_out = vec![0u64; nb];
    let wb_end: Vec<bool> = (0..nb)
        .map(|b| {
            let b = Block::new(b);
            f.block_insts(b).last().is_some_and(|&t| !is_barrier(f.inst(t)))
                && succs(f, b).iter().any(|s| hot[s.index()] && mem_block[s.index()])
        })
        .collect();
    loop {
        let mut changed = false;
        for &b in &rpo {
            let bi = b.index();
            let mut m = 0;
            if !mem_block[bi] {
                for p in &preds[bi] {
                    if hot[p.index()] {
                        m |= dirty_out[p.index()];
                    }
                }
            }
            dirty_in[bi] = m;
            for &i in f.block_insts(b) {
                match kind(f, i) {
                    Kind::Store(l, _) => m |= 1 << l,
                    Kind::Barrier => m = 0,
                    _ => {}
                }
            }
            if wb_end[bi] {
                m = 0;
            }
            if m != dirty_out[bi] {
                dirty_out[bi] = m;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let dbg = std::env::var_os("PROMOTE_DEBUG").is_some_and(|d| d.to_str() == Some(f.name.as_str()));
    if std::env::var_os("PROMOTE_NAMES").is_some() {
        eprintln!("promote: {:?} {n} slots", f.name);
    }
    if dbg {
        eprintln!("offs {offs:?}");
        for &b in &rpo {
            eprintln!(
                "{b} hot {} mem {} wb_end {} in {:b} out {:b} preds {:?} succs {:?} cold? {}",
                hot[b.index()], mem_block[b.index()], wb_end[b.index()], dirty_in[b.index()],
                dirty_out[b.index()], preds[b.index()], succs(f, b), f.is_cold(b)
            );
        }
    }
    let kinds: Vec<Vec<(Inst, Kind)>> = (0..nb)
        .map(|b| {
            if hot[b] {
                f.block_insts(Block::new(b))
                    .iter()
                    .map(|&i| (i, kind(f, i)))
                    .collect()
            } else {
                Vec::new()
            }
        })
        .collect();
    let left: Vec<u32> = (0..nb)
        .map(|b| preds[b].iter().filter(|p| hot[p.index()]).count() as u32)
        .collect();
    let sealed = left.iter().map(|&k| k == 0).collect();
    let mut p = P {
        f,
        frame,
        offs,
        n,
        hot,
        mem_block,
        preds,
        left,
        sealed,
        entry_def: vec![NONE; nb * n],
        end_def: vec![NONE; nb * n],
        end_load: vec![NONE; nb * n],
        phis: Vec::new(),
        incomplete: vec![Vec::new(); nb],
        alias: vec![NONE; nv],
    };
    let mut cold_edges: Vec<(Block, Block, Vec<(usize, Value)>)> = Vec::new();
    for &b in &rpo {
        let bi = b.index();
        let mut cur = vec![NONE; n];
        let mut dirty = dirty_in[bi];
        let ss = succs(p.f, b);
        let old = std::mem::take(&mut p.f.blocks[bi].insts);
        let mut new = Vec::with_capacity(old.len());
        let last = kinds[bi].len() - 1;
        for (k, &(i, kd)) in kinds[bi].iter().enumerate() {
            let srcloc = p.f.srcloc(i);
            if k == last && !matches!(kd, Kind::Barrier) {
                // The branch: written back before it if it goes to a block
                // that starts with memory up to date, else on the edges into
                // cold blocks.
                if wb_end[bi] {
                    for l in 0..n {
                        if dirty & 1 << l != 0 {
                            let v = if cur[l] != NONE { cur[l] } else { p.read_entry(b, l) };
                            if v != MEM {
                                new.push(p.store(b, v, l, srcloc));
                            }
                        }
                    }
                    dirty = 0;
                }
                for &s in &ss {
                    if !p.hot[s.index()] && dirty != 0 {
                        let mut list = Vec::new();
                        for l in 0..n {
                            if dirty & 1 << l != 0 {
                                let v = if cur[l] != NONE { cur[l] } else { p.read_entry(b, l) };
                                if v != MEM {
                                    list.push((l, v));
                                }
                            }
                        }
                        if !list.is_empty() {
                            cold_edges.push((b, s, list));
                        }
                    }
                }
                new.push(i);
                continue;
            }
            match kd {
                Kind::Load(l) => {
                    let v = if cur[l] != NONE { cur[l] } else { p.read_entry(b, l) };
                    let r = p.f.inst_results(i)[0];
                    if v == MEM {
                        cur[l] = r;
                        new.push(i);
                    } else {
                        p.alias[r.index()] = v;
                        cur[l] = v;
                    }
                }
                Kind::Store(l, v) => {
                    cur[l] = v;
                    dirty |= 1 << l;
                }
                Kind::Barrier => {
                    for l in 0..n {
                        if dirty & 1 << l != 0 {
                            let v = if cur[l] != NONE { cur[l] } else { p.read_entry(b, l) };
                            if v != MEM {
                                new.push(p.store(b, v, l, srcloc));
                            }
                        }
                    }
                    dirty = 0;
                    cur.iter_mut().for_each(|c| *c = MEM);
                    new.push(i);
                }
                Kind::Other => new.push(i),
            }
        }
        p.f.blocks[bi].insts = new;
        for l in 0..n {
            p.end_def[bi * n + l] = cur[l];
        }
        debug_assert_eq!(dirty, dirty_out[bi], "{b}");
        for s in succs(p.f, b) {
            let si = s.index();
            if p.hot[si] && !p.sealed[si] {
                p.left[si] -= 1;
                if p.left[si] == 0 {
                    p.sealed[si] = true;
                    for k in std::mem::take(&mut p.incomplete[si]) {
                        p.fill(k);
                    }
                }
            }
        }
    }
    // Phis that stand for one value.
    loop {
        let mut changed = false;
        for k in 0..p.phis.len() {
            if !p.phis[k].live {
                continue;
            }
            let me = p.phis[k].value;
            let mut same = NONE;
            let mut trivial = true;
            for &op in &p.phis[k].ops {
                let op = p.resolve(op);
                if op == me || op == same {
                    continue;
                }
                if same != NONE {
                    trivial = false;
                    break;
                }
                same = op;
            }
            if trivial && same != NONE {
                p.alias[me.index()] = same;
                p.phis[k].live = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // The others become block parameters.
    let mut by_block: Vec<Vec<usize>> = vec![Vec::new(); nb];
    for (k, phi) in p.phis.iter().enumerate() {
        if phi.live {
            by_block[phi.block.index()].push(k);
        }
    }
    for bi in 0..nb {
        if by_block[bi].is_empty() {
            continue;
        }
        let b = Block::new(bi);
        for &k in &by_block[bi] {
            let v = p.phis[k].value;
            let at = p.f.blocks[bi].params.len() as u32;
            p.f.values[v.index()].def = ValueDef::Param(b, at);
            p.f.blocks[bi].params.push(v);
        }
        for j in 0..p.preds[bi].len() {
            let pred = p.preds[bi][j];
            let extra: Vec<Value> = by_block[bi]
                .iter()
                .map(|&k| p.resolve(p.phis[k].ops[j]))
                .collect();
            let term = *p.f.block_insts(pred).last().unwrap();
            edges_mut(p.f, term, |f, c| {
                if c.block == b {
                    let mut args = f.list(c.args).to_vec();
                    args.extend_from_slice(&extra);
                    c.args = f.make_list(&args);
                }
            });
        }
    }
    if dbg {
        eprintln!("cold edges {cold_edges:?}");
    }
    // Write-backs on the edges into cold blocks.
    let mut edge_count = vec![0u32; nb];
    for &b in &p.f.layout.clone() {
        if let Some(&t) = p.f.block_insts(b).last() {
            for_each_target(p.f, t, |c| edge_count[c.block.index()] += 1);
        }
    }
    for (b, s, list) in cold_edges {
        let term = *p.f.block_insts(b).last().unwrap();
        let srcloc = p.f.srcloc(term);
        if edge_count[s.index()] == 1 {
            for (k, &(l, v)) in list.iter().enumerate() {
                let i = p.store(s, v, l, srcloc);
                p.f.blocks[s.index()].insts.insert(k, i);
            }
            continue;
        }
        let at = p.f.layout.iter().position(|&x| x == b).unwrap();
        let mut splits = Vec::new();
        edges_mut(p.f, term, |f, c| {
            if c.block == s {
                let e = f.create_block();
                splits.push((e, *c));
                *c = BlockCall {
                    block: e,
                    args: f.make_list(&[]),
                };
            }
        });
        for (k, (e, c)) in splits.into_iter().enumerate() {
            p.f.blocks[e.index()].in_layout = true;
            p.f.layout.insert(at + 1 + k, e);
            p.f.set_cold(e);
            for &(l, v) in &list {
                let i = p.store(e, v, l, srcloc);
                p.f.blocks[e.index()].insts.push(i);
            }
            p.f.append_inst(e, InstData::Jump { dest: c }, &[], srcloc);
        }
    }
    // Every use of a dropped load or phi reads what stands for it.
    p.alias.resize(p.f.num_values(), NONE);
    let alias = std::mem::take(&mut p.alias);
    let r = |mut v: Value| {
        while alias[v.index()] != NONE {
            v = alias[v.index()];
        }
        v
    };
    let layout = p.f.layout.clone();
    for &b in &layout {
        for k in 0..p.f.block_insts(b).len() {
            let i = p.f.block_insts(b)[k];
            let mut d = *p.f.inst(i);
            let mut lists = Vec::new();
            match &mut d {
                InstData::Unary { arg, .. } | InstData::Convert { arg, .. } => *arg = r(*arg),
                InstData::Binary { args, .. }
                | InstData::Overflow { args, .. }
                | InstData::Icmp { args, .. }
                | InstData::Fcmp { args, .. } => *args = args.map(r),
                InstData::Select { cond, args } => {
                    *cond = r(*cond);
                    *args = args.map(r);
                }
                InstData::Load { addr, .. } | InstData::AtomicLoad { addr, .. } => *addr = r(*addr),
                InstData::Store { value, addr, .. } | InstData::AtomicStore { value, addr } => {
                    *value = r(*value);
                    *addr = r(*addr);
                }
                InstData::AtomicRmw { addr, value, .. } => {
                    *addr = r(*addr);
                    *value = r(*value);
                }
                InstData::AtomicCas {
                    addr,
                    expected,
                    replacement,
                } => {
                    *addr = r(*addr);
                    *expected = r(*expected);
                    *replacement = r(*replacement);
                }
                InstData::StackStore { value, .. } => *value = r(*value),
                InstData::Call { args, .. } | InstData::Return { args } => lists.push(*args),
                InstData::CallIndirect { callee, args, .. } => {
                    *callee = r(*callee);
                    lists.push(*args);
                }
                InstData::TryCall { args, .. } => lists.push(*args),
                InstData::TryCallIndirect { callee, args, .. } => {
                    *callee = r(*callee);
                    lists.push(*args);
                }
                InstData::Brif { cond, .. } => *cond = r(*cond),
                InstData::BrTable { index, .. } => *index = r(*index),
                _ => {}
            }
            p.f.insts[i.index()] = d;
            for_each_target(p.f, i, |c| lists.push(c.args));
            for list in lists {
                for v in p.f.list_mut(list) {
                    *v = r(*v);
                }
            }
        }
    }
    true
}
