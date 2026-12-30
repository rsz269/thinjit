//! Checks a function before compilation: types, block structure, and that every
//! use of a value is dominated by its definition.
//!
//! Code generation assumes a verified function. A front end that produces
//! correct IR can skip verification (`Module::set_verify(false)`) to compile
//! faster; tests and debug builds should not.

use crate::ir::*;
use std::fmt::Write;

/// Every problem found in `func`, or `Ok`.
pub fn verify(func: &Function) -> Result<(), String> {
    let mut v = Verifier {
        func,
        errors: String::new(),
        pos: vec![(u32::MAX, 0); func.num_insts()],
    };
    v.run();
    if v.errors.is_empty() {
        Ok(())
    } else {
        Err(v.errors)
    }
}

struct Verifier<'a> {
    func: &'a Function,
    errors: String,
    /// For each instruction: the index of its block in the layout and its place
    /// in that block.
    pos: Vec<(u32, u32)>,
}

impl Verifier<'_> {
    fn error(&mut self, inst: Option<Inst>, msg: std::fmt::Arguments) {
        let f = self.func;
        match inst {
            Some(i) => {
                let _ = writeln!(self.errors, "%{}: {i}: {msg}", f.name);
            }
            None => {
                let _ = writeln!(self.errors, "%{}: {msg}", f.name);
            }
        }
    }

    fn run(&mut self) {
        let f = self.func;
        let Some(&entry) = f.layout().first() else {
            self.error(None, format_args!("the function has no blocks"));
            return;
        };
        let entry_params = f.block_params(entry);
        let sig_params = &f.signature.params;
        if entry_params.len() != sig_params.len()
            || entry_params
                .iter()
                .zip(sig_params)
                .any(|(&v, &t)| f.value_type(v) != t)
        {
            let params: Vec<Type> = entry_params.iter().map(|&v| f.value_type(v)).collect();
            self.error(
                None,
                format_args!(
                    "the entry block's parameters {params:?} differ from the signature's {:?}",
                    f.signature.params
                ),
            );
        }
        for &n in f.pinned_params() {
            match f.signature.params.get(n) {
                None => self.error(
                    None,
                    format_args!(
                        "pinned parameter {n} is out of range ({} parameters)",
                        f.signature.params.len()
                    ),
                ),
                Some(ty) if !ty.is_int() => self.error(
                    None,
                    format_args!("pinned parameter {n} is {ty}, expected an integer"),
                ),
                _ => {}
            }
        }
        self.check_entries();
        for (bi, &block) in f.layout().iter().enumerate() {
            let insts = f.block_insts(block);
            match insts.last() {
                None => self.error(
                    None,
                    format_args!("{block} is empty: a block ends with a terminator"),
                ),
                Some(&last) if !f.inst(last).is_terminator() => self.error(
                    Some(last),
                    format_args!("{block} does not end with a terminator"),
                ),
                _ => {}
            }
            for (n, &inst) in insts.iter().enumerate() {
                self.pos[inst.index()] = (bi as u32, n as u32);
                if n + 1 < insts.len() && f.inst(inst).is_terminator() {
                    self.error(
                        Some(inst),
                        format_args!("a terminator in the middle of {block}"),
                    );
                }
            }
        }
        for &block in f.layout() {
            for &inst in f.block_insts(block) {
                self.check_types(inst);
            }
        }
        if self.errors.is_empty() {
            self.check_dominance();
        }
    }

    fn ty(&self, v: Value) -> Type {
        self.func.value_type(v)
    }

    fn valid_value(&mut self, inst: Inst, v: Value) -> bool {
        if v.index() >= self.func.num_values() {
            self.error(Some(inst), format_args!("{v} does not exist"));
            false
        } else {
            true
        }
    }

    fn expect(&mut self, inst: Inst, v: Value, ty: Type) {
        if self.valid_value(inst, v) && self.ty(v) != ty {
            self.error(
                Some(inst),
                format_args!("{v} is {}, expected {ty}", self.ty(v)),
            );
        }
    }

    fn expect_int(&mut self, inst: Inst, v: Value) {
        if self.valid_value(inst, v) && !self.ty(v).is_int() {
            self.error(
                Some(inst),
                format_args!("{v} is {}, expected an integer", self.ty(v)),
            );
        }
    }

    fn expect_args(
        &mut self,
        inst: Inst,
        what: impl std::fmt::Display,
        args: &[Value],
        types: &[Type],
    ) {
        let mut all_valid = true;
        for &v in args {
            all_valid &= self.valid_value(inst, v);
        }
        if !all_valid {
            return;
        }
        if args.len() != types.len() || args.iter().zip(types).any(|(&v, &t)| self.ty(v) != t) {
            let got: Vec<Type> = args.iter().map(|&v| self.ty(v)).collect();
            self.error(
                Some(inst),
                format_args!("{what} takes {types:?}, given {got:?}"),
            );
        }
    }

    /// The arguments of a call of `what`, a function with the signature `sig`.
    fn expect_call(
        &mut self,
        inst: Inst,
        what: impl std::fmt::Display,
        args: &[Value],
        sig: &Signature,
    ) {
        let pins = sig.params.iter().take_while(|t| t.is_int()).count();
        if sig.call_conv == CallConv::Pinned && pins < 2 {
            let types = &sig.params;
            self.error(
                Some(inst),
                format_args!("{what} takes {types:?}: `CallConv::Pinned` starts with two integers"),
            );
        }
        self.expect_args(inst, what, args, &sig.params);
    }

    /// A `try_call`'s destinations, if they exist.
    fn dests(&mut self, inst: Inst, d: TryDests) -> Option<TryDestsData> {
        if d.index() >= self.func.num_try_dests() {
            self.error(Some(inst), format_args!("{d} does not exist"));
            return None;
        }
        Some(self.func.try_dests(d))
    }

    /// Checks the entries `add_entry` added: blocks with code, other than the
    /// first, each once, whose parameters are the signature's but the pinned
    /// one, which must be an integer, in the function's calling convention
    /// and returning what it returns.
    fn check_entries(&mut self) {
        let f = self.func;
        for (n, (block, sig)) in f.entries().iter().enumerate() {
            let block = *block;
            let msg = if block.index() >= f.num_blocks() || !f.blocks[block.index()].in_layout {
                Some("has no code".to_string())
            } else if f.layout()[0] == block || f.entries()[..n].iter().any(|e| e.0 == block) {
                Some("is an entry already".to_string())
            } else if sig.returns != f.signature.returns || sig.call_conv != f.signature.call_conv {
                Some("must return what the function does, in its calling convention".to_string())
            } else if (f.pinned_params().iter()).any(|&k| {
                sig.params.get(k) != f.signature.params.get(k)
                    || sig.params.get(k).is_none_or(|t| !t.is_int())
            }) {
                Some(
                    "must take the pinned parameter, an integer, where the function does"
                        .to_string(),
                )
            } else {
                let mut want = sig.params.to_vec();
                for &k in f.pinned_params().iter().rev() {
                    want.remove(k);
                }
                let have: Vec<Type> = f
                    .block_params(block)
                    .iter()
                    .map(|&v| f.value_type(v))
                    .collect();
                (have != want).then(|| {
                    format!(
                        "takes {have:?}, but its signature less the pinned parameter is {want:?}"
                    )
                })
            };
            if let Some(msg) = msg {
                self.error(None, format_args!("entry {block} {msg}"));
            }
        }
    }

    fn check_block_call(&mut self, inst: Inst, call: BlockCall) {
        self.check_block_call_after(inst, call, &[]);
    }

    /// Checks a branch whose destination's first parameters take `results` (a
    /// `try_call`'s return values) and the rest the branch's arguments.
    fn check_block_call_after(&mut self, inst: Inst, call: BlockCall, results: &[Type]) {
        let f = self.func;
        if call.block.index() >= f.num_blocks() || !f.blocks[call.block.index()].in_layout {
            self.error(
                Some(inst),
                format_args!("branch to {}, which has no code", call.block),
            );
            return;
        }
        if f.is_entry(call.block) {
            self.error(Some(inst), format_args!("branch to an entry block"));
        }
        let bparams = f.block_params(call.block);
        if bparams.len() < results.len()
            || bparams
                .iter()
                .zip(results)
                .any(|(&v, &t)| f.value_type(v) != t)
        {
            let types: Vec<Type> = bparams.iter().map(|&v| f.value_type(v)).collect();
            self.error(
                Some(inst),
                format_args!(
                    "{} must take the call's results {results:?} first, but takes {types:?}",
                    call.block
                ),
            );
            return;
        }
        let args = f.list(call.args);
        let rest = &bparams[results.len()..];
        let mut all_valid = true;
        for &v in args {
            all_valid &= self.valid_value(inst, v);
        }
        if !all_valid {
            return;
        }
        if args.len() != rest.len()
            || args
                .iter()
                .zip(rest)
                .any(|(&a, &p)| f.value_type(a) != f.value_type(p))
        {
            let types: Vec<Type> = rest.iter().map(|&v| f.value_type(v)).collect();
            let got: Vec<Type> = args.iter().map(|&v| f.value_type(v)).collect();
            self.error(
                Some(inst),
                format_args!("{} takes {types:?}, given {got:?}", call.block),
            );
        }
    }

    fn check_slot_access(&mut self, inst: Inst, slot: StackSlot, offset: i32, ty: Type) {
        let f = self.func;
        if slot.index() >= f.num_stack_slots() {
            self.error(Some(inst), format_args!("{slot} does not exist"));
        } else if offset < 0 || offset as u64 + ty.bytes() as u64 > f.stack_slot_size(slot) as u64 {
            self.error(
                Some(inst),
                format_args!("{} bytes at offset {offset} are outside {slot}", ty.bytes()),
            );
        }
    }

    fn check_atomic_type(&mut self, inst: Inst, ty: Type) {
        if !ty.is_int() {
            self.error(
                Some(inst),
                format_args!("atomic accesses are on integers, not {ty}"),
            );
        }
    }

    fn check_types(&mut self, inst: Inst) {
        let f = self.func;
        match *f.inst(inst) {
            InstData::Iconst { ty, .. } => {
                if !ty.is_int() {
                    self.error(Some(inst), format_args!("iconst of {ty}: use f64const"));
                }
            }
            InstData::F64const { .. } | InstData::Trap => {}
            InstData::Unary { op, arg } => {
                if op.is_float() {
                    self.expect(inst, arg, Type::F64);
                } else {
                    self.expect_int(inst, arg);
                }
            }
            InstData::Binary { op, args: [a, b] } => {
                if !self.valid_value(inst, a) {
                    self.valid_value(inst, b);
                    return;
                }
                if op.is_float() {
                    self.expect(inst, a, Type::F64);
                } else if op == BinaryOp::Umulhi {
                    self.expect(inst, a, Type::I64);
                } else if op == BinaryOp::Rotr && !matches!(self.ty(a), Type::I32 | Type::I64) {
                    self.error(
                        Some(inst),
                        format_args!("{op:?} takes i32 or i64, not {}", self.ty(a)),
                    );
                } else {
                    self.expect_int(inst, a);
                }
                self.expect(inst, b, self.ty(a));
            }
            InstData::Overflow { args: [a, b], .. } => {
                if !self.valid_value(inst, a) {
                    self.valid_value(inst, b);
                    return;
                }
                if !matches!(self.ty(a), Type::I32 | Type::I64) {
                    self.error(
                        Some(inst),
                        format_args!("overflow arithmetic is on i32 or i64, given {}", self.ty(a)),
                    );
                }
                self.expect(inst, b, self.ty(a));
            }
            InstData::Convert { op, ty, arg } => {
                if !self.valid_value(inst, arg) {
                    return;
                }
                let from = self.ty(arg);
                let ok = match op {
                    ConvertOp::Uextend | ConvertOp::Sextend => {
                        from.is_int() && ty.is_int() && ty.bits() > from.bits()
                    }
                    ConvertOp::Ireduce => from.is_int() && ty.is_int() && ty.bits() < from.bits(),
                    ConvertOp::FcvtFromSint => from.is_int() && ty == Type::F64,
                    ConvertOp::FcvtToSint => from == Type::F64 && ty.is_int(),
                    ConvertOp::Bitcast => {
                        matches!((from, ty), (Type::I64, Type::F64) | (Type::F64, Type::I64))
                    }
                };
                if !ok {
                    self.error(
                        Some(inst),
                        format_args!("cannot convert {from} to {ty} this way"),
                    );
                }
            }
            InstData::Icmp { args: [a, b], .. } => {
                if !self.valid_value(inst, a) {
                    self.valid_value(inst, b);
                    return;
                }
                self.expect_int(inst, a);
                self.expect(inst, b, self.ty(a));
            }
            InstData::Fcmp { args: [a, b], .. } => {
                self.expect(inst, a, Type::F64);
                self.expect(inst, b, Type::F64);
            }
            InstData::Select { cond, args: [a, b] } => {
                self.expect_int(inst, cond);
                if !self.valid_value(inst, a) {
                    self.valid_value(inst, b);
                    return;
                }
                self.expect(inst, b, self.ty(a));
            }
            InstData::Load {
                ty, access, addr, ..
            } => {
                self.expect(inst, addr, Type::I64);
                let ok =
                    access == ty || (ty.is_int() && access.is_int() && access.bits() < ty.bits());
                if !ok {
                    self.error(Some(inst), format_args!("cannot load {access} as {ty}"));
                }
            }
            InstData::Store {
                access,
                value,
                addr,
                ..
            } => {
                self.expect(inst, addr, Type::I64);
                if !self.valid_value(inst, value) {
                    return;
                }
                let ty = self.ty(value);
                let ok =
                    access == ty || (ty.is_int() && access.is_int() && access.bits() < ty.bits());
                if !ok {
                    self.error(Some(inst), format_args!("cannot store {ty} as {access}"));
                }
            }
            InstData::StackAddr { slot, offset } => {
                if slot.index() >= f.num_stack_slots() {
                    self.error(Some(inst), format_args!("{slot} does not exist"));
                } else if offset < 0 || offset as u32 > f.stack_slot_size(slot) {
                    self.error(
                        Some(inst),
                        format_args!("offset {offset} is outside {slot}"),
                    );
                }
            }
            InstData::StackLoad { ty, slot, offset } => {
                self.check_slot_access(inst, slot, offset, ty)
            }
            InstData::StackStore {
                value,
                slot,
                offset,
            } => {
                if self.valid_value(inst, value) {
                    self.check_slot_access(inst, slot, offset, self.ty(value));
                }
            }
            InstData::Call { func, args } => {
                if func.index() >= f.func_refs.len() {
                    self.error(Some(inst), format_args!("{func} was not imported"));
                } else {
                    let sig = &f.func_ref(func).sig;
                    self.expect_call(inst, func, f.list(args), sig);
                }
            }
            InstData::CallIndirect { sig, callee, args } => {
                self.expect(inst, callee, Type::I64);
                if sig.index() >= f.sigs.len() {
                    self.error(Some(inst), format_args!("{sig} was not imported"));
                } else {
                    self.expect_call(inst, sig, f.list(args), f.sig_ref(sig));
                }
            }
            InstData::Jump { dest } => self.check_block_call(inst, dest),
            InstData::BrTable { index, table } => {
                self.expect_int(inst, index);
                if table.index() >= f.num_jump_tables() {
                    self.error(Some(inst), format_args!("{table} does not exist"));
                } else {
                    let t = f.jump_table(table);
                    self.check_block_call(inst, t.default);
                    for &c in &t.targets {
                        self.check_block_call(inst, c);
                    }
                }
            }
            InstData::TryCall { func, args, dests } => {
                let Some(TryDestsData { normal, pad }) = self.dests(inst, dests) else {
                    return;
                };
                if func.index() >= f.func_refs.len() {
                    self.error(Some(inst), format_args!("{func} was not imported"));
                } else {
                    let sig = &f.func_ref(func).sig;
                    self.expect_call(inst, func, f.list(args), sig);
                    self.check_block_call_after(inst, normal, &sig.returns);
                }
                self.check_block_call(inst, pad);
            }
            InstData::TryCallIndirect {
                sig,
                callee,
                args,
                dests,
            } => {
                let Some(TryDestsData { normal, pad }) = self.dests(inst, dests) else {
                    return;
                };
                self.expect(inst, callee, Type::I64);
                if sig.index() >= f.sigs.len() {
                    self.error(Some(inst), format_args!("{sig} was not imported"));
                } else {
                    let s = f.sig_ref(sig);
                    self.expect_call(inst, sig, f.list(args), s);
                    self.check_block_call_after(inst, normal, &s.returns);
                }
                self.check_block_call(inst, pad);
            }
            InstData::GetFramePointer
            | InstData::GetStackPointer
            | InstData::Fence
            | InstData::CompilerFence => {}
            InstData::IsLinked { func } => {
                if func.index() >= f.func_refs.len() {
                    self.error(Some(inst), format_args!("{func} was not imported"));
                }
            }
            InstData::AtomicLoad { ty, addr } => {
                self.expect(inst, addr, Type::I64);
                self.check_atomic_type(inst, ty);
            }
            InstData::AtomicStore { value, addr } | InstData::AtomicRmw { value, addr, .. } => {
                self.expect(inst, addr, Type::I64);
                if self.valid_value(inst, value) {
                    self.check_atomic_type(inst, self.ty(value));
                }
            }
            InstData::AtomicCas {
                addr,
                expected,
                replacement,
            } => {
                self.expect(inst, addr, Type::I64);
                if !self.valid_value(inst, expected) {
                    self.valid_value(inst, replacement);
                    return;
                }
                self.check_atomic_type(inst, self.ty(expected));
                self.expect(inst, replacement, self.ty(expected));
            }
            InstData::Brif {
                cond,
                then_dest,
                else_dest,
            } => {
                self.expect_int(inst, cond);
                self.check_block_call(inst, then_dest);
                self.check_block_call(inst, else_dest);
            }
            InstData::Return { args } => {
                self.expect_args(inst, "return", f.list(args), &f.signature.returns);
            }
        }
    }

    /// Checks that each value is defined before its uses, in reachable code, with
    /// dominators computed as Cooper, Harvey and Kennedy do ("A simple, fast
    /// dominance algorithm", 2001). With several entries, a root of no code
    /// comes before them all (numbered after the blocks); the pinned
    /// parameter, which every entry gives, is defined there.
    fn check_dominance(&mut self) {
        let f = self.func;
        let nb = f.layout().len();
        let mut layout_index = vec![usize::MAX; f.num_blocks()];
        for (i, &b) in f.layout().iter().enumerate() {
            layout_index[b.index()] = i;
        }
        let root = nb;
        let roots: Vec<usize> = std::iter::once(0)
            .chain(f.entries().iter().map(|e| layout_index[e.0.index()]))
            .collect();
        let succs = |bi: usize| -> Vec<usize> {
            if bi == root {
                return roots.clone();
            }
            let last = *f.block_insts(f.layout()[bi]).last().unwrap();
            let mut dests = Vec::new();
            f.branch_destinations(last, &mut dests);
            dests
                .iter()
                .map(|c| layout_index[c.block.index()])
                .collect()
        };
        let nb = nb + 1;
        // Reverse postorder from the root, iteratively.
        let mut rpo_num = vec![usize::MAX; nb];
        let mut postorder = Vec::with_capacity(nb);
        let mut visited = vec![false; nb];
        let mut stack = vec![(root, succs(root), 0usize)];
        visited[root] = true;
        while let Some((b, ss, i)) = stack.last_mut() {
            if *i < ss.len() {
                let s = ss[*i];
                *i += 1;
                if !visited[s] {
                    visited[s] = true;
                    let s_succs = succs(s);
                    stack.push((s, s_succs, 0));
                }
            } else {
                postorder.push(*b);
                stack.pop();
            }
        }
        let rpo: Vec<usize> = postorder.iter().rev().copied().collect();
        for (n, &b) in rpo.iter().enumerate() {
            rpo_num[b] = n;
        }
        let mut dests = Vec::new();
        let mut preds = vec![Vec::new(); nb];
        for &b in &rpo {
            if b == root {
                for &r in &roots {
                    preds[r].push(root);
                }
                continue;
            }
            dests.clear();
            let last = *f.block_insts(f.layout()[b]).last().unwrap();
            f.branch_destinations(last, &mut dests);
            for c in &dests {
                preds[layout_index[c.block.index()]].push(b);
            }
        }
        let mut idom = vec![usize::MAX; nb];
        idom[root] = root;
        let intersect = |idom: &[usize], mut a: usize, mut b: usize| {
            while a != b {
                while rpo_num[a] > rpo_num[b] {
                    a = idom[a];
                }
                while rpo_num[b] > rpo_num[a] {
                    b = idom[b];
                }
            }
            a
        };
        let mut changed = true;
        while changed {
            changed = false;
            for &b in rpo.iter().skip(1) {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] != usize::MAX {
                        new = if new == usize::MAX {
                            p
                        } else {
                            intersect(&idom, p, new)
                        };
                    }
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let dominates = |a: usize, mut b: usize| loop {
            if a == b {
                return true;
            }
            if b == root || idom[b] == usize::MAX {
                return false;
            }
            b = idom[b];
        };
        let pinned = f.pinned_values();
        for (bi, &block) in f.layout().iter().enumerate() {
            if !visited[bi] {
                continue; // unreachable code is not checked
            }
            for (n, &inst) in f.block_insts(block).iter().enumerate() {
                for_each_operand(f, inst, |v| {
                    let ok = match f.value_def(v) {
                        _ if pinned.contains(&Some(v)) => true,
                        ValueDef::Param(b, _) => {
                            let db = layout_index[b.index()];
                            db != usize::MAX && visited[db] && dominates(db, bi)
                        }
                        ValueDef::Result(i, _) => {
                            let (db, dn) = self.pos[i.index()];
                            let db = db as usize;
                            db != u32::MAX as usize
                                && visited[db]
                                && if db == bi {
                                    (dn as usize) < n
                                } else {
                                    dominates(db, bi)
                                }
                        }
                    };
                    if !ok {
                        self.error(
                            Some(inst),
                            format_args!("{v} is used where its definition does not dominate"),
                        );
                    }
                });
            }
        }
    }
}

/// The values an instruction reads, appended to `out`.
pub fn operands(f: &Function, inst: Inst, out: &mut Vec<Value>) {
    for_each_operand(f, inst, |v| out.push(v));
}

/// Calls `visit` with each value `inst` reads, branch arguments included, in
/// the order `operands` gives them.
#[inline]
pub fn for_each_operand(f: &Function, inst: Inst, mut visit: impl FnMut(Value)) {
    match *f.inst(inst) {
        InstData::Iconst { .. }
        | InstData::F64const { .. }
        | InstData::StackAddr { .. }
        | InstData::StackLoad { .. }
        | InstData::GetFramePointer
        | InstData::GetStackPointer
        | InstData::IsLinked { .. }
        | InstData::Fence
        | InstData::CompilerFence
        | InstData::Trap => {}
        InstData::AtomicLoad { addr, .. } => visit(addr),
        InstData::StackStore { value, .. } => visit(value),
        InstData::AtomicStore { value, addr } | InstData::AtomicRmw { value, addr, .. } => {
            visit(addr);
            visit(value)
        }
        InstData::AtomicCas {
            addr,
            expected,
            replacement,
        } => {
            visit(addr);
            visit(expected);
            visit(replacement)
        }
        InstData::TryCall { args, dests, .. } => {
            let TryDestsData { normal, pad } = f.try_dests(dests);
            f.list(args).iter().for_each(|&v| visit(v));
            f.list(normal.args).iter().for_each(|&v| visit(v));
            f.list(pad.args).iter().for_each(|&v| visit(v));
        }
        InstData::TryCallIndirect {
            callee,
            args,
            dests,
            ..
        } => {
            let TryDestsData { normal, pad } = f.try_dests(dests);
            visit(callee);
            f.list(args).iter().for_each(|&v| visit(v));
            f.list(normal.args).iter().for_each(|&v| visit(v));
            f.list(pad.args).iter().for_each(|&v| visit(v));
        }
        InstData::Unary { arg, .. } | InstData::Convert { arg, .. } => visit(arg),
        InstData::Binary { args, .. }
        | InstData::Overflow { args, .. }
        | InstData::Icmp { args, .. }
        | InstData::Fcmp { args, .. } => args.iter().for_each(|&v| visit(v)),
        InstData::Select { cond, args } => {
            visit(cond);
            args.iter().for_each(|&v| visit(v));
        }
        InstData::Load { addr, .. } => visit(addr),
        InstData::Store { value, addr, .. } => {
            visit(value);
            visit(addr)
        }
        InstData::Call { args, .. } | InstData::Return { args } => {
            f.list(args).iter().for_each(|&v| visit(v))
        }
        InstData::CallIndirect { callee, args, .. } => {
            visit(callee);
            f.list(args).iter().for_each(|&v| visit(v));
        }
        InstData::Jump { dest } => f.list(dest.args).iter().for_each(|&v| visit(v)),
        InstData::Brif {
            cond,
            then_dest,
            else_dest,
        } => {
            visit(cond);
            f.list(then_dest.args).iter().for_each(|&v| visit(v));
            f.list(else_dest.args).iter().for_each(|&v| visit(v));
        }
        InstData::BrTable { index, table } => {
            visit(index);
            let t = f.jump_table(table);
            f.list(t.default.args).iter().for_each(|&v| visit(v));
            for c in &t.targets {
                f.list(c.args).iter().for_each(|&v| visit(v));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FunctionBuilder;

    #[test]
    fn a_try_call_whose_destinations_are_missing() {
        let mut func = Function::new("f", Signature::new(&[], &[]));
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        let ok = b.create_block();
        let pad = b.create_block();
        b.switch_to_block(entry);
        let callee = b.import_function(FuncId::new(0), Signature::new(&[], &[]));
        b.ins().try_call(callee, &[], ok, &[], pad, &[]);
        b.switch_to_block(ok);
        b.ins().return_(&[]);
        b.switch_to_block(pad);
        b.ins().return_(&[]);
        assert_eq!(verify(&func), Ok(()));
        func.try_dests.clear();
        let err = verify(&func).unwrap_err();
        assert!(err.contains("td0 does not exist"), "{err}");
    }

    #[test]
    fn an_out_of_range_value_fails_verification() {
        let mut func = Function::new("f", Signature::new(&[], &[Type::I64]));
        let mut b = FunctionBuilder::new(&mut func);
        let entry = b.create_block();
        b.switch_to_block(entry);
        b.ins().return_(&[Value::from_index(99)]);
        let err = verify(&func).unwrap_err();
        assert!(err.contains("v99 does not exist"), "{err}");
    }

    /// A secondary entry shares the primary entry's pinned parameter value, so
    /// its signature must give that parameter the exact same type, not merely
    /// any integer type.
    #[test]
    fn secondary_entry_pinned_param_type_must_match_function() {
        let mut func = Function::new("f", Signature::new(&[Type::I64], &[Type::I64]));
        let mut b = FunctionBuilder::new(&mut func);
        b.pin_param(0);
        let e0 = b.create_block();
        b.append_block_params_for_function_params(e0);
        let pinned = b.block_params(e0)[0];
        let e1 = b.create_entry_block(Signature::new(&[Type::I8], &[Type::I64]));
        b.switch_to_block(e0);
        b.ins().return_(&[pinned]);
        b.switch_to_block(e1);
        b.ins().return_(&[pinned]);
        b.finalize();
        assert_eq!(
            (Type::I64, Type::I8, verify(&func).is_err()),
            (Type::I64, Type::I8, true)
        );
    }
}
