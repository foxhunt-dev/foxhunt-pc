//! Clean-up of a finished module before it is written: the lowering emits
//! one instruction after another as the console code names them, and
//! nothing stands between it and the driver's compiler. Every pass here is
//! exact: the module computes the same values and has the same effects for
//! every input.
//!
//! - [`DEAD`]: instructions without an effect whose result nothing reads
//!   are left out (the lowering computes every dword of every register a
//!   console instruction writes; a guarded write reads the register's old
//!   value whether anything reads the new one or not).
//! - [`FOLD`]: integer arithmetic on constants is done here, and identities
//!   (`x + 0`, `x & -1`, a select between a value and itself, a cast there
//!   and back, a join of one value) give their operand. Float arithmetic is
//!   left alone: `x + 0.0` and `x * 1.0` are not `x` for every `x`.
//! - [`REUSE`]: an instruction without an effect whose operands are those
//!   of an earlier one that every path to it has run gives that one's
//!   result (a descriptor handle made again in each block, an index clamped
//!   again, a register read as a float again).
//! - [`FACTS`]: in the blocks only one side of a branch leads to, the
//!   branch's condition is that side's constant, and so is what the
//!   condition was made of (both terms of an `and` that held, the opposite
//!   comparison). The lowering branches on a lane's condition and then
//!   guards each instruction behind the branch with the same condition.
//! - [`LOADS`]: within a block, a read of the same place as an earlier read
//!   gives that one's result while no store, atomic, barrier or other call
//!   with an effect stands between them (another thread's unsynchronised
//!   store may fall between any two reads or before both: the title's code
//!   cannot tell which).
//! - [`FIXED`]: a read of a buffer the program cannot change gives the
//!   result of the same read in a block above it (one every path to it has
//!   run), as a value without an effect does: in a program that stores to
//!   no buffer, every buffer read; in any program, the reads of the host's
//!   own tables (the lists of view slots, the views' shifts and strides).
//!   The handles and bounds made from a slot so read are then one value
//!   for [`REUSE`]. A read whose first place is inside a branch or a loop
//!   stays there. Not by the view's kind alone: a program can hold a
//!   writable view of memory its read-only views lie in (one of the whole
//!   graphics heap, where its constants are).
//!
//! Which passes run is `emit::shader_opt()` (`FOXHUNT_SHADER_OPT`), part of
//! the translation and so of the shader cache's key.

use std::hash::{Hash, Hasher};

use super::{
    Attr, Bin, Cast, Const, Func, FxHashMap, FxHasher, Inst, MdDef, Module, Op, Term, Ty, TypeDef,
    V, for_each_operand, pred, successors,
};
use crate::emit::shader::{ROOT_CBV_SPACE, SHIFT_STRUCTURE, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES};

/// Dead-code elimination.
pub const DEAD: u32 = 1;
/// Constants folded, identities removed.
pub const FOLD: u32 = 2;
/// One instruction for one value.
pub const REUSE: u32 = 4;
/// What a branch taken says about its condition.
pub const FACTS: u32 = 8;
/// One read for one place within a block, while nothing is stored.
pub const LOADS: u32 = 16;
/// One read for one place of a buffer the program cannot change, over the
/// blocks above it.
pub const FIXED: u32 = 64;
/// Not a pass over the module: the lowering of a first-lane read in a
/// wave64 program run as two host waves skips the exchange that asks which
/// half has a lane where every lane is in EXEC (`lower.rs`,
/// `v_readfirstlane_b32`).
pub const FIRST: u32 = 32;
/// The passes over the module.
pub const MODULE: u32 = DEAD | FOLD | REUSE | FACTS | LOADS | FIXED;
/// Every pass.
pub const ALL: u32 = MODULE | FIRST;

/// What the instructions a module writes use, of the features a shader
/// declares by flag (the validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
}

const EMPTY_SLOT: u32 = u32::MAX;

/// Result of looking up (and inserting on miss) an instruction in [`InstSet`].
#[derive(Debug)]
enum Lookup {
    /// Identical earlier instruction already present in the set.
    Hit(V),
    /// Newly inserted with this hash (pass `(hash, inst_idx)` to [`InstSet::remove`]).
    Inserted(u64),
    /// Instruction kind is not value-numbered (Phi, Store, AtomicRmw, CmpXchg).
    Unkeyable,
}

/// Open-addressed hash set of instruction indices (`u32`) keyed by structural
/// value-numbering equality over `insts` and `types`, with backward-shift
/// deletion (zero tombstones, zero `Key`/`Vec<V>` heap allocations).
#[derive(Default)]
struct InstSet {
    slots: Vec<(u64, u32)>,
    len: usize,
}

#[inline]
fn inst_key_hash(insts: &[Inst], types: &[TypeDef], i: u32) -> Option<u64> {
    let inst = &insts[i as usize];
    let mut h = FxHasher::default();
    match &inst.op {
        Op::Bin(op, a, b) => {
            // Integer sums, products and bit operations whichever way round;
            // float ones as written (which NaN an operation of two NaNs gives
            // is the hardware's choice by operand).
            let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(types[inst.ty.0 as usize], TypeDef::Int(_));
            let (a, b) = if commutes && b < a { (*b, *a) } else { (*a, *b) };
            h.add(0);
            h.add(u64::from(*op as u8));
            a.hash(&mut h);
            b.hash(&mut h);
        }
        Op::Cast(op, v) => {
            h.add(1);
            h.add(u64::from(*op as u8));
            h.add(u64::from(inst.ty.0));
            v.hash(&mut h);
        }
        Op::Cmp(p, a, b) => {
            h.add(2);
            h.add(u64::from(*p));
            a.hash(&mut h);
            b.hash(&mut h);
        }
        Op::Select(c, t, f) => {
            h.add(3);
            c.hash(&mut h);
            t.hash(&mut h);
            f.hash(&mut h);
        }
        Op::Extract(a, n) => {
            h.add(4);
            a.hash(&mut h);
            h.add(u64::from(*n));
        }
        Op::Call(f, args) => {
            h.add(5);
            h.add(u64::from(*f));
            h.add(args.len() as u64);
            for a in args {
                a.hash(&mut h);
            }
        }
        Op::Gep(ty, p, idx) => {
            h.add(6);
            h.add(u64::from(ty.0));
            p.hash(&mut h);
            h.add(idx.len() as u64);
            for x in idx {
                x.hash(&mut h);
            }
        }
        Op::Load(p) => {
            h.add(7);
            p.hash(&mut h);
        }
        _ => return None,
    }
    Some(h.finish())
}

#[inline]
fn inst_key_eq(insts: &[Inst], types: &[TypeDef], a_idx: u32, b_idx: u32) -> bool {
    let ia = &insts[a_idx as usize];
    let ib = &insts[b_idx as usize];
    match (&ia.op, &ib.op) {
        (Op::Bin(op1, x1, y1), Op::Bin(op2, x2, y2)) => {
            if op1 != op2 {
                return false;
            }
            let c1 = matches!(op1, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(types[ia.ty.0 as usize], TypeDef::Int(_));
            let c2 = matches!(op2, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(types[ib.ty.0 as usize], TypeDef::Int(_));
            let (x1, y1) = if c1 && y1 < x1 { (*y1, *x1) } else { (*x1, *y1) };
            let (x2, y2) = if c2 && y2 < x2 { (*y2, *x2) } else { (*x2, *y2) };
            x1 == x2 && y1 == y2
        }
        (Op::Cast(op1, v1), Op::Cast(op2, v2)) => op1 == op2 && ia.ty == ib.ty && v1 == v2,
        (Op::Cmp(p1, x1, y1), Op::Cmp(p2, x2, y2)) => p1 == p2 && x1 == x2 && y1 == y2,
        (Op::Select(c1, t1, f1), Op::Select(c2, t2, f2)) => c1 == c2 && t1 == t2 && f1 == f2,
        (Op::Extract(x1, n1), Op::Extract(x2, n2)) => x1 == x2 && n1 == n2,
        (Op::Call(f1, args1), Op::Call(f2, args2)) => f1 == f2 && args1 == args2,
        (Op::Gep(ty1, p1, idx1), Op::Gep(ty2, p2, idx2)) => {
            ty1 == ty2 && p1 == p2 && idx1 == idx2
        }
        (Op::Load(p1), Op::Load(p2)) => p1 == p2,
        _ => false,
    }
}

impl InstSet {
    fn grow(&mut self) {
        let new_cap = (self.slots.len() * 2).max(16);
        let mask = new_cap - 1;
        let mut next = vec![(0u64, EMPTY_SLOT); new_cap];
        for &(h, cur) in &self.slots {
            if cur == EMPTY_SLOT {
                continue;
            }
            let mut idx = (h as usize) & mask;
            while next[idx].1 != EMPTY_SLOT {
                idx = (idx + 1) & mask;
            }
            next[idx] = (h, cur);
        }
        self.slots = next;
    }

    fn get_or_insert(&mut self, insts: &[Inst], types: &[TypeDef], i: u32) -> Lookup {
        let Some(hash) = inst_key_hash(insts, types, i) else {
            return Lookup::Unkeyable;
        };
        if !self.slots.is_empty() {
            let mask = self.slots.len() - 1;
            let mut idx = (hash as usize) & mask;
            loop {
                let (h, cur) = self.slots[idx];
                if cur == EMPTY_SLOT {
                    if (self.len + 1) * 10 < self.slots.len() * 7 {
                        self.slots[idx] = (hash, i);
                        self.len += 1;
                        return Lookup::Inserted(hash);
                    }
                    break;
                }
                if h == hash && inst_key_eq(insts, types, cur, i) {
                    return Lookup::Hit(V::Inst(cur));
                }
                idx = (idx + 1) & mask;
            }
        }
        self.grow();
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        while self.slots[idx].1 != EMPTY_SLOT {
            idx = (idx + 1) & mask;
        }
        self.slots[idx] = (hash, i);
        self.len += 1;
        Lookup::Inserted(hash)
    }

    fn remove(&mut self, hash: u64, i: u32) {
        if self.slots.is_empty() {
            return;
        }
        let mask = self.slots.len() - 1;
        let mut idx = (hash as usize) & mask;
        loop {
            let cur = self.slots[idx].1;
            debug_assert_ne!(cur, EMPTY_SLOT, "InstSet::remove of absent entry");
            if cur == EMPTY_SLOT {
                return;
            }
            if cur == i {
                break;
            }
            idx = (idx + 1) & mask;
        }
        let mut hole = idx;
        let mut next = (hole + 1) & mask;
        loop {
            let (h, cur) = self.slots[next];
            if cur == EMPTY_SLOT {
                break;
            }
            let ideal = (h as usize) & mask;
            let dist_hole = hole.wrapping_sub(ideal) & mask;
            let dist_next = next.wrapping_sub(ideal) & mask;
            if dist_hole < dist_next {
                self.slots[hole] = (h, cur);
                hole = next;
            }
            next = (next + 1) & mask;
        }
        self.slots[hole] = (0, EMPTY_SLOT);
        self.len -= 1;
    }

    #[inline]
    fn clear(&mut self) {
        if self.len > 0 {
            self.slots.fill((0, EMPTY_SLOT));
            self.len = 0;
        }
    }
}

/// Precomputed per-function flags for [`Module::merge`]'s [`FIXED`] pass so
/// instruction loops compare integer IDs instead of matching `dx.op.` strings.
struct FixedFuncs {
    buf_load: Vec<bool>,
    tex_read: Vec<bool>,
    annotate: Option<u32>,
    binding: Option<u32>,
}

/// Precomputed per-function IDs for [`Module::simplify`] so hot instruction
/// simplification compares integer IDs instead of `dx.op.` strings.
#[derive(Clone, Copy, Default)]
struct SimpFuncs {
    binary_i32: Option<u32>,
    unary_f32: Option<u32>,
    binary_f32: Option<u32>,
    tertiary_f32: Option<u32>,
}

/// Precomputed per-function category for [`Module::usage`].
#[derive(Clone, Copy)]
enum UsageCall {
    Other,
    Wave,
    Heap,
    Atomic64,
    TypedLoad,
}

/// The blocks reached from the entry, each after the blocks that dominate
/// it, and each block's children in the dominator tree.
struct Tree {
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
    /// Immediate dominator of each block (`usize::MAX` if unreachable).
    idom: Vec<usize>,
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// What holds in the block being walked: values that are a known bit there
/// (direct-indexed by instruction ID: `0 = unknown, 1 = false, 2 = true`), and
/// comparisons (by their operands) with a known outcome, backed by flat undo
/// stacks to avoid per-block heap allocations during the dominator-tree walk.
struct Facts {
    bits: Vec<u8>,
    bits_undo: Vec<u32>,
    compares: FxHashMap<(u8, V, V), bool>,
    compares_undo: Vec<(u8, V, V)>,
}

impl Facts {
    fn new(num_insts: usize) -> Self {
        Self {
            bits: vec![0; num_insts],
            bits_undo: Vec::new(),
            compares: FxHashMap::default(),
            compares_undo: Vec::new(),
        }
    }
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole
    /// run of the shader (arithmetic, handles, inputs, constant buffers,
    /// resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change
    /// (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction
    /// (wave and quad operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

pub(super) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") => Effect::Lanes,
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") => Effect::Lanes,
        _ => Effect::Writes,
    }
}

impl Module {
    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        if passes & (FOLD | REUSE | FACTS | LOADS | FIXED) != 0 {
            if passes & REUSE != 0 {
                self.hoist_entry_bindings();
            }
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), and a
            // branch that goes one way leaves blocks with one way in.
            for _ in 0..4 {
                let mut changed = self.merge(passes);
                if passes & FOLD != 0 {
                    if passes & DEAD != 0 {
                        self.drop_dead_insts();
                    }
                    changed |= self.elide_legacy_muls();
                    changed |= self.prune();
                }
                if !changed {
                    break;
                }
            }
            if passes & REUSE != 0 && self.hoist_loops(passes) {
                for _ in 0..3 {
                    let mut changed = self.merge(passes);
                    if passes & FOLD != 0 {
                        if passes & DEAD != 0 {
                            self.drop_dead_insts();
                        }
                        changed |= self.elide_legacy_muls();
                        changed |= self.prune();
                    }
                    if !changed {
                        break;
                    }
                }
            }
        }
        if passes & DEAD != 0 {
            self.drop_dead();
        }
        if passes & (FOLD | DEAD) == (FOLD | DEAD) {
            self.narrow_raw_loads();
        }
        if passes & (FOLD | LOADS | DEAD) == (FOLD | LOADS | DEAD) && self.coalesce_raw_loads() {
            self.drop_dead();
        }
    }

    /// Per function: what a call of it does.
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.funcs.iter().map(effect).collect()
    }

    /// The blocks reached from the entry.
    pub(super) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        Tree {
            order,
            children,
            preds,
            idom,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what
    /// follows from it for the values `v` was made of.
    fn learn(&self, v: V, holds: bool, facts: &mut Facts, depth: u32) {
        let V::Inst(i) = v else { return };
        if facts.bits[i as usize] != 0 {
            return;
        }
        facts.bits[i as usize] = if holds { 2 } else { 1 };
        facts.bits_undo.push(i);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or`
            // that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(a, true, facts, depth - 1);
                self.learn(b, true, facts, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(a, false, facts, depth - 1);
                self.learn(b, false, facts, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(x, holds != (k != 0), facts, depth - 1);
            }
            // Wave 10A: boolean `select(c, t, f)` with a constant branch implies both
            // the condition and the non-constant branch when the constant branch is ruled out.
            Op::Select(c, t, f) => {
                if !holds && self.int_k(f) == Some((1, 1)) {
                    self.learn(c, true, facts, depth - 1);
                    self.learn(t, false, facts, depth - 1);
                } else if holds && self.int_k(f) == Some((1, 0)) {
                    self.learn(c, true, facts, depth - 1);
                    self.learn(t, true, facts, depth - 1);
                } else if !holds && self.int_k(t) == Some((1, 1)) {
                    self.learn(c, false, facts, depth - 1);
                    self.learn(f, false, facts, depth - 1);
                } else if holds && self.int_k(t) == Some((1, 0)) {
                    self.learn(c, false, facts, depth - 1);
                    self.learn(f, true, facts, depth - 1);
                }
            }
            // The opposite comparison of the same operands.
            Op::Cmp(p, a, b) => {
                let key = (opposite(p), a, b);
                if let std::collections::hash_map::Entry::Vacant(e) = facts.compares.entry(key) {
                    e.insert(!holds);
                    facts.compares_undo.push(key);
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types[ty.0 as usize] {
            TypeDef::Int(bits) => Some(bits),
            _ => None,
        }
    }

    /// An integer constant's width and value (the bits of that width).
    pub(crate) fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = &self.consts[i as usize] else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as
    /// [`Module::i32`] and [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    fn simp_funcs(&self) -> SimpFuncs {
        let mut sf = SimpFuncs::default();
        for (idx, f) in self.funcs.iter().enumerate() {
            match f.name.as_str() {
                "dx.op.binary.i32" => sf.binary_i32 = Some(idx as u32),
                "dx.op.unary.f32" => sf.unary_f32 = Some(idx as u32),
                "dx.op.binary.f32" => sf.binary_f32 = Some(idx as u32),
                "dx.op.tertiary.f32" => sf.tertiary_f32 = Some(idx as u32),
                _ => {}
            }
        }
        sf
    }

    /// True if `v` is an `i32` dword loaded from the host's `SLOT_SHIFTS` (`t253`,
    /// `ROOT_CBV_SPACE`) table (through `Extract(_, 0)` and optional `Bitcast`).
    /// Every dword in `SLOT_SHIFTS` is `{0, 4, 8, 12}` for raw buffer views or
    /// `SHIFT_STRUCTURE` (`0x80`) for RTAS slots — strictly `<= SHIFT_STRUCTURE`.
    fn is_slot_shifts_load(&self, v: V) -> bool {
        let mut cur = v;
        if let V::Inst(bi) = cur
            && let Op::Cast(Cast::Bitcast, inner) = self.insts[bi as usize].op
        {
            cur = inner;
        }
        let V::Inst(ei) = cur else { return false };
        let Op::Extract(ld_v, 0) = self.insts[ei as usize].op else {
            return false;
        };
        let V::Inst(li) = ld_v else { return false };
        let Op::Call(lf, args) = &self.insts[li as usize].op else {
            return false;
        };
        if !self.funcs[*lf as usize].name.starts_with("dx.op.rawBufferLoad") {
            return false;
        }
        let Some(&V::Inst(ai)) = args.get(1) else {
            return false;
        };
        let Op::Call(af, aargs) = &self.insts[ai as usize].op else {
            return false;
        };
        if self.funcs[*af as usize].name != "dx.op.annotateHandle" {
            return false;
        }
        let Some(&V::Inst(ci)) = aargs.get(1) else {
            return false;
        };
        let Op::Call(cf, cargs) = &self.insts[ci as usize].op else {
            return false;
        };
        if self.funcs[*cf as usize].name != "dx.op.createHandleFromBinding" {
            return false;
        }
        let Some(&V::Const(bind)) = cargs.get(1) else {
            return false;
        };
        let Const::Aggregate(fields) = &self.consts[bind as usize].1 else {
            return false;
        };
        let field = |n: usize| match self.consts[*fields.get(n)? as usize].1 {
            Const::Int(x) => Some(x as u64 & 0xffff_ffff),
            _ => None,
        };
        field(0) == Some(u64::from(SLOT_SHIFTS))
            && field(2) == Some(u64::from(ROOT_CBV_SPACE))
            && field(3) == Some(0)
    }

    /// A conservative unsigned 32-bit upper bound on `v` (exact `u32::MAX`
    /// when unknown). Every bound here holds for every input bit pattern.
    fn max_u32(&self, bin_i32: Option<u32>, v: V, depth: u32) -> u32 {
        if let Some((_, k)) = self.int_k(v) {
            return k as u32;
        }
        if depth == 0 {
            return u32::MAX;
        }
        if self.is_slot_shifts_load(v) {
            return SHIFT_STRUCTURE;
        }
        let V::Inst(idx) = v else {
            return u32::MAX;
        };
        let inst = &self.insts[idx as usize];
        match &inst.op {
            Op::Bin(Bin::LShr, a, b) => {
                if let Some((_, k)) = self.int_k(*b)
                    && k < 32
                {
                    self.max_u32(bin_i32, *a, depth - 1) >> (k as u32)
                } else {
                    u32::MAX
                }
            }
            Op::Bin(Bin::Shl, a, b) => {
                if let Some((_, k)) = self.int_k(*b)
                    && k < 32
                {
                    let shift = k as u32;
                    let mx = self.max_u32(bin_i32, *a, depth - 1);
                    if mx <= (u32::MAX >> shift) {
                        mx << shift
                    } else {
                        u32::MAX << shift
                    }
                } else {
                    u32::MAX
                }
            }
            Op::Bin(Bin::Add, a, b) => {
                let ma = self.max_u32(bin_i32, *a, depth - 1);
                let mb = self.max_u32(bin_i32, *b, depth - 1);
                ma.checked_add(mb).unwrap_or(u32::MAX)
            }
            Op::Bin(Bin::Mul, a, b) => {
                let ma = self.max_u32(bin_i32, *a, depth - 1);
                let mb = self.max_u32(bin_i32, *b, depth - 1);
                ma.checked_mul(mb).unwrap_or(u32::MAX)
            }
            Op::Bin(Bin::UDiv, a, b) => {
                if let Some((32, k)) = self.int_k(*b)
                    && k != 0
                {
                    self.max_u32(bin_i32, *a, depth - 1) / (k as u32)
                } else {
                    u32::MAX
                }
            }
            Op::Bin(Bin::URem, _, b) => {
                if let Some((32, k)) = self.int_k(*b)
                    && k != 0
                {
                    (k as u32) - 1
                } else {
                    u32::MAX
                }
            }
            Op::Bin(Bin::And, a, b) => self
                .max_u32(bin_i32, *a, depth - 1)
                .min(self.max_u32(bin_i32, *b, depth - 1)),
            Op::Bin(Bin::Or, a, b) => {
                let m = self
                    .max_u32(bin_i32, *a, depth - 1)
                    .max(self.max_u32(bin_i32, *b, depth - 1));
                if m == 0 {
                    0
                } else {
                    u32::MAX >> m.leading_zeros()
                }
            }
            Op::Select(_, a, b) => self
                .max_u32(bin_i32, *a, depth - 1)
                .max(self.max_u32(bin_i32, *b, depth - 1)),
            Op::Cast(Cast::ZExt, a) => match self.int_bits(self.type_of(*a)) {
                Some(bits) if bits < 32 => (1u32 << bits) - 1,
                _ => u32::MAX,
            },
            Op::Call(f, args)
                if Some(*f) == bin_i32
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 40)) =>
            {
                self.max_u32(bin_i32, args[1], depth - 1)
                    .min(self.max_u32(bin_i32, args[2], depth - 1))
            }
            Op::Call(f, _) if self.funcs[*f as usize].name == "dx.op.legacyF32ToF16" => 0xFFFF,
            _ => u32::MAX,
        }
    }

    fn f32_k(&self, v: V) -> Option<f32> {
        let V::Const(c) = v else { return None };
        match self.consts[c as usize].1 {
            Const::Float(bits) => Some(f32::from_bits(bits)),
            _ => None,
        }
    }

    fn is_pos_zero_f32(&self, v: V) -> bool {
        let V::Const(c) = v else { return false };
        matches!(self.consts[c as usize].1, Const::Float(0))
    }

    /// True if `v` (f32) is provably strictly `> +0.0` (never `±0.0`, never `NaN`, never negative).
    fn is_pos_f32(&self, sf: &SimpFuncs, v: V, depth: u32) -> bool {
        if let Some(x) = self.f32_k(v) {
            return x > 0.0;
        }
        if depth == 0 {
            return false;
        }
        let V::Inst(idx) = v else { return false };
        match &self.insts[idx as usize].op {
            Op::Call(f, args)
                if Some(*f) == sf.binary_f32
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 35)) =>
            {
                // DXIL FMax(a, b): if either operand is provably > +0.0 (even if the other is NaN/neg/zero),
                // D3D12 FMax returns the non-NaN greater value -> always > +0.0.
                self.is_pos_f32(sf, args[1], depth - 1) || self.is_pos_f32(sf, args[2], depth - 1)
            }
            Op::Call(f, args)
                if Some(*f) == sf.binary_f32
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 36)) =>
            {
                self.is_pos_f32(sf, args[1], depth - 1) && self.is_pos_f32(sf, args[2], depth - 1)
            }
            Op::Bin(Bin::Add, a, b)
                if matches!(self.types[self.insts[idx as usize].ty.0 as usize], TypeDef::Float) =>
            {
                (self.is_pos_f32(sf, *a, depth - 1) && self.is_nonneg_f32(sf, *b, depth - 1))
                    || (self.is_pos_f32(sf, *b, depth - 1)
                        && self.is_nonneg_f32(sf, *a, depth - 1))
            }
            Op::Call(f, args)
                if Some(*f) == sf.tertiary_f32
                    && args.len() == 4
                    && self.int_k(args[0]) == Some((32, 46)) =>
            {
                // `FMad(a, b, c)`: strictly > 0 when `(a, b)` are non-negative finite & `c > 0`,
                // OR when `a` is finite const `< 0`, `b` is Saturate (in `[0, 1]`), and `c > -a`
                // (e.g., smoothstep `-2.0 * sat + 3.0` in `[1.0, 3.0]`).
                let (a, b, c) = (args[1], args[2], args[3]);
                let nonneg_prod_plus_pos = self.is_pos_f32(sf, c, depth - 1)
                    && self.is_finite_f32(sf, a, depth - 1)
                    && self.is_finite_f32(sf, b, depth - 1)
                    && self.is_nonneg_f32(sf, a, depth - 1)
                    && self.is_nonneg_f32(sf, b, depth - 1);
                let sat_linear_pos = if let Some(kc) = self.f32_k(c)
                    && kc.is_finite()
                {
                    let check = |k_val: V, sat_val: V| -> bool {
                        if let Some(k) = self.f32_k(k_val)
                            && k.is_finite()
                            && self.is_unit_f32(sf, sat_val)
                        {
                            kc > 0.0 && (kc + k) > 0.0
                        } else {
                            false
                        }
                    };
                    check(a, b) || check(b, a)
                } else {
                    false
                };
                nonneg_prod_plus_pos || sat_linear_pos
            }
            Op::Select(_, a, b) => {
                self.is_pos_f32(sf, *a, depth - 1) && self.is_pos_f32(sf, *b, depth - 1)
            }
            _ => false,
        }
    }

    /// True if `v` is a `dx.op.unary.f32(Saturate, _)` (guaranteed finite in `[+0.0, 1.0]`).
    fn is_unit_f32(&self, sf: &SimpFuncs, v: V) -> bool {
        let V::Inst(idx) = v else { return false };
        matches!(
            &self.insts[idx as usize].op,
            Op::Call(f, args)
                if Some(*f) == sf.unary_f32
                    && args.len() == 2
                    && self.int_k(args[0]) == Some((32, 7))
        )
    }

    /// Conservative check that `v` is finite and small (`|v| <= 1e6`), so one
    /// add/sub/mul/mad of two bounded values cannot overflow `f32::MAX` (`3.4e38`).
    fn is_bounded_f32(&self, sf: &SimpFuncs, v: V, depth: u32) -> bool {
        if let Some(x) = self.f32_k(v) {
            return x.is_finite() && x.abs() <= 1e6;
        }
        if self.is_unit_f32(sf, v) {
            return true;
        }
        if depth == 0 {
            return false;
        }
        let V::Inst(idx) = v else { return false };
        match &self.insts[idx as usize].op {
            Op::Call(f, args)
                if Some(*f) == sf.unary_f32
                    && args.len() == 2
                    && matches!(self.int_k(args[0]), Some((32, 6))) =>
            {
                self.is_bounded_f32(sf, args[1], depth - 1)
            }
            Op::Call(f, args)
                if Some(*f) == sf.unary_f32
                    && args.len() == 2
                    && matches!(self.int_k(args[0]), Some((32, 12 | 13 | 22))) =>
            {
                // Cos (12), Sin (13) in [-1, 1] and Frc (22) in [0, 1) when input is finite.
                self.is_finite_f32(sf, args[1], depth - 1)
            }
            Op::Call(f, args)
                if Some(*f) == sf.binary_f32
                    && args.len() == 3
                    && matches!(self.int_k(args[0]), Some((32, 35 | 36))) =>
            {
                self.is_bounded_f32(sf, args[1], depth - 1)
                    && self.is_bounded_f32(sf, args[2], depth - 1)
            }
            Op::Select(_, a, b) => {
                self.is_bounded_f32(sf, *a, depth - 1) && self.is_bounded_f32(sf, *b, depth - 1)
            }
            _ => false,
        }
    }

    /// True if `v` (f32) is provably strictly `< -0.0` (never `±0.0`, never `NaN`, never positive).
    fn is_neg_f32(&self, sf: &SimpFuncs, v: V, depth: u32) -> bool {
        if let Some(x) = self.f32_k(v) {
            return x < 0.0;
        }
        if depth == 0 {
            return false;
        }
        let V::Inst(idx) = v else { return false };
        match &self.insts[idx as usize].op {
            Op::Call(f, args)
                if Some(*f) == sf.binary_f32
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 36)) =>
            {
                self.is_neg_f32(sf, args[1], depth - 1) || self.is_neg_f32(sf, args[2], depth - 1)
            }
            Op::Call(f, args)
                if Some(*f) == sf.binary_f32
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 35)) =>
            {
                self.is_neg_f32(sf, args[1], depth - 1) && self.is_neg_f32(sf, args[2], depth - 1)
            }
            Op::Select(_, a, b) => {
                self.is_neg_f32(sf, *a, depth - 1) && self.is_neg_f32(sf, *b, depth - 1)
            }
            _ => false,
        }
    }

    /// True if `v` (i32) provably has `(v & 0x7FFF_FFFF) != 0` (at least one non-sign bit is 1).
    fn known_nonzero_mag_u32(&self, sf: &SimpFuncs, v: V, depth: u32) -> bool {
        if let Some((_, k)) = self.int_k(v) {
            return (k & 0x7FFF_FFFF) != 0;
        }
        if depth == 0 {
            return false;
        }
        let V::Inst(idx) = v else { return false };
        match &self.insts[idx as usize].op {
            Op::Bin(Bin::Or, a, b) => {
                self.known_nonzero_mag_u32(sf, *a, depth - 1)
                    || self.known_nonzero_mag_u32(sf, *b, depth - 1)
            }
            Op::Cast(Cast::Bitcast, x)
                if matches!(self.types[self.type_of(*x).0 as usize], TypeDef::Float) =>
            {
                self.is_pos_f32(sf, *x, depth - 1) || self.is_neg_f32(sf, *x, depth - 1)
            }
            Op::Select(_, a, b) => {
                self.known_nonzero_mag_u32(sf, *a, depth - 1)
                    && self.known_nonzero_mag_u32(sf, *b, depth - 1)
            }
            _ => false,
        }
    }

    /// True if `v` (i32) is provably `!= 0` for every input bit pattern.
    /// Eliminates redundant `((a | b) & 0x7FFFFFFF) == 0` signed-zero checks emitted around
    /// GFX10 `v_max_f32`/`v_min_f32` whenever either operand is provably non-zero.
    fn known_nonzero_u32(&self, sf: &SimpFuncs, v: V, depth: u32) -> bool {
        if let Some((_, k)) = self.int_k(v) {
            return (k & 0xFFFF_FFFF) != 0;
        }
        if depth == 0 {
            return false;
        }
        let V::Inst(idx) = v else { return false };
        match &self.insts[idx as usize].op {
            Op::Bin(Bin::Or, a, b) => {
                self.known_nonzero_u32(sf, *a, depth - 1)
                    || self.known_nonzero_u32(sf, *b, depth - 1)
            }
            Op::Bin(Bin::And, a, b) => {
                if self
                    .int_k(*b)
                    .is_some_and(|(_, m)| (m & 0x7FFF_FFFF) == 0x7FFF_FFFF)
                {
                    return self.known_nonzero_mag_u32(sf, *a, depth - 1);
                }
                if self
                    .int_k(*a)
                    .is_some_and(|(_, m)| (m & 0x7FFF_FFFF) == 0x7FFF_FFFF)
                {
                    return self.known_nonzero_mag_u32(sf, *b, depth - 1);
                }
                false
            }
            Op::Cast(Cast::Bitcast, x)
                if matches!(self.types[self.type_of(*x).0 as usize], TypeDef::Float) =>
            {
                self.is_pos_f32(sf, *x, depth - 1) || self.is_neg_f32(sf, *x, depth - 1)
            }
            Op::Select(_, a, b) => {
                self.known_nonzero_u32(sf, *a, depth - 1)
                    && self.known_nonzero_u32(sf, *b, depth - 1)
            }
            _ => false,
        }
    }

    fn is_finite_f32(&self, sf: &SimpFuncs, v: V, depth: u32) -> bool {
        if let Some(x) = self.f32_k(v) {
            return x.is_finite();
        }
        if depth == 0 {
            return false;
        }
        let V::Inst(idx) = v else { return false };
        match &self.insts[idx as usize].op {
            Op::Cast(Cast::UiToFp | Cast::SiToFp, _) => true,
            Op::Call(f, args)
                if Some(*f) == sf.unary_f32
                    && args.len() == 2
                    && self.int_k(args[0]) == Some((32, 7)) =>
            {
                // DXIL Saturate (7) is always finite in [0, 1] even on NaN/Inf.
                true
            }
            Op::Call(f, args)
                if Some(*f) == sf.unary_f32
                    && args.len() == 2
                    && matches!(self.int_k(args[0]), Some((32, 6 | 12 | 13 | 22 | 26 | 27 | 28 | 29))) =>
            {
                // FAbs (6), Cos (12), Sin (13), Frc (22), and Round_* (26..=29) of a finite value are finite.
                self.is_finite_f32(sf, args[1], depth - 1)
            }
            Op::Call(f, args)
                if Some(*f) == sf.unary_f32
                    && args.len() == 2
                    && self.int_k(args[0]) == Some((32, 24)) =>
            {
                // Sqrt (24) of a finite non-negative value is finite.
                self.is_finite_f32(sf, args[1], depth - 1)
                    && self.is_nonneg_f32(sf, args[1], depth - 1)
            }
            Op::Call(f, args)
                if Some(*f) == sf.binary_f32
                    && args.len() == 3
                    && matches!(self.int_k(args[0]), Some((32, 35 | 36))) =>
            {
                self.is_finite_f32(sf, args[1], depth - 1)
                    && self.is_finite_f32(sf, args[2], depth - 1)
            }
            Op::Bin(Bin::Add | Bin::Sub | Bin::Mul, a, b)
                if matches!(self.types[self.insts[idx as usize].ty.0 as usize], TypeDef::Float) =>
            {
                self.is_bounded_f32(sf, *a, depth - 1) && self.is_bounded_f32(sf, *b, depth - 1)
            }
            Op::Call(f, args)
                if Some(*f) == sf.tertiary_f32
                    && args.len() == 4
                    && self.int_k(args[0]) == Some((32, 46)) =>
            {
                self.is_bounded_f32(sf, args[1], depth - 1)
                    && self.is_bounded_f32(sf, args[2], depth - 1)
                    && self.is_bounded_f32(sf, args[3], depth - 1)
            }
            Op::Select(_, a, b) => {
                self.is_finite_f32(sf, *a, depth - 1) && self.is_finite_f32(sf, *b, depth - 1)
            }
            _ => false,
        }
    }

    /// True when `v` can never evaluate to `-0.0` (its zero values are strictly `+0.0`).
    fn is_nonneg_f32(&self, sf: &SimpFuncs, v: V, depth: u32) -> bool {
        if let Some(x) = self.f32_k(v) {
            return x.is_sign_positive() && !x.is_nan();
        }
        if depth == 0 {
            return false;
        }
        let V::Inst(idx) = v else { return false };
        let inst = &self.insts[idx as usize];
        match &inst.op {
            Op::Bin(Bin::Mul, a, b)
                if *a == *b && matches!(self.types[inst.ty.0 as usize], TypeDef::Float) =>
            {
                // `x * x` is never `-0.0` (even `(-0.0)*(-0.0) == +0.0`).
                true
            }
            Op::Cast(Cast::UiToFp, _) => true,
            Op::Call(f, args) if Some(*f) == sf.unary_f32 && args.len() == 2 => {
                // FAbs (6), Saturate (7), Exp (21) never produce -0.0;
                // Frc (22) of finite is in [+0.0, 1.0);
                // Sqrt (24) and Round_* (26..=29) preserve non-negativity.
                match self.int_k(args[0]) {
                    Some((32, 6 | 7 | 21)) => true,
                    Some((32, 22)) => self.is_finite_f32(sf, args[1], depth - 1),
                    Some((32, 24 | 26 | 27 | 28 | 29)) => {
                        self.is_nonneg_f32(sf, args[1], depth - 1)
                    }
                    _ => false,
                }
            }
            Op::Call(f, args)
                if Some(*f) == sf.binary_f32
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 35)) =>
            {
                // FMax(a, b): if either operand is provably non-negative (and not NaN),
                // D3D12 FMax never returns negative or -0.0.
                self.is_nonneg_f32(sf, args[1], depth - 1)
                    || self.is_nonneg_f32(sf, args[2], depth - 1)
            }
            Op::Call(f, args)
                if Some(*f) == sf.binary_f32
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 36)) =>
            {
                self.is_nonneg_f32(sf, args[1], depth - 1)
                    && self.is_nonneg_f32(sf, args[2], depth - 1)
            }
            Op::Bin(Bin::Add, a, b)
                if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) =>
            {
                self.is_nonneg_f32(sf, *a, depth - 1) && self.is_nonneg_f32(sf, *b, depth - 1)
            }
            Op::Bin(Bin::Mul, a, b)
                if matches!(self.types[inst.ty.0 as usize], TypeDef::Float) =>
            {
                self.is_nonneg_f32(sf, *a, depth - 1)
                    && self.is_nonneg_f32(sf, *b, depth - 1)
                    && self.is_finite_f32(sf, *a, depth - 1)
                    && self.is_finite_f32(sf, *b, depth - 1)
            }
            Op::Call(f, args)
                if Some(*f) == sf.tertiary_f32
                    && args.len() == 4
                    && self.int_k(args[0]) == Some((32, 46)) =>
            {
                self.is_pos_f32(sf, v, depth - 1)
                    || (self.is_nonneg_f32(sf, args[1], depth - 1)
                        && self.is_nonneg_f32(sf, args[2], depth - 1)
                        && self.is_nonneg_f32(sf, args[3], depth - 1)
                        && self.is_finite_f32(sf, args[1], depth - 1)
                        && self.is_finite_f32(sf, args[2], depth - 1))
            }
            Op::Select(_, a, b) => {
                self.is_nonneg_f32(sf, *a, depth - 1) && self.is_nonneg_f32(sf, *b, depth - 1)
            }
            _ => false,
        }
    }

    /// Matches `fcmp oeq float x, 0.0` (in either operand order) and returns `x`.
    fn match_oeq_zero(&self, v: V) -> Option<V> {
        let V::Inst(idx) = v else { return None };
        let Op::Cmp(pred::OEQ, a, b) = self.insts[idx as usize].op else {
            return None;
        };
        if self.f32_k(b) == Some(0.0) {
            Some(a)
        } else if self.f32_k(a) == Some(0.0) {
            Some(b)
        } else {
            None
        }
    }

    /// The value instruction `i` is known to have without it, if any: a
    /// constant or an earlier value. May instead give `i` simpler operands
    /// (`changed` says so).
    fn simplify(&mut self, i: u32, sf: &SimpFuncs, changed: &mut bool) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                // Wave 8C: `FMad` fusion on f32 (`FAdd(FMul(x, y), z)` -> `dx.op.tertiary.f32(46, x, y, z)`).
                if matches!(self.types[ty.0 as usize], TypeDef::Float) {
                    if let Some(tf) = sf.tertiary_f32 {
                        let fmul_of = |m: &Module, v: V| -> Option<(V, V)> {
                            let V::Inst(mi) = v else { return None };
                            if matches!(m.types[m.insts[mi as usize].ty.0 as usize], TypeDef::Float)
                                && let Op::Bin(Bin::Mul, x, y) = m.insts[mi as usize].op
                            {
                                Some((x, y))
                            } else {
                                None
                            }
                        };
                        match op {
                            Bin::Add => {
                                if let Some((x, y)) = fmul_of(self, a) {
                                    let op_fmad = self.i32(46);
                                    self.insts[i as usize].op = Op::Call(tf, vec![op_fmad, x, y, b]);
                                    *changed = true;
                                    return None;
                                }
                                if let Some((x, y)) = fmul_of(self, b) {
                                    let op_fmad = self.i32(46);
                                    self.insts[i as usize].op = Op::Call(tf, vec![op_fmad, x, y, a]);
                                    *changed = true;
                                    return None;
                                }
                            }
                            Bin::Sub => {
                                if let Some((x, y)) = fmul_of(self, a)
                                    && let Some(kb) = self.f32_k(b)
                                    && !kb.is_nan()
                                {
                                    let op_fmad = self.i32(46);
                                    let neg_b = self.f32((-kb).to_bits());
                                    self.insts[i as usize].op =
                                        Op::Call(tf, vec![op_fmad, x, y, neg_b]);
                                    *changed = true;
                                    return None;
                                }
                            }
                            _ => {}
                        }
                    }
                    return None;
                }
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero
                    // have no defined result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                if let Some(res) = match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => Some(a),
                    (Bin::Mul, Some(1), _) => Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => Some(a),
                    (Bin::And, _, Some(m)) if m == all => Some(a),
                    (Bin::And, Some(m), _) if m == all => Some(b),
                    (Bin::Or, _, Some(m)) if m == all => Some(b),
                    (Bin::Or, Some(m), _) if m == all => Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => Some(a),
                    (Bin::Sub | Bin::Xor, _, _) if a == b => Some(self.k(ty, bits, 0)),
                    _ => None,
                } {
                    return Some(res);
                }

                // Wave 6A: bit-exact integer/bitwise algebraic simplifications & constant reassociation.
                // 1) Redundant low-bit mask when unsigned upper bound already fits in `(2^k - 1)`:
                if op == Bin::And && bits == 32 {
                    if let Some(m) = kb
                        && m < all
                        && (m + 1).is_power_of_two()
                        && self.max_u32(sf.binary_i32, a, 6) <= m as u32
                    {
                        return Some(a);
                    }
                    if let Some(m) = ka
                        && m < all
                        && (m + 1).is_power_of_two()
                        && self.max_u32(sf.binary_i32, b, 6) <= m as u32
                    {
                        return Some(b);
                    }
                }
                // 2) Double XOR cancellation: `(x ^ y) ^ y == x` (kills double sign-bit flips).
                if op == Bin::Xor {
                    if let V::Inst(ia) = a
                        && let Op::Bin(Bin::Xor, x, y) = self.insts[ia as usize].op
                    {
                        if y == b {
                            return Some(x);
                        }
                        if x == b {
                            return Some(y);
                        }
                    }
                    if let V::Inst(ib) = b
                        && let Op::Bin(Bin::Xor, x, y) = self.insts[ib as usize].op
                    {
                        if y == a {
                            return Some(x);
                        }
                        if x == a {
                            return Some(y);
                        }
                    }
                }
                // 3) Associative constant folding: `op(op(x, k1), k2) -> op(x, k1 op k2)`
                //    for Add, And, Or, Xor (in either operand order).
                if matches!(op, Bin::Add | Bin::And | Bin::Or | Bin::Xor) {
                    let (inner_v, k_outer) = match (ka, kb) {
                        (None, Some(k2)) => (Some(a), k2),
                        (Some(k1), None) => (Some(b), k1),
                        _ => (None, 0),
                    };
                    if let Some(V::Inst(ii)) = inner_v
                        && let Op::Bin(op2, x, y) = self.insts[ii as usize].op
                        && op2 == op
                    {
                        let inner_pair = if let Some((_, k1)) = self.int_k(y) {
                            Some((x, k1))
                        } else if let Some((_, k1)) = self.int_k(x) {
                            Some((y, k1))
                        } else {
                            None
                        };
                        if let Some((base, k1)) = inner_pair {
                            let combined = match op {
                                Bin::Add => k1.wrapping_add(k_outer) & all,
                                Bin::And => (k1 & k_outer) & all,
                                Bin::Or => (k1 | k_outer) & all,
                                Bin::Xor => (k1 ^ k_outer) & all,
                                _ => unreachable!(),
                            };
                            match op {
                                Bin::Add | Bin::Or | Bin::Xor if combined == 0 => {
                                    return Some(base);
                                }
                                Bin::And if combined == 0 => {
                                    return Some(self.k(ty, bits, 0));
                                }
                                Bin::And if combined == all => {
                                    return Some(base);
                                }
                                Bin::Or if combined == all => {
                                    return Some(self.k(ty, bits, all));
                                }
                                _ => {
                                    let ck = self.k(ty, bits, combined);
                                    self.insts[i as usize].op = Op::Bin(op, base, ck);
                                    *changed = true;
                                    return None;
                                }
                            }
                        }
                    }
                }
                // 4) Nested shifts: `(x << k1) << k2 -> x << (k1 + k2)` and `(x >> k1) >> k2 -> x >> (k1 + k2)`.
                if matches!(op, Bin::Shl | Bin::LShr)
                    && let Some(k2) = kb
                    && let V::Inst(ia) = a
                    && let Op::Bin(op2, x, y) = self.insts[ia as usize].op
                    && op2 == op
                    && let Some((_, k1)) = self.int_k(y)
                    && k1.saturating_add(k2) < u64::from(bits)
                {
                    let ck = self.k(ty, bits, k1 + k2);
                    self.insts[i as usize].op = Op::Bin(op, x, ck);
                    *changed = true;
                    return None;
                }
                // Wave 10A: byte/short zero-extract `lshr(shl(x, k), k) -> and(x, all >> k)`
                // (replaces 2 shifts with 1 mask on packed byte/short unpacks).
                if op == Bin::LShr
                    && let Some(k) = kb
                    && k > 0
                    && k < u64::from(bits)
                    && let V::Inst(ia) = a
                    && let Op::Bin(Bin::Shl, x, y) = self.insts[ia as usize].op
                    && self.int_k(y) == Some((bits, k))
                {
                    let ck = self.k(ty, bits, all >> k);
                    self.insts[i as usize].op = Op::Bin(Bin::And, x, ck);
                    *changed = true;
                    return None;
                }
                None
            }
            Op::Cmp(p, a, b) if p <= pred::TRUE => {
                // Two float constants compare one way (`v_mul_legacy` asks
                // whether its constant factor is zero).
                if let (V::Const(x), V::Const(y)) = (a, b)
                    && let (Const::Float(x), Const::Float(y)) =
                        (&self.consts[x as usize].1, &self.consts[y as usize].1)
                {
                    let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                    let unordered = x.is_nan() || y.is_nan();
                    // Bits 0-2 of a predicate: equal, greater, less; bit 3:
                    // or unordered.
                    let holds = if unordered {
                        p & 8 != 0
                    } else {
                        (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                    };
                    return Some(self.bool(holds));
                }
                // Wave 8C: provably strictly non-zero finite/non-NaN f32 compared against ±0.0
                // (kills dead `v_mul_legacy_f32` zero-checks on smoothstep/clamped/positive terms).
                if matches!(p, pred::OEQ | pred::ONE | pred::UNE) {
                    let other = if self.f32_k(b) == Some(0.0) {
                        Some(a)
                    } else if self.f32_k(a) == Some(0.0) {
                        Some(b)
                    } else {
                        None
                    };
                    if let Some(v) = other
                        && (self.is_pos_f32(sf, v, 4) || self.is_neg_f32(sf, v, 4))
                    {
                        return Some(self.bool(p != pred::OEQ));
                    }
                }
                None
            }
            Op::Cmp(p, a, b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                if a == b {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // A bit widened and tested again is the bit.
                if p == pred::NE
                    && self.int_k(b).is_some_and(|k| k.1 == 0)
                    && let V::Inst(z) = a
                    && let Op::Cast(Cast::ZExt, x) = self.insts[z as usize].op
                    && self.type_of(x) == ty
                {
                    return Some(x);
                }
                // Wave 11A: unsigned 32-bit wrap & range folding via `max_u32`.
                // Kills `icmp ult (add off, shift), shift` from `lower.rs::shifted()` whenever
                // `max_u32(off) + max_u32(shift) <= u32::MAX` (plus constant-bounded `ult`/`ugt`).
                if self.int_bits(self.type_of(a)) == Some(32)
                    && matches!(p, pred::IULT | pred::IULE | pred::IUGT | pred::IUGE)
                {
                    if p == pred::IULT
                        && let V::Inst(ai) = a
                        && let Op::Bin(Bin::Add, x, y) = self.insts[ai as usize].op
                        && (x == b || y == b)
                    {
                        let mx = u64::from(self.max_u32(sf.binary_i32, x, 6));
                        let my = u64::from(self.max_u32(sf.binary_i32, y, 6));
                        if mx + my <= u64::from(u32::MAX) {
                            return Some(self.bool(false));
                        }
                    }
                    if p == pred::IUGT
                        && let V::Inst(bi) = b
                        && let Op::Bin(Bin::Add, x, y) = self.insts[bi as usize].op
                        && (x == a || y == a)
                    {
                        let mx = u64::from(self.max_u32(sf.binary_i32, x, 6));
                        let my = u64::from(self.max_u32(sf.binary_i32, y, 6));
                        if mx + my <= u64::from(u32::MAX) {
                            return Some(self.bool(false));
                        }
                    }
                    if let Some((32, k)) = self.int_k(b) {
                        let ma = self.max_u32(sf.binary_i32, a, 6);
                        let ku = k as u32;
                        match p {
                            pred::IULT if ma < ku => return Some(self.bool(true)),
                            pred::IULE if ma <= ku => return Some(self.bool(true)),
                            pred::IUGT if ma <= ku => return Some(self.bool(false)),
                            pred::IUGE if ma < ku => return Some(self.bool(false)),
                            _ => {}
                        }
                    } else if let Some((32, k)) = self.int_k(a) {
                        let mb = self.max_u32(sf.binary_i32, b, 6);
                        let ku = k as u32;
                        match p {
                            pred::IUGT if mb < ku => return Some(self.bool(true)),
                            pred::IUGE if mb <= ku => return Some(self.bool(true)),
                            pred::IULT if mb <= ku => return Some(self.bool(false)),
                            pred::IULE if mb < ku => return Some(self.bool(false)),
                            _ => {}
                        }
                    }
                }
                // Provably non-zero i32 compared against 0 (kills dead signed-zero FMax/FMin guards).
                if p == pred::EQ || p == pred::NE {
                    if self.int_k(b) == Some((32, 0)) && self.known_nonzero_u32(sf, a, 6) {
                        return Some(self.bool(p == pred::NE));
                    }
                    if self.int_k(a) == Some((32, 0)) && self.known_nonzero_u32(sf, b, 6) {
                        return Some(self.bool(p == pred::NE));
                    }
                    // Wave 8B: sign-bit test `icmp ne/eq (lshr i32 x, 31), 0/1` -> `icmp slt/sge x, 0`
                    // (eliminates `lshr 31` on every bindless descriptor lookup).
                    let lshr_cmp = if let (V::Inst(li), Some((32, k))) = (a, self.int_k(b)) {
                        Some((li, k))
                    } else if let (Some((32, k)), V::Inst(li)) = (self.int_k(a), b) {
                        Some((li, k))
                    } else {
                        None
                    };
                    if let Some((li, k)) = lshr_cmp
                        && (k == 0 || k == 1)
                        && let Op::Bin(Bin::LShr, x, sh) = self.insts[li as usize].op
                        && self.int_k(sh) == Some((32, 31))
                    {
                        let is_neg_test = (p == pred::NE && k == 0) || (p == pred::EQ && k == 1);
                        let new_pred = if is_neg_test { pred::SLT } else { pred::SGE };
                        let z = self.i32(0);
                        self.insts[i as usize].op = Op::Cmp(new_pred, x, z);
                        *changed = true;
                        return None;
                    }
                    // Wave 7B: `icmp eq/ne (select c, k1, k2), k` -> `c` when k1/k2 distinguish `k`
                    // (collapses RDNA2 `s_cselect_b32` + `s_cmp_lg_u32` back to the boolean predicate).
                    let sel_cmp = if let (V::Inst(si), Some((_, k))) = (a, self.int_k(b)) {
                        Some((si, k))
                    } else if let (Some((_, k)), V::Inst(si)) = (self.int_k(a), b) {
                        Some((si, k))
                    } else {
                        None
                    };
                    if let Some((si, k)) = sel_cmp
                        && let Op::Select(c, t, f) = self.insts[si as usize].op
                        && let (Some((_, kt)), Some((_, kf))) = (self.int_k(t), self.int_k(f))
                    {
                        if p == pred::EQ && kt == k && kf != k {
                            return Some(c);
                        }
                        if p == pred::NE && kt != k && kf == k {
                            return Some(c);
                        }
                    }
                }
                None
            }
            Op::Select(mut c, mut t, mut f) => {
                if let Some((_, cv)) = self.int_k(c) {
                    return Some(if cv != 0 { t } else { f });
                }
                let mut inner = false;
                // Wave 7B: `select(xor(cond, true), t, f)` -> `select(cond, f, t)`,
                // killing inverted-predicate `xor`s from RDNA2 `v_cndmask` and exposing
                // inner-select merging on `cond`.
                if let V::Inst(ci) = c
                    && let Op::Bin(Bin::Xor, x, y) = self.insts[ci as usize].op
                {
                    if self.int_k(y) == Some((1, 1)) {
                        c = x;
                        std::mem::swap(&mut t, &mut f);
                        inner = true;
                    } else if self.int_k(x) == Some((1, 1)) {
                        c = y;
                        std::mem::swap(&mut t, &mut f);
                        inner = true;
                    }
                }
                // `select(x == y, x, y) == y` and `select(x != y, y, x) == x`.
                if let V::Inst(ci) = c {
                    match self.insts[ci as usize].op {
                        Op::Cmp(pred::EQ, x, y) if (t == x && f == y) || (t == y && f == x) => {
                            return Some(f);
                        }
                        Op::Cmp(pred::NE, x, y) if (t == x && f == y) || (t == y && f == x) => {
                            return Some(t);
                        }
                        _ => {}
                    }
                }
                // Under the same (or implied) condition an inner select is one of its
                // operands (two guarded writes of one register in a row).
                loop {
                    let V::Inst(x) = t else { break };
                    let Op::Select(c2, t2, _) = self.insts[x as usize].op else {
                        break;
                    };
                    let implied_true = c2 == c
                        || matches!(
                            c2,
                            V::Inst(oi)
                                if matches!(self.insts[oi as usize].op, Op::Bin(Bin::Or, p, q) if p == c || q == c)
                        );
                    if implied_true {
                        (t, inner) = (t2, true);
                    } else {
                        break;
                    }
                }
                loop {
                    let V::Inst(x) = f else { break };
                    let Op::Select(c2, _, f2) = self.insts[x as usize].op else {
                        break;
                    };
                    let implied_false = c2 == c
                        || matches!(
                            c2,
                            V::Inst(ai)
                                if matches!(self.insts[ai as usize].op, Op::Bin(Bin::And, p, q) if p == c || q == c)
                        );
                    if implied_false {
                        (f, inner) = (f2, true);
                    } else {
                        break;
                    }
                }
                if t == f {
                    return Some(t);
                }
                if self.int_bits(ty) == Some(1) {
                    let kt = self.int_k(t).map(|k| k.1);
                    let kf = self.int_k(f).map(|k| k.1);
                    match (kt, kf) {
                        (Some(1), Some(0)) => return Some(c),
                        (Some(0), Some(1)) => {
                            let one = self.bool(true);
                            self.insts[i as usize].op = Op::Bin(Bin::Xor, c, one);
                            *changed = true;
                            return None;
                        }
                        (Some(1), None) => {
                            self.insts[i as usize].op = Op::Bin(Bin::Or, c, f);
                            *changed = true;
                            return None;
                        }
                        (None, Some(0)) => {
                            self.insts[i as usize].op = Op::Bin(Bin::And, c, t);
                            *changed = true;
                            return None;
                        }
                        _ => {}
                    }
                }
                // Bit-exact `v_mul_legacy_f32` select elision: when `select(z, +0.0, fmul(a, b))`
                // cannot produce NaN or `-0.0` on any zero input, it equals `fmul(a, b)`.
                if self.is_pos_zero_f32(t)
                    && let V::Inst(mi) = f
                    && matches!(self.types[ty.0 as usize], TypeDef::Float)
                    && let Op::Bin(Bin::Mul, a, b) = self.insts[mi as usize].op
                {
                    if let Some(x) = self.match_oeq_zero(c) {
                        let other = if x == a {
                            Some(b)
                        } else if x == b {
                            Some(a)
                        } else {
                            None
                        };
                        if let Some(other) = other
                            && self.is_finite_f32(sf, other, 4)
                            && self.is_nonneg_f32(sf, other, 4)
                            && self.is_nonneg_f32(sf, x, 4)
                        {
                            return Some(f);
                        }
                    } else if let V::Inst(oi) = c
                        && let Op::Bin(Bin::Or, p, q) = self.insts[oi as usize].op
                        && let (Some(xp), Some(xq)) =
                            (self.match_oeq_zero(p), self.match_oeq_zero(q))
                        && ((xp == a && xq == b) || (xp == b && xq == a))
                        && self.is_finite_f32(sf, a, 4)
                        && self.is_finite_f32(sf, b, 4)
                        && self.is_nonneg_f32(sf, a, 4)
                        && self.is_nonneg_f32(sf, b, 4)
                    {
                        return Some(f);
                    }
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            Op::Cast(op, x) => {
                let from = self.type_of(x);
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        // Wave 6A: `bitcast_f32(bitcast_i32(f) & 0x7FFF_FFFF)` ->
                        // `f` if provably non-negative, else native `dx.op.unary.f32(FAbs, f)`.
                        if matches!(self.types[ty.0 as usize], TypeDef::Float)
                            && self.int_bits(from) == Some(32)
                            && let V::Inst(ai) = x
                            && let Op::Bin(Bin::And, p, q) = self.insts[ai as usize].op
                        {
                            let inner_i32 = if self.int_k(q) == Some((32, 0x7FFF_FFFF)) {
                                Some(p)
                            } else if self.int_k(p) == Some((32, 0x7FFF_FFFF)) {
                                Some(q)
                            } else {
                                None
                            };
                            if let Some(V::Inst(bi)) = inner_i32
                                && let Op::Cast(Cast::Bitcast, f_val) = self.insts[bi as usize].op
                                && self.type_of(f_val) == ty
                            {
                                if self.is_nonneg_f32(sf, f_val, 4) {
                                    return Some(f_val);
                                }
                                if let Some(uf) = sf.unary_f32 {
                                    let op_fabs = self.i32(6);
                                    self.insts[i as usize].op = Op::Call(uf, vec![op_fabs, f_val]);
                                    *changed = true;
                                    return None;
                                }
                            }
                        }
                        let V::Const(c) = x else { return None };
                        let to_float = matches!(self.types[ty.0 as usize], TypeDef::Float);
                        match self.consts[c as usize].1 {
                            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                                Some(self.f32(bits as u32))
                            }
                            Const::Float(bits) if self.int_bits(ty) == Some(32) => {
                                Some(self.int_const(ty, i64::from(bits as i32)))
                            }
                            _ => None,
                        }
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        None
                    }
                    _ => None,
                }
            }
            Op::Call(f, ref args)
                if Some(f) == sf.binary_i32
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 40)) =>
            {
                // `dx.op.binary.i32(UMin, a, b)`
                let (a, b) = (args[1], args[2]);
                if a == b {
                    return Some(a);
                }
                let (ka, kb) = (self.int_k(a).map(|k| k.1 as u32), self.int_k(b).map(|k| k.1 as u32));
                if let (Some(x), Some(y)) = (ka, kb) {
                    return Some(self.i32(x.min(y)));
                }
                if let Some(y) = kb {
                    if self.max_u32(sf.binary_i32, a, 8) <= y {
                        return Some(a);
                    }
                    // `UMin(UMin(x, k1), k2)` with `k2 < k1` -> `UMin(x, k2)`
                    if let V::Inst(inner) = a
                        && let Op::Call(f2, ref a2) = self.insts[inner as usize].op
                        && Some(f2) == sf.binary_i32
                        && a2.len() == 3
                        && self.int_k(a2[0]) == Some((32, 40))
                    {
                        let x = if self.int_k(a2[2]).is_some_and(|k| y < k.1 as u32) {
                            Some(a2[1])
                        } else if self.int_k(a2[1]).is_some_and(|k| y < k.1 as u32) {
                            Some(a2[2])
                        } else {
                            None
                        };
                        if let Some(x) = x {
                            if let Op::Call(_, ref mut args_mut) = self.insts[i as usize].op {
                                args_mut[1] = x;
                                *changed = true;
                            }
                            return None;
                        }
                    }
                }
                if let Some(x) = ka
                    && self.max_u32(sf.binary_i32, b, 8) <= x
                {
                    return Some(b);
                }
                None
            }
            Op::Call(f, ref args)
                if Some(f) == sf.unary_f32
                    && args.len() == 2
                    && self.int_k(args[0]) == Some((32, 6)) =>
            {
                // Wave 6A: `FAbs(x) == x` whenever `x` is already provably non-negative (and not NaN).
                let x = args[1];
                if self.is_nonneg_f32(sf, x, 4) {
                    return Some(x);
                }
                None
            }
            Op::Call(f, ref args)
                if Some(f) == sf.binary_f32
                    && args.len() == 3
                    && matches!(self.int_k(args[0]), Some((32, 35 | 36))) =>
            {
                // Wave 7A: `dx.op.binary.f32(FMax=35 | FMin=36, a, b)`
                let is_max = self.int_k(args[0]) == Some((32, 35));
                let (a, b) = (args[1], args[2]);
                if a == b {
                    return Some(a);
                }
                if let (Some(xa), Some(xb)) = (self.f32_k(a), self.f32_k(b)) {
                    let r = if xa.is_nan() {
                        xb
                    } else if xb.is_nan() {
                        xa
                    } else if is_max {
                        if xa >= xb { xa } else { xb }
                    } else if xa <= xb {
                        xa
                    } else {
                        xb
                    };
                    return Some(self.f32(r.to_bits()));
                }
                let is_saturate = |v: V| -> bool {
                    matches!(
                        v,
                        V::Inst(si)
                            if matches!(
                                &self.insts[si as usize].op,
                                Op::Call(uf, uargs)
                                    if Some(*uf) == sf.unary_f32
                                        && uargs.len() == 2
                                        && self.int_k(uargs[0]) == Some((32, 7))
                            )
                    )
                };
                if is_max {
                    // `FMax(0.0, Saturate(x))` -> `Saturate(x)`
                    if self.f32_k(a) == Some(0.0) && is_saturate(b) {
                        return Some(b);
                    }
                    if self.f32_k(b) == Some(0.0) && is_saturate(a) {
                        return Some(a);
                    }
                    // `FMax(0.0, FMin(1.0, x))` -> `Saturate(x)` when `x` is finite (not NaN)
                    if let Some(uf) = sf.unary_f32 {
                        let inner = if self.f32_k(a) == Some(0.0) {
                            Some(b)
                        } else if self.f32_k(b) == Some(0.0) {
                            Some(a)
                        } else {
                            None
                        };
                        if let Some(V::Inst(mi)) = inner
                            && let Op::Call(mf, margs) = &self.insts[mi as usize].op
                            && Some(*mf) == sf.binary_f32
                            && margs.len() == 3
                            && self.int_k(margs[0]) == Some((32, 36))
                        {
                            let x_cand = if self.f32_k(margs[1]) == Some(1.0) {
                                Some(margs[2])
                            } else if self.f32_k(margs[2]) == Some(1.0) {
                                Some(margs[1])
                            } else {
                                None
                            };
                            if let Some(x) = x_cand && self.is_finite_f32(sf, x, 4) {
                                let op_sat = self.i32(7);
                                self.insts[i as usize].op = Op::Call(uf, vec![op_sat, x]);
                                *changed = true;
                                return None;
                            }
                        }
                    }
                } else {
                    // `FMin(1.0, Saturate(x))` -> `Saturate(x)`
                    if self.f32_k(a) == Some(1.0) && is_saturate(b) {
                        return Some(b);
                    }
                    if self.f32_k(b) == Some(1.0) && is_saturate(a) {
                        return Some(a);
                    }
                    // `FMin(1.0, FMax(0.0, x))` -> `Saturate(x)` (bit-exact for ALL floats incl. NaN & -0.0!)
                    if let Some(uf) = sf.unary_f32 {
                        let inner = if self.f32_k(a) == Some(1.0) {
                            Some(b)
                        } else if self.f32_k(b) == Some(1.0) {
                            Some(a)
                        } else {
                            None
                        };
                        if let Some(V::Inst(mi)) = inner
                            && let Op::Call(mf, margs) = &self.insts[mi as usize].op
                            && Some(*mf) == sf.binary_f32
                            && margs.len() == 3
                            && self.int_k(margs[0]) == Some((32, 35))
                        {
                            let x_cand = if self.f32_k(margs[1]) == Some(0.0) {
                                Some(margs[2])
                            } else if self.f32_k(margs[2]) == Some(0.0) {
                                Some(margs[1])
                            } else {
                                None
                            };
                            if let Some(x) = x_cand {
                                let op_sat = self.i32(7);
                                self.insts[i as usize].op = Op::Call(uf, vec![op_sat, x]);
                                *changed = true;
                                return None;
                            }
                        }
                    }
                }
                None
            }
            Op::Call(f, ref args)
                if Some(f) == sf.unary_f32
                    && args.len() == 2
                    && self.int_k(args[0]) == Some((32, 7)) =>
            {
                // Wave 7A: `Saturate(Saturate(x)) == Saturate(x)`.
                if let V::Inst(si) = args[1]
                    && let Op::Call(uf, uargs) = &self.insts[si as usize].op
                    && Some(*uf) == sf.unary_f32
                    && uargs.len() == 2
                    && self.int_k(uargs[0]) == Some((32, 7))
                {
                    return Some(args[1]);
                }
                // `Saturate(select(z, +0.0, fmul(a, b)))`: since `Saturate(-0.0) == +0.0`,
                // if no zero*Inf/NaN is possible, drop the legacy_mul guard.
                let V::Inst(sel) = args[1] else {
                    return None;
                };
                let Op::Select(c, t, mul_v) = self.insts[sel as usize].op else {
                    return None;
                };
                if !self.is_pos_zero_f32(t) {
                    return None;
                }
                let V::Inst(mi) = mul_v else { return None };
                let Op::Bin(Bin::Mul, a, b) = self.insts[mi as usize].op else {
                    return None;
                };
                if !matches!(self.types[self.insts[mi as usize].ty.0 as usize], TypeDef::Float) {
                    return None;
                }
                // Wave 10A: D3D12 `Saturate` maps both `NaN` and `-0.0` to `+0.0`, so
                // `Saturate(v_mul_legacy_f32(a, b)) === Saturate(fmul(a, b))` for ALL float
                // pairs including `0 * Inf` and `0 * NaN` with zero finiteness precondition.
                let safe = if let Some(x) = self.match_oeq_zero(c) {
                    x == a || x == b
                } else if let V::Inst(oi) = c
                    && let Op::Bin(Bin::Or, p, q) = self.insts[oi as usize].op
                    && let (Some(xp), Some(xq)) =
                        (self.match_oeq_zero(p), self.match_oeq_zero(q))
                {
                    (xp == a && xq == b) || (xp == b && xq == a)
                } else {
                    false
                };
                if safe {
                    if let Op::Call(_, ref mut args_mut) = self.insts[i as usize].op {
                        args_mut[1] = mul_v;
                        *changed = true;
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored.
                let base = match *p {
                    V::Inst(g) => match &self.insts[g as usize].op {
                        Op::Gep(_, base, _) => *base,
                        _ => *p,
                    },
                    _ => *p,
                };
                match base {
                    V::Global(g) if self.globals[g as usize].init.is_some() => Effect::Pure,
                    _ => Effect::Reads,
                }
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, _) => effects[*f as usize],
        }
    }

    /// Whether the program holds a store to a buffer or an atomic (texture
    /// stores change no buffer).
    fn stores_to_buffers(&self) -> bool {
        let is_store: Vec<bool> = self
            .funcs
            .iter()
            .map(|f| {
                let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
                name.starts_with("bufferStore")
                    || name.starts_with("rawBufferStore")
                    || name.starts_with("atomic")
            })
            .collect();
        if !is_store.iter().any(|&s| s) {
            return false;
        }
        self.blocks.iter().flat_map(|blk| &blk.body).any(|&i| {
            matches!(self.insts[i as usize].op, Op::Call(f, _) if is_store[f as usize])
        })
    }

    /// Whether the program holds a store to a texture or an atomic (buffer
    /// stores change no texture).
    fn stores_to_textures(&self) -> bool {
        let is_store: Vec<bool> = self
            .funcs
            .iter()
            .map(|f| {
                let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
                name.starts_with("textureStore") || name.starts_with("atomic")
            })
            .collect();
        if !is_store.iter().any(|&s| s) {
            return false;
        }
        self.blocks.iter().flat_map(|blk| &blk.body).any(|&i| {
            matches!(self.insts[i as usize].op, Op::Call(f, _) if is_store[f as usize])
        })
    }

    /// Whether the program contains any atomic operation (cross-threadgroup
    /// synchronization where a UAV read in a write-free loop may spin-wait).
    fn has_atomics(&self) -> bool {
        let is_atomic: Vec<bool> = self
            .funcs
            .iter()
            .map(|f| {
                let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
                name.starts_with("atomic")
            })
            .collect();
        self.blocks.iter().flat_map(|blk| &blk.body).any(|&i| {
            matches!(
                self.insts[i as usize].op,
                Op::AtomicRmw(..) | Op::CmpXchg(..)
            ) || matches!(self.insts[i as usize].op, Op::Call(f, _) if is_atomic[f as usize])
        })
    }

    /// True if instruction `i`'s resource handle (`args[1]`) comes from an
    /// `annotateHandle(..., ResourceProperties { word0, .. })` with `IsUAV == 0`
    /// (`word0 & 0x1000 == 0`), proving it is a read-only SRV (never a UAV).
    fn is_srv_read(&self, i: u32, ff: &FixedFuncs) -> bool {
        let Some(annotate) = ff.annotate else {
            return false;
        };
        let Op::Call(_, args) = &self.insts[i as usize].op else {
            return false;
        };
        let Some(&V::Inst(h)) = args.get(1) else {
            return false;
        };
        let Op::Call(f, a_args) = &self.insts[h as usize].op else {
            return false;
        };
        if *f != annotate {
            return false;
        }
        let Some(&V::Const(props_c)) = a_args.get(2) else {
            return false;
        };
        let Const::Aggregate(fields) = &self.consts[props_c as usize].1 else {
            return false;
        };
        let Some(&w0_c) = fields.first() else {
            return false;
        };
        match self.consts[w0_c as usize].1 {
            Const::Int(w0) => (w0 as u32 & 0x1000) == 0,
            _ => false,
        }
    }

    fn fixed_funcs(&self) -> FixedFuncs {
        let mut buf_load = Vec::with_capacity(self.funcs.len());
        let mut tex_read = Vec::with_capacity(self.funcs.len());
        let mut annotate = None;
        let mut binding = None;
        for (idx, f) in self.funcs.iter().enumerate() {
            let name = f.name.as_str();
            let short = name.strip_prefix("dx.op.").unwrap_or(name);
            buf_load.push(short.starts_with("rawBufferLoad") || short.starts_with("bufferLoad"));
            // Explicit-LOD / derivative-free texture reads only (never implicit-derivative `sample`/`sampleBias`/`sampleCmp`).
            tex_read.push(
                short.starts_with("textureLoad")
                    || short.starts_with("sampleLevel")
                    || short.starts_with("sampleGrad")
                    || short.starts_with("sampleCmpLevelZero")
                    || short.starts_with("textureGather"),
            );
            if name == "dx.op.annotateHandle" {
                annotate = Some(idx as u32);
            } else if name == "dx.op.createHandleFromBinding" {
                binding = Some(idx as u32);
            }
        }
        FixedFuncs { buf_load, tex_read, annotate, binding }
    }

    /// [`FIXED`]: whether `i` reads a buffer or explicit-LOD texture the program
    /// cannot change: any buffer read when `every_buf`, any derivative-free
    /// texture read when `every_tex`, else a read of one of the host's own tables.
    fn fixed_read(&self, i: u32, every_buf: bool, every_tex: bool, ff: &FixedFuncs) -> bool {
        let call = |v: V, expected_fn: Option<u32>| -> Option<&[V]> {
            let target = expected_fn?;
            let V::Inst(a) = v else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            (*f == target).then_some(&args[..])
        };
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        if every_tex && ff.tex_read[*f as usize] {
            return true;
        }
        if !ff.buf_load[*f as usize] {
            return false;
        }
        if every_buf {
            return true;
        }
        // The handle's binding: (first, last, space, class), class 0 an SRV.
        let binding = || -> Option<bool> {
            let annotated = call(*args.get(1)?, ff.annotate)?;
            let made = call(*annotated.get(1)?, ff.binding)?;
            let V::Const(bind) = *made.get(1)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[bind as usize].1 else {
                return None;
            };
            let field = |n: usize| match self.consts[*fields.get(n)? as usize].1 {
                Const::Int(x) => Some(x as u64 & 0xffff_ffff),
                _ => None,
            };
            let tables = [SLOT_TABLES, SLOT_SHIFTS, SLOT_STRIDES].map(u64::from);
            Some(tables.contains(&field(0)?) && field(2)? == u64::from(ROOT_CBV_SPACE) && field(3)? == 0)
        };
        binding().unwrap_or(false)
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`], [`LOADS`] and [`FIXED`]: one walk over the
    /// dominator tree. Returns whether anything changed.
    fn merge(&mut self, passes: u32) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let effects = self.effects();
        let tree = self.dominator_tree();
        let sf = self.simp_funcs();
        let fixed = (passes & FIXED != 0).then(|| {
            (!self.stores_to_buffers(), !self.stores_to_textures(), self.fixed_funcs())
        });
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut changed = false;
        // Joins of one value: until none is left (one gone can leave
        // another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // The values every path to the block being walked has computed
        // (those of the blocks above it in the tree, and its own so far).
        let mut known = InstSet::default();
        let mut known_undo: Vec<(u64, u32)> = Vec::new();
        // The reads of the block being walked since its last store.
        let mut read = InstSet::default();
        let mut facts = Facts::new(self.insts.len());
        let mut joins: FxHashMap<Vec<(usize, V)>, V> = FxHashMap::default();
        let (yes, no) = (self.bool(true), self.bool(false));
        enum Step {
            Enter(usize),
            Leave(usize, usize, usize),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(known_mark, bits_mark, cmp_mark) => {
                    for (hash, idx) in known_undo.drain(known_mark..) {
                        known.remove(hash, idx);
                    }
                    for idx in facts.bits_undo.drain(bits_mark..) {
                        facts.bits[idx as usize] = 0;
                    }
                    for k in facts.compares_undo.drain(cmp_mark..) {
                        facts.compares.remove(&k);
                    }
                    continue;
                }
            };
            let known_mark = known_undo.len();
            let bits_mark = facts.bits_undo.len();
            let cmp_mark = facts.compares_undo.len();
            // Reached from one block alone, by one side of its branch: the
            // condition is that side's, here and in every block below.
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(resolve(&repl, c), b == t, &mut facts, 8);
            }
            let has_bits = !facts.bits_undo.is_empty();
            let known_bit = |facts_bits: &[u8], v: V| match v {
                V::Inst(idx) => match facts_bits[idx as usize] {
                    2 => yes,
                    1 => no,
                    _ => v,
                },
                _ => v,
            };
            read.clear();
            // Two joins of the same values from the same blocks are one.
            if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                joins.clear();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    let mut key: Vec<(usize, V)> = Vec::with_capacity(incoming.len() + 1);
                    for &(v, from) in incoming {
                        key.push((from, resolve(&repl, v)));
                    }
                    key.sort_unstable();
                    // The type too: an undefined value of one type is not
                    // that of another.
                    key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&key) {
                        Some(&first) => {
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        None => {
                            joins.insert(key, V::Inst(p));
                        }
                    }
                }
            }
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = Vec::with_capacity(body.len());
            for i in body {
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    if !has_bits {
                        return v;
                    }
                    let bit = known_bit(&facts.bits, v);
                    changed |= bit != v;
                    bit
                });
                if !facts.compares.is_empty()
                    && let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0
                    && let Some(v) = self.simplify(i, &sf, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                let class = self.class(&effects, i);
                let unchanging = match class {
                    Effect::Pure => passes & REUSE != 0,
                    Effect::Reads => fixed
                        .as_ref()
                        .is_some_and(|(every_buf, every_tex, ff)| self.fixed_read(i, *every_buf, *every_tex, ff)),
                    _ => false,
                };
                if unchanging {
                    match known.get_or_insert(&self.insts, &self.types, i) {
                        Lookup::Hit(first) => {
                            repl[i as usize] = Some(first);
                            changed = true;
                            continue;
                        }
                        Lookup::Inserted(hash) => known_undo.push((hash, i)),
                        Lookup::Unkeyable => {}
                    }
                }
                // Reads of memory, and wave operations (the same lanes run
                // the whole block): the block's own earlier one.
                if passes & LOADS != 0
                    && matches!(class, Effect::Reads | Effect::Lanes)
                    && let Lookup::Hit(first) = read.get_or_insert(&self.insts, &self.types, i)
                {
                    repl[i as usize] = Some(first);
                    changed = true;
                    continue;
                }
                if class == Effect::Writes {
                    read.clear();
                }
                kept.push(i);
            }
            self.blocks[b].body = kept;
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                let c = resolve(&repl, c);
                let c = if has_bits { known_bit(&facts.bits, c) } else { c };
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            steps.push(Step::Leave(known_mark, bits_mark, cmp_mark));
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if !changed {
            return false;
        }
        // Everything that read a replaced value reads its replacement
        // (joins read values from blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// Wave 9B ([`FOLD`]): sign-of-zero-blind `v_mul_legacy_f32` guard elision.
    ///
    /// GFX10 `v_mul_legacy_f32` returns `+0.0` whenever either operand is `±0.0` (even
    /// if the other is `NaN`/`±Inf`). Lowering emits `select(cond, +0.0, fmul(a, b))`.
    /// When the `select` result only reaches sign-of-zero-blind consumers (float
    /// arithmetic, comparisons, `FAbs`/`Saturate`/`FMax`/`FMin`/`FMad`, texture
    /// sampling, stage outputs — never `Bitcast`, `FDiv`, `Rcp`, `Log`, `Rsqrt`,
    /// `legacyF32ToF16`, or raw buffer stores):
    /// - Single-operand guard `cond = oeq(x, 0.0)`: if the OTHER factor is provably
    ///   finite, replacing `select` with `fmul(a, b)` is exact up to `±0.0` for ALL
    ///   inputs including `NaN`/`±Inf` (kills 100% of finite-constant `K * x` guards).
    /// - Two-operand guard `cond = or(oeq(a, 0.0), oeq(b, 0.0))`: if BOTH `a` and `b`
    ///   are provably finite, replacing `select` with `fmul(a, b)` is exact up to `±0.0`.
    ///
    /// Removing the `select` lets the next `merge()` round fuse `FAdd(FMul, c)` into
    /// hardware `dx.op.tertiary.f32(FMad)` and drop the dead `fcmp`/`or` instructions.
    fn elide_legacy_muls(&mut self) -> bool {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum SozKind {
            Absorb,
            Propagate,
            Sensitive,
        }

        let sf = self.simp_funcs();
        let reached = self.reached();

        let matches_f32_bits = |m: &Module, iv: V, fv: V| -> bool {
            if let V::Inst(bi) = iv
                && let Op::Cast(Cast::Bitcast, src) = m.insts[bi as usize].op
                && src == fv
            {
                return true;
            }
            if let (Some((_, k)), Some(fval)) = (m.int_k(iv), m.f32_k(fv)) {
                return (k as u32) == fval.to_bits();
            }
            false
        };

        let mut candidates: Vec<(u32, V)> = Vec::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                let Op::Select(cond, t, f) = self.insts[i as usize].op else {
                    continue;
                };
                let V::Inst(fi) = f else { continue };
                if !matches!(self.types[self.insts[fi as usize].ty.0 as usize], TypeDef::Float) {
                    continue;
                }
                // Case 1 (Wave 9B): `v_mul_legacy_f32` guard `select(cond, +0.0, fmul(a, b))`.
                if self.is_pos_zero_f32(t)
                    && let Op::Bin(Bin::Mul, a, b_op) = self.insts[fi as usize].op
                {
                    let ok = if let Some(x) = self.match_oeq_zero(cond) {
                        (x == a && self.is_finite_f32(&sf, b_op, 6))
                            || (x == b_op && self.is_finite_f32(&sf, a, 6))
                    } else if let V::Inst(ci) = cond
                        && let Op::Bin(Bin::Or, c1, c2) = self.insts[ci as usize].op
                        && let (Some(x1), Some(x2)) =
                            (self.match_oeq_zero(c1), self.match_oeq_zero(c2))
                        && ((x1 == a && x2 == b_op) || (x1 == b_op && x2 == a))
                    {
                        self.is_finite_f32(&sf, a, 6) && self.is_finite_f32(&sf, b_op, 6)
                    } else {
                        false
                    };
                    if ok {
                        candidates.push((i, f));
                    }
                    continue;
                }
                // Case 2 (Wave 10A): `v_max_f32` / `v_min_f32` 10-instruction signed-zero guard:
                // `select(((ia | ib) & 0x7FFF_FFFF) == 0, signed_zero, FMax/FMin(a, b))`
                // Only differs from `FMax/FMin(a, b)` in the sign of zero when BOTH inputs are ±0.0!
                if let Op::Call(fn_id, ref args) = self.insts[fi as usize].op
                    && Some(fn_id) == sf.binary_f32
                    && args.len() == 3
                    && matches!(self.int_k(args[0]), Some((32, 35 | 36)))
                {
                    let (a, b_op) = (args[1], args[2]);
                    let V::Inst(ci) = cond else { continue };
                    let Op::Cmp(pred::EQ, cl, cr) = self.insts[ci as usize].op else {
                        continue;
                    };
                    let mag = if self.int_k(cr) == Some((32, 0)) {
                        cl
                    } else if self.int_k(cl) == Some((32, 0)) {
                        cr
                    } else {
                        continue;
                    };
                    let V::Inst(mi) = mag else { continue };
                    let Op::Bin(Bin::And, mp, mq) = self.insts[mi as usize].op else {
                        continue;
                    };
                    let or_v = if self.int_k(mq) == Some((32, 0x7FFF_FFFF)) {
                        mp
                    } else if self.int_k(mp) == Some((32, 0x7FFF_FFFF)) {
                        mq
                    } else {
                        continue;
                    };
                    let matched_guard = if let V::Inst(oi) = or_v
                        && let Op::Bin(Bin::Or, ia, ib) = self.insts[oi as usize].op
                        && ((matches_f32_bits(self, ia, a) && matches_f32_bits(self, ib, b_op))
                            || (matches_f32_bits(self, ia, b_op) && matches_f32_bits(self, ib, a)))
                    {
                        self.f32_k(t) == Some(0.0)
                            || matches!(
                                t,
                                V::Inst(ti)
                                    if matches!(
                                        self.insts[ti as usize].op,
                                        Op::Cast(Cast::Bitcast, V::Inst(si))
                                            if matches!(
                                                self.insts[si as usize].op,
                                                Op::Bin(Bin::And | Bin::Or, x, y)
                                                    if (x == ia && y == ib) || (x == ib && y == ia)
                                            )
                                    )
                            )
                    } else if (matches_f32_bits(self, or_v, a) && self.f32_k(b_op) == Some(0.0))
                        || (matches_f32_bits(self, or_v, b_op) && self.f32_k(a) == Some(0.0))
                    {
                        self.f32_k(t) == Some(0.0)
                            || t == a
                            || t == b_op
                            || matches!(
                                t,
                                V::Inst(ti)
                                    if matches!(
                                        self.insts[ti as usize].op,
                                        Op::Cast(Cast::Bitcast, V::Inst(si))
                                            if matches!(
                                                self.insts[si as usize].op,
                                                Op::Bin(Bin::And | Bin::Or, x, y)
                                                    if (x == or_v && matches!(self.int_k(y), Some((32, 0 | 0x8000_0000))))
                                                        || (y == or_v && matches!(self.int_k(x), Some((32, 0 | 0x8000_0000))))
                                            )
                                    )
                            )
                    } else {
                        false
                    };
                    if matched_guard {
                        candidates.push((i, f));
                    }
                }
            }
        }
        if candidates.is_empty() {
            return false;
        }

        let soz_kind = |m: &Module, idx: u32| -> SozKind {
            let inst = &m.insts[idx as usize];
            match &inst.op {
                Op::Cmp(p, _, _) if *p <= pred::TRUE => SozKind::Absorb,
                Op::Cast(Cast::FpToSi | Cast::FpToUi, _) => SozKind::Absorb,
                Op::Bin(Bin::Add | Bin::Sub | Bin::Mul, _, _)
                    if matches!(m.types[inst.ty.0 as usize], TypeDef::Float) =>
                {
                    SozKind::Propagate
                }
                Op::Select(..) | Op::Phi(_) | Op::Cast(Cast::Bitcast, _) => SozKind::Propagate,
                Op::Call(fn_id, args) => {
                    if Some(*fn_id) == sf.unary_f32 && args.len() == 2 {
                        match m.int_k(args[0]) {
                            Some((32, 6 | 7 | 12 | 21 | 22)) => SozKind::Absorb,
                            Some((32, 13 | 24 | 26 | 27 | 28 | 29)) => SozKind::Propagate,
                            _ => SozKind::Sensitive,
                        }
                    } else if Some(*fn_id) == sf.binary_f32
                        && args.len() == 3
                        && matches!(m.int_k(args[0]), Some((32, 35 | 36)))
                    {
                        SozKind::Propagate
                    } else if Some(*fn_id) == sf.tertiary_f32
                        && args.len() == 4
                        && m.int_k(args[0]) == Some((32, 46))
                    {
                        SozKind::Propagate
                    } else {
                        let name = m.funcs[*fn_id as usize].name.as_str();
                        if name.starts_with("dx.op.sample")
                            || matches!(
                                name,
                                "dx.op.storeOutput.f32"
                                    | "dx.op.storeVertexOutput.f32"
                                    | "dx.op.storePrimitiveOutput.f32"
                                    | "dx.op.calculateLOD"
                            )
                        {
                            SozKind::Absorb
                        } else if name.starts_with("dx.op.dot") {
                            SozKind::Propagate
                        } else {
                            SozKind::Sensitive
                        }
                    }
                }
                _ => SozKind::Sensitive,
            }
        };

        let mut soz_safe = vec![true; self.insts.len()];
        let mut worklist: Vec<u32> = Vec::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &u in blk.phis.iter().chain(&blk.body) {
                if soz_kind(self, u) == SozKind::Sensitive {
                    for_each_operand(&self.insts[u as usize].op, |v| {
                        if let V::Inst(op_idx) = v
                            && soz_safe[op_idx as usize]
                        {
                            soz_safe[op_idx as usize] = false;
                            worklist.push(op_idx);
                        }
                    });
                }
            }
        }
        while let Some(bad) = worklist.pop() {
            if soz_kind(self, bad) != SozKind::Propagate {
                continue;
            }
            if let Op::Select(_, t, f) = self.insts[bad as usize].op {
                for v in [t, f] {
                    if let V::Inst(op_idx) = v
                        && soz_safe[op_idx as usize]
                    {
                        soz_safe[op_idx as usize] = false;
                        worklist.push(op_idx);
                    }
                }
            } else {
                for_each_operand(&self.insts[bad as usize].op, |v| {
                    if let V::Inst(op_idx) = v
                        && soz_safe[op_idx as usize]
                    {
                        soz_safe[op_idx as usize] = false;
                        worklist.push(op_idx);
                    }
                });
            }
        }

        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut any = false;
        for (i, mul_v) in candidates {
            if soz_safe[i as usize] {
                repl[i as usize] = Some(mul_v);
                any = true;
            }
        }
        if !any {
            return false;
        }

        for blk in &mut self.blocks {
            blk.body.retain(|&i| repl[i as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }

        // If any newly exposed `FMul` feeds an f32 `FAdd` (or `FSub(_, const)`),
        // ensure `dx.op.tertiary.f32` is declared so the next `merge()` round fuses `FMad`.
        if sf.tertiary_f32.is_none() {
            let needs_fmad = self.blocks.iter().enumerate().any(|(b, blk)| {
                reached[b]
                    && blk.body.iter().any(|&i| {
                        let inst = &self.insts[i as usize];
                        if !matches!(self.types[inst.ty.0 as usize], TypeDef::Float) {
                            return false;
                        }
                        let is_fmul = |v: V| -> bool {
                            matches!(
                                v,
                                V::Inst(mi)
                                    if matches!(self.insts[mi as usize].op, Op::Bin(Bin::Mul, _, _))
                                        && matches!(self.types[self.insts[mi as usize].ty.0 as usize], TypeDef::Float)
                            )
                        };
                        match inst.op {
                            Op::Bin(Bin::Add, a, b_op) => is_fmul(a) || is_fmul(b_op),
                            Op::Bin(Bin::Sub, a, b_op) => {
                                is_fmul(a) && self.f32_k(b_op).is_some()
                            }
                            _ => false,
                        }
                    })
            });
            if needs_fmad {
                let i32t = self.int(32);
                let f32t = self.float();
                let ter_ty = self.func_ty(f32t, vec![i32t, f32t, f32t, f32t]);
                self.function("dx.op.tertiary.f32", ter_ty, Some(Attr::ReadNone), false);
            }
        }
        true
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken
    /// loses the branching block's values at its joins, and so do the joins
    /// of blocks that nothing reaches any more. Returns whether a branch
    /// changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            // Wave 10A: flip `CondBr(xor(c, true), t, f)` -> `CondBr(c, f, t)` so
            // single-use boolean inversions vanish and `FACTS` learns `c` directly.
            if let V::Inst(ci) = c
                && let Op::Bin(Bin::Xor, x, y) = self.insts[ci as usize].op
            {
                if self.int_k(y) == Some((1, 1)) {
                    self.blocks[b].term = Some(Term::CondBr(x, f, t));
                    changed = true;
                    continue;
                } else if self.int_k(x) == Some((1, 1)) {
                    self.blocks[b].term = Some(Term::CondBr(y, f, t));
                    changed = true;
                    continue;
                }
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// [`DEAD`]: keeps the instructions with an effect, the branch
    /// conditions, and what they read, transitively; the rest leave their
    /// blocks. Blocks no branch reaches are emptied (they are not written).
    /// Removes dead instructions from reached blocks (without pruning function/table
    /// declarations yet, so mid-pipeline passes can run cleanly and fast).
    fn drop_dead_insts(&mut self) {
        let effects = self.effects();
        let reached = self.reached();
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(&effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
    }

    fn drop_dead(&mut self) {
        self.drop_dead_insts();
        self.drop_unused_functions();
        self.drop_unused_tables();
    }

    /// Hoists constant-operand `createHandleFromBinding` (and `annotateHandle`
    /// of entry-block handles with constant properties) to entry block `0`,
    /// matching DXC's layout so [`REUSE`] deduplicates static resource/sampler
    /// bindings across sibling branches and loops.
    fn hoist_entry_bindings(&mut self) {
        if self.blocks.len() <= 1 {
            return;
        }
        let mut binding_fn = None;
        let mut annotate_fn = None;
        for (idx, f) in self.funcs.iter().enumerate() {
            match f.name.as_str() {
                "dx.op.createHandleFromBinding" => binding_fn = Some(idx as u32),
                "dx.op.annotateHandle" => annotate_fn = Some(idx as u32),
                _ => {}
            }
        }
        let Some(bind_id) = binding_fn else { return };
        let reached = self.reached();
        let mut in_entry = vec![false; self.insts.len()];
        for &i in &self.blocks[0].body {
            in_entry[i as usize] = true;
        }
        let mut moved = Vec::new();
        for b in 1..self.blocks.len() {
            if !reached[b] {
                continue;
            }
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = Vec::with_capacity(body.len());
            for i in body {
                let hoist = match &self.insts[i as usize].op {
                    Op::Call(f, args) if *f == bind_id => {
                        args.iter().all(|v| matches!(v, V::Const(_)))
                    }
                    Op::Call(f, args) if Some(*f) == annotate_fn && args.len() == 3 => {
                        matches!(args[0], V::Const(_))
                            && matches!(args[1], V::Inst(h) if in_entry[h as usize])
                            && matches!(args[2], V::Const(_))
                    }
                    _ => false,
                };
                if hoist {
                    in_entry[i as usize] = true;
                    moved.push(i);
                } else {
                    kept.push(i);
                }
            }
            self.blocks[b].body = kept;
        }
        self.blocks[0].body.extend(moved);
    }

    /// Natural-loop LICM: hoists loop-invariant wave-uniform descriptor handles,
    /// host-table lookups (`SLOT_TABLES` / `SLOT_SHIFTS` / `SLOT_STRIDES`),
    /// `cbufferLoadLegacy`, unconditional (`must_exec`) pure ops & immutable
    /// reads, and compact-inner-loop uniform immutable reads into dedicated
    /// loop preheaders. Processes innermost loops first across up to 6 rounds.
    fn hoist_loops(&mut self, passes: u32) -> bool {
        if self.blocks.len() <= 1 {
            return false;
        }
        let mut any_changed = false;
        for _round in 0..6 {
            if !self.hoist_loops_round(passes) {
                break;
            }
            any_changed = true;
        }
        any_changed
    }

    fn hoist_loops_round(&mut self, passes: u32) -> bool {
        let tree = self.dominator_tree();
        let n = self.blocks.len();
        let dominates = |a: usize, mut b: usize| loop {
            if a == b {
                return true;
            }
            if b == 0 || tree.idom[b] == usize::MAX {
                return false;
            }
            b = tree.idom[b];
        };

        // Collect backedges grouped by loop header (excluding entry block 0).
        let mut latches_by_header: Vec<Vec<usize>> = vec![Vec::new(); n];
        for &u in &tree.order {
            for &s in successors(self.blocks[u].term).iter() {
                if s != 0 && dominates(s, u) {
                    latches_by_header[s].push(u);
                }
            }
        }

        // Build natural loop block sets, keeping only reducible loops.
        let mut loops: Vec<(usize, Vec<usize>, Vec<usize>)> = Vec::new();
        for &header in &tree.order {
            if latches_by_header[header].is_empty() {
                continue;
            }
            let mut in_loop = vec![false; n];
            in_loop[header] = true;
            let mut work = Vec::new();
            for &latch in &latches_by_header[header] {
                if !in_loop[latch] {
                    in_loop[latch] = true;
                    work.push(latch);
                }
            }
            while let Some(b) = work.pop() {
                for &p in &tree.preds[b] {
                    if !in_loop[p] {
                        in_loop[p] = true;
                        work.push(p);
                    }
                }
            }
            let members: Vec<usize> = tree
                .order
                .iter()
                .copied()
                .filter(|&b| in_loop[b])
                .collect();
            // Reducibility check: `header` must dominate every member of the loop.
            if !members.iter().all(|&b| dominates(header, b)) {
                continue;
            }
            let latches = std::mem::take(&mut latches_by_header[header]);
            loops.push((header, members, latches));
        }
        if loops.is_empty() {
            return false;
        }
        // Innermost loops first (deterministic tie-break by header).
        loops.sort_unstable_by_key(|(h, m, _)| (m.len(), *h));

        let effects = self.effects();
        let allow_fixed = passes & FIXED != 0;
        let every_buf_fixed = allow_fixed && !self.stores_to_buffers();
        let every_tex_fixed = allow_fixed && !self.stores_to_textures();
        let shader_has_atomics = self.has_atomics();
        let ff = self.fixed_funcs();

        // Precompute function categories for wave-uniformity & Tier-1 metadata.
        let mut is_uniform_src = vec![false; self.funcs.len()];
        let mut is_meta_fn = vec![false; self.funcs.len()];
        let mut is_heap_fn = vec![false; self.funcs.len()];
        let mut is_pure_alu_fn = vec![false; self.funcs.len()];
        for (idx, f) in self.funcs.iter().enumerate() {
            let short = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
            if short.starts_with("cbufferLoadLegacy")
                || short == "createHandleFromBinding"
                || short.starts_with("groupId")
            {
                is_uniform_src[idx] = true;
            }
            if short.starts_with("cbufferLoadLegacy")
                || short == "createHandleFromBinding"
                || short == "annotateHandle"
            {
                is_meta_fn[idx] = true;
            }
            if short == "createHandleFromHeap" {
                is_heap_fn[idx] = true;
            }
            if short.starts_with("binary.")
                || short.starts_with("unary.")
                || short.starts_with("tertiary.")
                || short.starts_with("legacyF")
                || short.starts_with("makeDouble")
                || short.starts_with("splitDouble")
                || short == "getDimensions"
            {
                is_pure_alu_fn[idx] = true;
            }
        }

        // Compute conservative wave-uniformity over all instructions in RPO order.
        // Only values derived purely from constants, root CBVs, groupId, static
        // bindings, and immutable reads at uniform offsets are marked uniform.
        let mut uniform = vec![false; self.insts.len()];
        let op_uniform = |u: &[bool], v: V| match v {
            V::Const(_) | V::Global(_) | V::Func(_) => true,
            V::Inst(idx) => u[idx as usize],
        };
        for &b in &tree.order {
            for &i in &self.blocks[b].body {
                let inst = &self.insts[i as usize];
                let u = match &inst.op {
                    Op::Bin(_, x, y) | Op::Cmp(_, x, y) => {
                        op_uniform(&uniform, *x) && op_uniform(&uniform, *y)
                    }
                    Op::Cast(_, x) | Op::Extract(x, _) => op_uniform(&uniform, *x),
                    Op::Select(c, t, f) => {
                        op_uniform(&uniform, *c)
                            && op_uniform(&uniform, *t)
                            && op_uniform(&uniform, *f)
                    }
                    Op::Gep(_, p, idx) => {
                        op_uniform(&uniform, *p) && idx.iter().all(|&x| op_uniform(&uniform, x))
                    }
                    Op::Call(f, args) => {
                        let fi = *f as usize;
                        if is_uniform_src[fi] {
                            args.iter().all(|&x| op_uniform(&uniform, x))
                        } else if is_meta_fn[fi] || is_heap_fn[fi] || is_pure_alu_fn[fi] {
                            args.iter().all(|&x| op_uniform(&uniform, x))
                        } else if allow_fixed && self.fixed_read(i, true, true, &ff) {
                            // Wave 6B: a buffer/texture read with uniform handle and uniform
                            // coordinates produces a wave-uniform value across active lanes.
                            args.iter().all(|&x| op_uniform(&uniform, x))
                        } else {
                            false
                        }
                    }
                    _ => false,
                };
                uniform[i as usize] = u;
            }
        }

        let is_non_trapping_pure = |m: &Module, i: u32| -> bool {
            match &m.insts[i as usize].op {
                Op::Bin(Bin::UDiv | Bin::SDiv | Bin::URem, _, _) => false,
                Op::Bin(..)
                | Op::Cast(..)
                | Op::Cmp(..)
                | Op::Select(..)
                | Op::Extract(..)
                | Op::Gep(..) => true,
                Op::Load(_) => m.class(&effects, i) == Effect::Pure,
                Op::Call(f, _) => effects[*f as usize] == Effect::Pure,
                _ => false,
            }
        };

        // Try each innermost loop; once one loop hoists (possibly creating a
        // preheader block), return `true` so the next round sees fresh domtree.
        for (header, members, latches) in loops {
            let mut in_loop = vec![false; n];
            for &b in &members {
                in_loop[b] = true;
            }
            let outside_preds: Vec<usize> = tree.preds[header]
                .iter()
                .copied()
                .filter(|&p| !in_loop[p])
                .collect();
            if outside_preds.is_empty() {
                continue;
            }

            let mut must_exec = vec![false; n];
            for &b in &members {
                must_exec[b] = latches.iter().all(|&l| dominates(b, l));
            }

            let mut def_in_loop = vec![false; self.insts.len()];
            for &b in &members {
                for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                    def_in_loop[i as usize] = true;
                }
            }

            let compact_loop = members.len() <= 32;
            // Wave 6B: in atomic-free shaders that write to UAVs outside this loop
            // (e.g. a compute shader's final `textureStore`/`rawBufferStore` after
            // its raymarch loop), a write-free loop's proven-SRV (`IsUAV == 0`)
            // buffer/texture reads cannot be mutated during iteration.
            let loop_has_writes = members.iter().any(|&b| {
                self.blocks[b]
                    .body
                    .iter()
                    .any(|&i| self.class(&effects, i) == Effect::Writes)
            });
            let loop_srv_fixed = allow_fixed && !shader_has_atomics && !loop_has_writes;
            let mut inv = vec![false; self.insts.len()];
            let mut want = vec![false; self.insts.len()];

            // Fixed-point: mark loop-invariant instructions that are safe to
            // hoist, separating "wanted roots" (handles, table reads, compact
            // loop reads, must-exec work) from pure dependency chains so large
            // outer loops never hoist cold scalar ALU unnecessarily.
            loop {
                let mut progress = false;
                for &b in &members {
                    let me = must_exec[b];
                    for &i in &self.blocks[b].body {
                        if inv[i as usize] {
                            continue;
                        }
                        let mut all_inv = true;
                        for_each_operand(&self.insts[i as usize].op, |v| {
                            if let V::Inst(op) = v
                                && def_in_loop[op as usize]
                                && !inv[op as usize]
                            {
                                all_inv = false;
                            }
                        });
                        if !all_inv {
                            continue;
                        }

                        let u = uniform[i as usize];
                        let (can_hoist, is_root) = match &self.insts[i as usize].op {
                            Op::Call(f, _) if is_meta_fn[*f as usize] => {
                                (me || u, true)
                            }
                            Op::Call(f, _) if is_heap_fn[*f as usize] => {
                                // `createHandleFromHeap`: safe from conditional
                                // blocks only when wave-uniform (no divergence).
                                (me || u, true)
                            }
                            Op::Call(_, _) if allow_fixed && self.fixed_read(i, false, false, &ff) => {
                                // Host table read (`SLOT_TABLES`/`SLOT_SHIFTS`/`SLOT_STRIDES`):
                                // immutable, fault-free, 1 dword -> always hoist when invariant.
                                (me || u, true)
                            }
                            Op::Call(_, _)
                                if ((every_buf_fixed || every_tex_fixed)
                                    && self.fixed_read(i, every_buf_fixed, every_tex_fixed, &ff))
                                    || (loop_srv_fixed
                                        && self.is_srv_read(i, &ff)
                                        && self.fixed_read(i, true, true, &ff)) =>
                            {
                                // General immutable SRV/explicit-LOD texture read (or proven-SRV
                                // read inside a write-free loop of an atomic-free shader):
                                // hoist unconditionally if `must_exec`, or if wave-uniform
                                // inside a compact inner loop.
                                let ok = me || (compact_loop && u);
                                (ok, ok)
                            }
                            _ if is_non_trapping_pure(self, i) => {
                                (true, me || (compact_loop && u))
                            }
                            Op::Bin(Bin::UDiv | Bin::SDiv | Bin::URem, _, _) if me => {
                                (true, true)
                            }
                            _ => (false, false),
                        };

                        if can_hoist {
                            inv[i as usize] = true;
                            if is_root {
                                want[i as usize] = true;
                            }
                            progress = true;
                        }
                    }
                }
                if !progress {
                    break;
                }
            }

            // Back-propagate `want` through operand chains inside the loop so
            // every hoisted instruction's invariant operands are hoisted too.
            let mut work: Vec<u32> = Vec::new();
            for &b in &members {
                for &i in &self.blocks[b].body {
                    if want[i as usize] {
                        work.push(i);
                    }
                }
            }
            while let Some(i) = work.pop() {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(op) = v
                        && def_in_loop[op as usize]
                        && inv[op as usize]
                        && !want[op as usize]
                    {
                        want[op as usize] = true;
                        work.push(op);
                    }
                });
            }

            // Collect hoisted instructions in RPO block order (preserves def-before-use).
            let mut hoisted = Vec::new();
            for &b in &members {
                for &i in &self.blocks[b].body {
                    if want[i as usize] {
                        hoisted.push(i);
                    }
                }
            }
            if hoisted.is_empty() {
                continue;
            }

            // Find or create a dedicated preheader block `pre`.
            let pre = if outside_preds.len() == 1
                && matches!(self.blocks[outside_preds[0]].term, Some(Term::Br(t)) if t == header)
            {
                outside_preds[0]
            } else {
                let pre = self.new_block();
                self.terminate(pre, Term::Br(header));
                let mut uniq_out = outside_preds.clone();
                uniq_out.sort_unstable();
                uniq_out.dedup();
                for &p in &uniq_out {
                    self.blocks[p].term = match self.blocks[p].term {
                        Some(Term::Br(t)) if t == header => Some(Term::Br(pre)),
                        Some(Term::CondBr(c, t, f)) => Some(Term::CondBr(
                            c,
                            if t == header { pre } else { t },
                            if f == header { pre } else { f },
                        )),
                        other => other,
                    };
                }
                let header_phis = self.blocks[header].phis.clone();
                for p in header_phis {
                    let ty = self.insts[p as usize].ty;
                    let (mut in_edges, mut out_edges) = (Vec::new(), Vec::new());
                    if let Op::Phi(ref incoming) = self.insts[p as usize].op {
                        for &(v, from) in incoming {
                            if in_loop[from] {
                                in_edges.push((v, from));
                            } else {
                                out_edges.push((v, from));
                            }
                        }
                    }
                    if out_edges.is_empty() {
                        continue;
                    }
                    let pre_val = if out_edges.len() == 1
                        || out_edges.iter().all(|&(v, _)| v == out_edges[0].0)
                    {
                        out_edges[0].0
                    } else {
                        let pre_phi = self.phi(pre, ty);
                        self.set_phi(pre_phi, out_edges);
                        pre_phi
                    };
                    in_edges.push((pre_val, pre));
                    self.set_phi(V::Inst(p), in_edges);
                }
                pre
            };

            // Remove hoisted instructions from loop blocks and append to `pre`.
            for &b in &members {
                self.blocks[b].body.retain(|&i| !want[i as usize]);
            }
            self.blocks[pre].body.extend(hoisted);
            return true;
        }
        false
    }

    /// Narrows `dx.op.rawBufferLoad.*` component masks (`15 -> 7/3/1`,
    /// `7 -> 3/1`, `3 -> 1`) to the tightest valid DXIL range covering the
    /// lanes actually extracted from each load result.
    ///
    /// Wave 5D: also trims dead *leading* lanes on 32-bit `rawBufferLoad.{f32,i32}`
    /// (e.g. a `mask=15` load where only lane 3 is extracted -> `mask=1` at
    /// `offset + 12` with `extractvalue ..., 0`) whenever advancing the byte
    /// offset is provably non-wrapping (`max_u32 <= u32::MAX - 16`).
    fn narrow_raw_loads(&mut self) {
        let mut is_raw_load = Vec::with_capacity(self.funcs.len());
        let mut is_raw32 = Vec::with_capacity(self.funcs.len());
        let mut bin_i32 = None;
        for (idx, f) in self.funcs.iter().enumerate() {
            let short = f.name.strip_prefix("dx.op.");
            is_raw_load.push(short.is_some_and(|s| s.starts_with("rawBufferLoad.")));
            is_raw32.push(f.name == "dx.op.rawBufferLoad.f32" || f.name == "dx.op.rawBufferLoad.i32");
            if f.name == "dx.op.binary.i32" {
                bin_i32 = Some(idx as u32);
            }
        }
        if !is_raw_load.iter().any(|&x| x) {
            return;
        }
        let reached = self.reached();
        let mut used_lanes = vec![0u8; self.insts.len()];
        let mut opaque = vec![false; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in blk.phis.iter().chain(&blk.body) {
                match &self.insts[i as usize].op {
                    Op::Extract(V::Inst(src), lane) => {
                        if *lane < 4 {
                            used_lanes[*src as usize] |= 1u8 << (*lane as u8);
                        } else {
                            opaque[*src as usize] = true;
                        }
                    }
                    op => {
                        for_each_operand(op, |v| {
                            if let V::Inst(src) = v {
                                opaque[src as usize] = true;
                            }
                        });
                    }
                }
            }
            if let Some(Term::CondBr(V::Inst(src), ..)) = blk.term {
                opaque[src as usize] = true;
            }
        }

        const MAX_RAW_OFF: u32 = 2_147_483_584;
        enum Trim {
            TrailingMask { inst: u32, mask: u8 },
            StructShift { inst: u32, elem_off: u32, mask: u8, align: u32, lowest: u32 },
            RawConstShift { inst: u32, byte_off: u32, mask: u8, align: u32, lowest: u32 },
            RawAddShift { block: usize, inst: u32, old_off: V, shift_bytes: u32, mask: u8, align: u32, lowest: u32 },
        }
        let mut updates: Vec<Trim> = Vec::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if opaque[i as usize] || used_lanes[i as usize] == 0 {
                    continue;
                }
                let Op::Call(f, args) = &self.insts[i as usize].op else {
                    continue;
                };
                if !is_raw_load[*f as usize] || args.len() != 6 {
                    continue;
                }
                let Some((8, cur_mask)) = self.int_k(args[4]) else {
                    continue;
                };
                let bits = used_lanes[i as usize];
                let highest = 7 - bits.leading_zeros();
                let lowest = bits.trailing_zeros();

                // Wave 5D: try trimming dead leading lanes when `lowest > 0` on 32-bit rawBufferLoad.
                if lowest > 0 && is_raw32[*f as usize] {
                    let shift_bytes = lowest * 4;
                    let shifted_mask = (1u8 << (highest - lowest + 1)) - 1;
                    let cur_align = self.int_k(args[5]).map_or(4, |k| k.1 as u32);
                    let new_align = cur_align.min(if lowest % 2 == 0 { 8 } else { 4 });
                    let elem_undef = matches!(
                        args[3],
                        V::Const(c) if matches!(self.consts[c as usize].1, Const::Undef)
                    );
                    if let Some((32, elem_off)) = self.int_k(args[3]) {
                        // StructuredBuffer: constant `elementOffset` in `args[3]` (zero new insts).
                        if let Some(new_elem) = (elem_off as u32).checked_add(shift_bytes)
                            && new_elem <= MAX_RAW_OFF
                        {
                            updates.push(Trim::StructShift {
                                inst: i,
                                elem_off: new_elem,
                                mask: shifted_mask,
                                align: new_align,
                                lowest,
                            });
                            continue;
                        }
                    } else if elem_undef {
                        // ByteAddressBuffer: byte offset in `args[2]`.
                        if let Some((32, byte_off)) = self.int_k(args[2]) {
                            if let Some(new_off) = (byte_off as u32).checked_add(shift_bytes)
                                && new_off <= MAX_RAW_OFF
                            {
                                updates.push(Trim::RawConstShift {
                                    inst: i,
                                    byte_off: new_off,
                                    mask: shifted_mask,
                                    align: new_align,
                                    lowest,
                                });
                                continue;
                            }
                        } else if self.max_u32(bin_i32, args[2], 8) <= u32::MAX - 16 {
                            updates.push(Trim::RawAddShift {
                                block: b,
                                inst: i,
                                old_off: args[2],
                                shift_bytes,
                                mask: shifted_mask,
                                align: new_align,
                                lowest,
                            });
                            continue;
                        }
                    }
                }

                let needed = (1u8 << (highest + 1)) - 1;
                if needed < cur_mask as u8 {
                    updates.push(Trim::TrailingMask { inst: i, mask: needed });
                }
            }
        }

        let mut lane_bias: Vec<u32> = vec![0; self.insts.len()];
        let mut any_shifted = false;
        let mut insert_before: FxHashMap<usize, Vec<(u32, u32)>> = FxHashMap::default();
        for upd in updates {
            match upd {
                Trim::TrailingMask { inst, mask } => {
                    let k = self.i8(mask);
                    if let Op::Call(_, ref mut args) = self.insts[inst as usize].op {
                        args[4] = k;
                    }
                }
                Trim::StructShift { inst, elem_off, mask, align, lowest } => {
                    let ke = self.i32(elem_off);
                    let km = self.i8(mask);
                    let ka = self.i32(align);
                    if let Op::Call(_, ref mut args) = self.insts[inst as usize].op {
                        args[3] = ke;
                        args[4] = km;
                        args[5] = ka;
                    }
                    lane_bias[inst as usize] = lowest;
                    any_shifted = true;
                }
                Trim::RawConstShift { inst, byte_off, mask, align, lowest } => {
                    let ko = self.i32(byte_off);
                    let km = self.i8(mask);
                    let ka = self.i32(align);
                    if let Op::Call(_, ref mut args) = self.insts[inst as usize].op {
                        args[2] = ko;
                        args[4] = km;
                        args[5] = ka;
                    }
                    lane_bias[inst as usize] = lowest;
                    any_shifted = true;
                }
                Trim::RawAddShift { block, inst, old_off, shift_bytes, mask, align, lowest } => {
                    let i32_ty = self.type_of(old_off);
                    let ks = self.i32(shift_bytes);
                    let add_id = self.insts.len() as u32;
                    self.insts.push(Inst { ty: i32_ty, op: Op::Bin(Bin::Add, old_off, ks) });
                    let km = self.i8(mask);
                    let ka = self.i32(align);
                    if let Op::Call(_, ref mut args) = self.insts[inst as usize].op {
                        args[2] = V::Inst(add_id);
                        args[4] = km;
                        args[5] = ka;
                    }
                    insert_before.entry(block).or_default().push((inst, add_id));
                    lane_bias[inst as usize] = lowest;
                    any_shifted = true;
                }
            }
        }
        for (b, pairs) in insert_before {
            let mut by_target: FxHashMap<u32, u32> = FxHashMap::default();
            for (target, added) in pairs {
                by_target.insert(target, added);
            }
            let old_body = std::mem::take(&mut self.blocks[b].body);
            let mut new_body = Vec::with_capacity(old_body.len() + by_target.len());
            for inst in old_body {
                if let Some(&added) = by_target.get(&inst) {
                    new_body.push(added);
                }
                new_body.push(inst);
            }
            self.blocks[b].body = new_body;
        }
        if any_shifted {
            for (b, blk) in self.blocks.iter().enumerate() {
                if !reached[b] {
                    continue;
                }
                for &i in &blk.body {
                    if let Op::Extract(V::Inst(src), ref mut lane) = self.insts[i as usize].op {
                        let bias = lane_bias.get(src as usize).copied().unwrap_or(0);
                        if bias > 0 {
                            *lane -= bias;
                        }
                    }
                }
            }
        }
    }

    /// Coalesces consecutive `+4`-byte scalar `dx.op.rawBufferLoad.{f32,i32}`
    /// (`mask=1`, `align=4`, `elementOffset=undef`) calls within a basic block
    /// (with no intervening memory write/barrier) into vector `mask=3/7/15`
    /// loads, rewriting merged `extractvalue ..., 0` users to lanes `1..3`.
    /// Requires the base (`k0`) load to strictly precede merged loads in block
    /// order so SSA dominance holds without moving any instructions.
    fn coalesce_raw_loads(&mut self) -> bool {
        let mut is_raw32 = Vec::with_capacity(self.funcs.len());
        let mut bin_i32 = None;
        for (idx, f) in self.funcs.iter().enumerate() {
            let name = f.name.as_str();
            is_raw32.push(name == "dx.op.rawBufferLoad.f32" || name == "dx.op.rawBufferLoad.i32");
            if name == "dx.op.binary.i32" {
                bin_i32 = Some(idx as u32);
            }
        }
        if !is_raw32.iter().any(|&x| x) {
            return false;
        }
        let reached = self.reached();
        let effects = self.effects();

        // Find loads whose ONLY uses are `Op::Extract(_, lane)` with `lane < 4`.
        let mut used_lanes = vec![0u8; self.insts.len()];
        let mut bad_use = vec![false; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in blk.phis.iter().chain(&blk.body) {
                match &self.insts[i as usize].op {
                    Op::Extract(V::Inst(src), lane) if *lane < 4 => {
                        used_lanes[*src as usize] |= 1u8 << *lane;
                    }
                    op => {
                        for_each_operand(op, |v| {
                            if let V::Inst(src) = v {
                                bad_use[src as usize] = true;
                            }
                        });
                    }
                }
            }
            if let Some(Term::CondBr(V::Inst(src), ..)) = blk.term {
                bad_use[src as usize] = true;
            }
        }

        // Decompose a raw byte offset into `(clamped, shift, base, const_off)`.
        const MAX_RAW_OFF: u32 = 2_147_483_584;
        let parse_offset = |m: &Module, mut cur: V| -> (bool, Option<V>, Option<V>, u32) {
            let mut clamped = false;
            if let V::Inst(u) = cur
                && let Op::Call(f, args) = &m.insts[u as usize].op
                && Some(*f) == bin_i32
                && args.len() == 3
                && m.int_k(args[0]) == Some((32, 40))
            {
                if m.int_k(args[2]) == Some((32, u64::from(MAX_RAW_OFF))) {
                    clamped = true;
                    cur = args[1];
                } else if m.int_k(args[1]) == Some((32, u64::from(MAX_RAW_OFF))) {
                    clamped = true;
                    cur = args[2];
                }
            }
            let mut shift = None;
            if let V::Inst(sel) = cur
                && let Op::Select(V::Inst(ci), raw_off, biased) = m.insts[sel as usize].op
                && let Op::Cmp(pred::IULT, b_cmp, s_cmp) = m.insts[ci as usize].op
                && b_cmp == biased
                && let V::Inst(ai) = biased
                && let Op::Bin(Bin::Add, x, y) = m.insts[ai as usize].op
                && ((x == raw_off && y == s_cmp) || (y == raw_off && x == s_cmp))
            {
                shift = Some(s_cmp);
                cur = raw_off;
            }
            // Decompose `cur` into `(base, const_off)` peeling up to 2 constant adds.
            let mut base = Some(cur);
            let mut off = 0u32;
            for _ in 0..2 {
                let Some(v) = base else { break };
                if let Some((32, k)) = m.int_k(v) {
                    off = off.wrapping_add(k as u32);
                    base = None;
                    break;
                }
                if let V::Inst(ai) = v
                    && let Op::Bin(Bin::Add, x, y) = m.insts[ai as usize].op
                {
                    if let Some((32, k)) = m.int_k(y) {
                        off = off.wrapping_add(k as u32);
                        base = Some(x);
                        continue;
                    }
                    if let Some((32, k)) = m.int_k(x) {
                        off = off.wrapping_add(k as u32);
                        base = Some(y);
                        continue;
                    }
                }
                break;
            }
            (clamped, shift, base, off)
        };

        type GroupKey = (u32, V, bool, Option<V>, Option<V>);
        let mut widen: Vec<(u32, u8)> = Vec::new();
        // `merge_map[src] = Some((target_id, lane_bias))` remaps `Extract(src, lane)` -> `Extract(target_id, lane + lane_bias)`.
        let mut merge_map: Vec<Option<(u32, u32)>> = vec![None; self.insts.len()];

        let flush_segment = |keys: &mut Vec<GroupKey>,
                             groups: &mut FxHashMap<GroupKey, Vec<(u32, u32, usize, u32)>>,
                             widen: &mut Vec<(u32, u8)>,
                             merge_map: &mut [Option<(u32, u32)>]| {
            for key in keys.drain(..) {
                let Some(mut entries) = groups.remove(&key) else {
                    continue;
                };
                if entries.len() < 2 {
                    continue;
                }
                entries.sort_unstable_by_key(|&(off, _, pos, _)| (off, pos));
                entries.dedup_by_key(|e| e.0);
                let is_const_base = key.4.is_none();
                let mut i = 0;
                while i < entries.len() {
                    let (k0, lanes0, pos0, id0) = entries[i];
                    let mut total_lanes = lanes0;
                    let mut merged_count = 1usize;
                    let mut offsets: [(u32, u32); 4] = [(0, 0); 4];
                    let mut n_merged = 0usize;
                    while i + merged_count < entries.len() && total_lanes < 4 {
                        let Some(want_k) = k0.checked_add(4 * total_lanes) else {
                            break;
                        };
                        let (kj, lanesj, posj, idj) = entries[i + merged_count];
                        if kj != want_k || posj <= pos0 || total_lanes + lanesj > 4 {
                            break;
                        }
                        if is_const_base
                            && kj
                                .checked_add(4 * (lanesj - 1))
                                .is_none_or(|end| end > MAX_RAW_OFF)
                        {
                            break;
                        }
                        offsets[n_merged] = (idj, total_lanes);
                        n_merged += 1;
                        total_lanes += lanesj;
                        merged_count += 1;
                    }
                    if n_merged > 0 {
                        let new_mask = (1u8 << total_lanes) - 1;
                        widen.push((id0, new_mask));
                        for &(idj, lane_bias) in &offsets[..n_merged] {
                            merge_map[idj as usize] = Some((id0, lane_bias));
                        }
                    }
                    i += merged_count;
                }
            }
            groups.clear();
        };

        let mut keys: Vec<GroupKey> = Vec::new();
        let mut groups: FxHashMap<GroupKey, Vec<(u32, u32, usize, u32)>> = FxHashMap::default();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for (pos, &i) in blk.body.iter().enumerate() {
                if self.class(&effects, i) == Effect::Writes {
                    flush_segment(&mut keys, &mut groups, &mut widen, &mut merge_map);
                    continue;
                }
                if used_lanes[i as usize] == 0 || bad_use[i as usize] {
                    continue;
                }
                let Op::Call(f, args) = &self.insts[i as usize].op else {
                    continue;
                };
                if !is_raw32[*f as usize] || args.len() != 6 {
                    continue;
                }
                if self.int_k(args[0]) != Some((32, 139)) || self.int_k(args[5]) != Some((32, 4)) {
                    continue;
                }
                let lanes = match self.int_k(args[4]) {
                    Some((8, 1)) => 1u32,
                    Some((8, 3)) => 2u32,
                    Some((8, 7)) => 3u32,
                    _ => continue,
                };
                if (used_lanes[i as usize] & !((1u8 << lanes) - 1)) != 0 {
                    continue;
                }
                if !matches!(args[3], V::Const(c) if matches!(self.consts[c as usize].1, Const::Undef))
                {
                    continue;
                }
                let (clamped, shift, base, off) = parse_offset(self, args[2]);
                let key: GroupKey = (*f, args[1], clamped, shift, base);
                match groups.entry(key) {
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        e.get_mut().push((off, lanes, pos, i));
                    }
                    std::collections::hash_map::Entry::Vacant(e) => {
                        keys.push(key);
                        e.insert(vec![(off, lanes, pos, i)]);
                    }
                }
            }
            flush_segment(&mut keys, &mut groups, &mut widen, &mut merge_map);
        }

        if widen.is_empty() {
            return false;
        }
        for (id0, new_mask) in widen {
            let k = self.i8(new_mask);
            if let Op::Call(_, ref mut args) = self.insts[id0 as usize].op {
                args[4] = k;
            }
        }
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if let Op::Extract(V::Inst(src), lane) = self.insts[i as usize].op
                    && let Some((id0, lane_bias)) = merge_map[src as usize]
                {
                    self.insts[i as usize].op = Op::Extract(V::Inst(id0), lane + lane_bias);
                }
            }
        }
        true
    }

    /// See [`Usage`]: over the blocks reached from the entry.
    pub(crate) fn usage(&self) -> Usage {
        let mut u = Usage::default();
        let reached = self.reached();
        let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
        let mut call_kind = Vec::with_capacity(self.funcs.len());
        let mut annotate_id = None;
        for (idx, f) in self.funcs.iter().enumerate() {
            let full = f.name.as_str();
            if full == "dx.op.annotateHandle" {
                annotate_id = Some(idx as u32);
            }
            let name = full.strip_prefix("dx.op.").unwrap_or(full);
            let kind = if name.starts_with("wave") || name.starts_with("quad") {
                UsageCall::Wave
            } else if name == "createHandleFromHeap" {
                UsageCall::Heap
            } else if name.starts_with("atomic") && name.ends_with(".i64") {
                UsageCall::Atomic64
            } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                UsageCall::TypedLoad
            } else {
                UsageCall::Other
            };
            call_kind.push(kind);
        }
        // The first field of a handle's annotation: its kind, with the UAV
        // bit; the second: the component type and count.
        let annotation = |h: V| -> Option<(i64, i64)> {
            let target = annotate_id?;
            let V::Inst(a) = h else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            if *f != target {
                return None;
            }
            let V::Const(props) = *args.get(2)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
                return None;
            };
            match (
                &self.consts[fields[0] as usize].1,
                &self.consts[fields[1] as usize].1,
            ) {
                (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
                _ => None,
            }
        };
        for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &i in blk.phis.iter().chain(&blk.body) {
                let inst = &self.insts[i as usize];
                u.int64 |= wide(inst.ty);
                for_each_operand(&inst.op, |v| u.int64 |= wide(self.type_of(v)));
                let Op::Call(f, args) = &inst.op else {
                    continue;
                };
                match call_kind[*f as usize] {
                    UsageCall::Wave => u.wave_ops = true,
                    UsageCall::Heap => match args.get(2).and_then(|&s| self.int_k(s)) {
                        Some((_, 0)) => u.heap_views = true,
                        _ => u.heap_samplers = true,
                    },
                    UsageCall::Atomic64 => u.atomic64 = true,
                    UsageCall::TypedLoad => {
                        u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                            |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                        );
                    }
                    UsageCall::Other => {}
                }
            }
        }
        u
    }

    /// A constant table no remaining load reads leaves the module (the
    /// validator refuses an internal declaration nothing uses). Shared
    /// memory stays declared whether it is read or not.
    fn drop_unused_tables(&mut self) {
        let mut used: Vec<bool> = self.globals.iter().map(|g| g.init.is_none()).collect();
        if used.iter().all(|&u| u) {
            return;
        }
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Global(g) = v {
                        used[g as usize] = true;
                    }
                });
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md {
                used[*g as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used.get(g as usize).copied() == Some(true) => V::Global(new[g as usize]),
            v => v,
        };
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, renumber);
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator
    /// refuses an external function nothing uses); the others keep their
    /// order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = self.insts[i as usize].op {
                    used[f as usize] = true;
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                used[*f as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Only renumber instructions still in live blocks; dead instructions in
        // `self.insts` may hold stale function indices from an earlier pruning pass.
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = &mut insts[i as usize].op
                    && used.get(*f as usize).copied() == Some(true)
                {
                    *f = new[*f as usize];
                }
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                *f = new[*f as usize];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum RefKey {
        Bin(u8, V, V),
        Cast(u8, Ty, V),
        Cmp(u8, V, V),
        Select(V, V, V),
        Extract(V, u32),
        Call(u32, Vec<V>),
        Gep(Ty, V, Vec<V>),
        Load(V),
    }

    fn ref_key(insts: &[Inst], types: &[TypeDef], i: u32) -> Option<RefKey> {
        let inst = &insts[i as usize];
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && matches!(types[inst.ty.0 as usize], TypeDef::Int(_));
                let (a, b) = if commutes && b < a { (*b, *a) } else { (*a, *b) };
                RefKey::Bin(*op as u8, a, b)
            }
            Op::Cast(op, v) => RefKey::Cast(*op as u8, inst.ty, *v),
            Op::Cmp(p, a, b) => RefKey::Cmp(*p, *a, *b),
            Op::Select(c, t, f) => RefKey::Select(*c, *t, *f),
            Op::Extract(a, n) => RefKey::Extract(*a, *n),
            Op::Call(f, args) => RefKey::Call(*f, args.clone()),
            Op::Gep(ty, p, idx) => RefKey::Gep(*ty, *p, idx.clone()),
            Op::Load(p) => RefKey::Load(*p),
            _ => return None,
        })
    }

    #[test]
    fn inst_set_backward_shift_matches_hashmap_across_stress_ops() {
        let types = vec![TypeDef::Int(32), TypeDef::Float, TypeDef::Int(1)];
        let (i32t, f32t, i1t) = (Ty(0), Ty(1), Ty(2));

        // Build a diverse pool of instructions covering all 8 keyable Op variants
        // (including commutative int vs non-commutative float Bin, duplicate Calls/Geps)
        // plus unkeyable Phi/Store.
        let mut insts = Vec::new();
        let vals = [V::Const(0), V::Const(1), V::Const(2), V::Const(3), V::Const(4), V::Const(5)];
        for round in 0..3 {
            for &a in &vals {
                for &b in &vals {
                    // Commutative int Add (reversed on round 1 -> must collide!)
                    let (x, y) = if round == 1 { (b, a) } else { (a, b) };
                    insts.push(Inst { ty: i32t, op: Op::Bin(Bin::Add, x, y) });
                    // Non-commutative float Add (reversed -> must NOT collide when a != b!)
                    insts.push(Inst { ty: f32t, op: Op::Bin(Bin::Add, x, y) });
                    // Non-commutative int Sub
                    insts.push(Inst { ty: i32t, op: Op::Bin(Bin::Sub, x, y) });
                }
            }
            for k in 0..16u32 {
                insts.push(Inst { ty: f32t, op: Op::Cast(Cast::Bitcast, vals[(k % 6) as usize]) });
                insts.push(Inst { ty: i1t, op: Op::Cmp(pred::EQ, vals[(k % 6) as usize], vals[((k + 1) % 6) as usize]) });
                insts.push(Inst { ty: i32t, op: Op::Select(vals[0], vals[(k % 6) as usize], vals[((k + 2) % 6) as usize]) });
                insts.push(Inst { ty: i32t, op: Op::Extract(vals[(k % 6) as usize], k % 4) });
                insts.push(Inst { ty: i32t, op: Op::Call(k % 3, vec![vals[0], vals[(k % 6) as usize], vals[((k + 3) % 6) as usize]]) });
                insts.push(Inst { ty: i32t, op: Op::Gep(i32t, V::Global(0), vec![vals[0], vals[(k % 6) as usize]]) });
                insts.push(Inst { ty: i32t, op: Op::Load(vals[(k % 6) as usize]) });
            }
            insts.push(Inst { ty: i32t, op: Op::Phi(vec![(vals[0], 0)]) });
            insts.push(Inst { ty: i32t, op: Op::Store(vals[0], vals[1]) });
        }

        let mut set = InstSet::default();
        let mut ref_map: HashMap<RefKey, V> = HashMap::new();
        let mut active: Vec<(u64, u32, RefKey)> = Vec::new();
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for step in 0..2_000 {
            let action = next() % 10;
            if action == 0 && !active.is_empty() && step % 37 == 0 {
                set.clear();
                ref_map.clear();
                active.clear();
                assert_eq!(set.len, 0);
            } else if action < 4 && !active.is_empty() {
                // Remove from arbitrary position to exercise backward-shift across wrap boundaries.
                let pos = (next() as usize) % active.len();
                let (hash, idx, key) = active.swap_remove(pos);
                set.remove(hash, idx);
                let removed = ref_map.remove(&key);
                assert_eq!(removed, Some(V::Inst(idx)));
                assert_eq!(set.len, ref_map.len());
            } else {
                let idx = (next() as usize % insts.len()) as u32;
                let rk = ref_key(&insts, &types, idx);
                match (set.get_or_insert(&insts, &types, idx), rk) {
                    (Lookup::Unkeyable, None) => {}
                    (Lookup::Hit(got), Some(key)) => {
                        assert_eq!(ref_map.get(&key).copied(), Some(got));
                    }
                    (Lookup::Inserted(hash), Some(key)) => {
                        assert!(ref_map.insert(key.clone(), V::Inst(idx)).is_none());
                        active.push((hash, idx, key));
                    }
                    other => panic!("InstSet/HashMap divergence at step {step}: {other:?}"),
                }
                assert_eq!(set.len, ref_map.len());
            }
        }
        // Drain everything in reverse (LIFO dominator-tree pattern).
        while let Some((hash, idx, key)) = active.pop() {
            set.remove(hash, idx);
            assert_eq!(ref_map.remove(&key), Some(V::Inst(idx)));
        }
        assert_eq!(set.len, 0);
        assert!(ref_map.is_empty());
    }

    fn build_random_module(seed: u64) -> Module {
        let mut rng = seed ^ 0x517c_c1b7_2722_0a95;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let mut m = Module::default();
        let void = m.void();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let bind_ty = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let ptr_i8 = m.ptr(i8t);
        let handle_ty = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_ret = m.named_struct("dx.types.ResRet.i32", vec![i32t, i32t, i32t, i32t, i32t]);

        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        let _main = m.function("main", main_ty, None, true);

        let f_bind_ty = m.func_ty(handle_ty, vec![i32t, bind_ty, i32t, i1t]);
        m.ptr(f_bind_ty);
        let f_bind = m.function("dx.op.createHandleFromBinding", f_bind_ty, Some(Attr::ReadNone), false);

        let f_ann_ty = m.func_ty(handle_ty, vec![i32t, handle_ty, props_ty]);
        m.ptr(f_ann_ty);
        let f_ann = m.function("dx.op.annotateHandle", f_ann_ty, Some(Attr::ReadNone), false);

        let f_load_ty = m.func_ty(res_ret, vec![i32t, handle_ty, i32t, i32t, i8t, i32t]);
        m.ptr(f_load_ty);
        let f_load = m.function("dx.op.rawBufferLoad.i32", f_load_ty, Some(Attr::ReadOnly), false);

        let f_store_ty = m.func_ty(void, vec![i32t, handle_ty, i32t, i32t, i32t, i32t, i32t, i32t, i8t, i32t]);
        m.ptr(f_store_ty);
        let f_store = m.function("dx.op.rawBufferStore.i32", f_store_ty, Some(Attr::NoUnwind), false);

        let f_bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        m.ptr(f_bin_ty);
        let f_bin = m.function("dx.op.binary.i32", f_bin_ty, Some(Attr::ReadNone), false);

        let f_wave_ty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(f_wave_ty);
        let f_wave = m.function("dx.op.waveReadLaneFirst.i32", f_wave_ty, Some(Attr::ReadOnly), false);

        // Unused function + unused constant table to exercise DEAD cleanup.
        let f_dead_ty = m.func_ty(i32t, vec![i32t]);
        m.ptr(f_dead_ty);
        let _f_dead = m.function("dx.op.unusedHelper", f_dead_ty, Some(Attr::ReadNone), false);
        let arr_ty = m.array(4, i32t);
        let c0 = m.i32(0);
        let c1 = m.i32(1);
        let c2 = m.i32(2);
        let c3 = m.i32(3);
        let tbl_init = m.aggregate(arr_ty, &[c0, c1, c2, c3]);
        let live_tbl = m.constant_global("live_tbl", tbl_init);
        let _dead_tbl = m.constant_global("dead_tbl", tbl_init);
        let lds = m.global("lds", arr_ty, 3);

        let b_entry = m.new_block();
        let b_then = m.new_block();
        let b_else = m.new_block();
        let b_join = m.new_block();
        let b_loop = m.new_block();
        let b_exit = m.new_block();

        let slot = m.i32(u32::from(SLOT_TABLES));
        let space = m.i32(ROOT_CBV_SPACE);
        let srv_cls = m.i8(0);
        let uav_cls = m.i8(1);
        let bind_srv = m.aggregate(bind_ty, &[slot, slot, space, srv_cls]);
        let bind_uav = m.aggregate(bind_ty, &[c1, c1, space, uav_cls]);
        let c11 = m.i32(11);
        let c16 = m.i32(16);
        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_load = m.i32(139);
        let op_store = m.i32(140);
        let op_bin = m.i32(40);
        let op_wave = m.i32(118);
        let b_false = m.bool(false);
        let props = m.aggregate(props_ty, &[c11, c0]);
        let h_raw = m.call(b_entry, f_bind, vec![op_bind, bind_srv, slot, b_false]);
        let h_srv = m.call(b_entry, f_ann, vec![op_ann, h_raw, props]);
        let h_uav_raw = m.call(b_entry, f_bind, vec![op_bind, bind_uav, c1, b_false]);
        let h_uav = m.call(b_entry, f_ann, vec![op_ann, h_uav_raw, props]);

        let undef = m.undef(i32t);
        let mask15 = m.i8(15);
        let four = m.i32(4);
        let mut pool: Vec<V> = vec![c0, c1, c2, c3];

        // Entry: fixed loads, ALU, branch facts (And / Cmp).
        for k in 0..8 {
            let off = m.i32(((next() % 4) as u32) * 4);
            let r = m.call(b_entry, f_load, vec![op_load, h_srv, off, undef, mask15, four]);
            let v = m.extract(b_entry, r, (k % 4) as u32);
            pool.push(v);
        }
        let cmp_a = m.cmp(b_entry, pred::IULT, pool[4], pool[5]);
        let cmp_b = m.cmp(b_entry, pred::NE, pool[6], c0);
        let cond = m.bin(b_entry, Bin::And, cmp_a, cmp_b);
        m.terminate(b_entry, Term::CondBr(cond, b_then, b_else));

        // Both branches emit redundant ALU, opposite compares, selects, casts, GEPs, loads, waves.
        let mut branch_out = [c0; 2];
        for (bi, &blk) in [b_then, b_else].iter().enumerate() {
            let mut local = pool.clone();
            for _ in 0..24 {
                let a = local[next() as usize % local.len()];
                let b = local[next() as usize % local.len()];
                let v = match next() % 8 {
                    0 => m.bin(blk, Bin::Add, a, b),
                    1 => m.bin(blk, Bin::Xor, a, b),
                    2 => m.bin(blk, Bin::And, a, b),
                    3 => {
                        let f = m.cast(blk, Cast::Bitcast, a, f32t);
                        m.cast(blk, Cast::Bitcast, f, i32t)
                    }
                    4 => {
                        let c = m.cmp(blk, pred::IUGE, pool[4], pool[5]);
                        m.select(blk, c, a, b)
                    }
                    5 => {
                        let off = m.i32(((next() % 4) as u32) * 4);
                        let r = m.call(blk, f_load, vec![op_load, h_srv, off, undef, mask15, four]);
                        m.extract(blk, r, 0)
                    }
                    6 => m.call(blk, f_bin, vec![op_bin, a, b]),
                    _ => {
                        let p = m.element(blk, live_tbl, c1);
                        m.load(blk, p)
                    }
                };
                local.push(v);
            }
            let last_v = *local.last().unwrap();
            let w1 = m.call(blk, f_wave, vec![op_wave, last_v]);
            let w2 = m.call(blk, f_wave, vec![op_wave, last_v]);
            let sum = m.bin(blk, Bin::Add, w1, w2);
            if bi == 0 && seed.is_multiple_of(2) {
                let p = m.element(blk, lds, c0);
                m.store(blk, p, sum);
            }
            branch_out[bi] = sum;
            m.terminate(blk, Term::Br(b_join));
        }

        // Duplicate phis in join block -> REUSE deduplicates them.
        let p1 = m.phi(b_join, i32t);
        let p2 = m.phi(b_join, i32t);
        m.set_phi(p1, vec![(branch_out[0], b_then), (branch_out[1], b_else)]);
        m.set_phi(p2, vec![(branch_out[1], b_else), (branch_out[0], b_then)]);
        let joined = m.bin(b_join, Bin::Add, p1, p2);
        // Constant branch on some seeds to exercise prune().
        if seed.is_multiple_of(3) {
            let always = m.bool(true);
            m.terminate(b_join, Term::CondBr(always, b_loop, b_exit));
        } else {
            m.terminate(b_join, Term::Br(b_loop));
        }

        // Loop with induction phi + invariant table read.
        let l_phi = m.phi(b_loop, i32t);
        let inv_r = m.call(b_loop, f_load, vec![op_load, h_srv, c0, undef, mask15, four]);
        let inv_v = m.extract(b_loop, inv_r, 0);
        let l_next = m.bin(b_loop, Bin::Add, l_phi, inv_v);
        let l_cmp = m.cmp(b_loop, pred::IULT, l_next, c16);
        m.set_phi(l_phi, vec![(joined, b_join), (l_next, b_loop)]);
        m.terminate(b_loop, Term::CondBr(l_cmp, b_loop, b_exit));

        let exit_phi = m.phi(b_exit, i32t);
        if seed.is_multiple_of(3) {
            m.set_phi(exit_phi, vec![(joined, b_join), (l_next, b_loop)]);
        } else {
            m.set_phi(exit_phi, vec![(l_next, b_loop)]);
        }
        m.call(
            b_exit,
            f_store,
            vec![op_store, h_uav, c0, undef, exit_phi, exit_phi, exit_phi, exit_phi, mask15, four],
        );
        m.terminate(b_exit, Term::Ret);
        m
    }

    #[test]
    fn optimise_usage_and_write_are_deterministic_across_random_modules() {
        for seed in 0..50u64 {
            let mut m1 = build_random_module(seed);
            let mut m2 = build_random_module(seed);
            m1.optimise(ALL);
            m2.optimise(ALL);
            assert_eq!(m1.usage(), m2.usage());
            m1.single_latches();
            m2.single_latches();
            let b1 = m1.write();
            let b2 = m2.write();
            assert_eq!(b1, b2, "non-deterministic output on seed {seed}");
            assert!(b1.starts_with(b"BC\xC0\xDE"));
            // Unused helper function & unused constant table must be dropped.
            assert!(!m1.funcs.iter().any(|f| f.name == "dx.op.unusedHelper"));
            assert!(!m1.globals.iter().any(|g| g.name == "dead_tbl"));
        }
    }

    #[test]
    #[ignore = "release microbenchmark"]
    fn benchmark_bitcode_opt_and_write() {
        use std::hint::black_box;
        use std::time::Instant;

        // 1) Print combined digest of 50 seeded modules (for cross-branch bit-exact checks).
        let mut digest = blake3::Hasher::new();
        for seed in 0..50u64 {
            let mut m = build_random_module(seed);
            m.optimise(ALL);
            let u = m.usage();
            m.single_latches();
            let bytes = m.write();
            digest.update(&[
                u8::from(u.wave_ops),
                u8::from(u.int64),
                u8::from(u.typed_uav_loads),
                u8::from(u.heap_views),
                u8::from(u.heap_samplers),
                u8::from(u.atomic64),
            ]);
            digest.update(&(bytes.len() as u64).to_le_bytes());
            digest.update(&bytes);
        }
        println!("50-module blake3={}", digest.finalize().to_hex());

        // 2) Benchmark building + optimising + writing 2,000 complex modules.
        let t0 = Instant::now();
        let mut total_bytes = 0usize;
        for seed in 0..2_000u64 {
            let mut m = build_random_module(seed);
            m.optimise(ALL);
            let _ = black_box(m.usage());
            m.single_latches();
            total_bytes += black_box(m.write()).len();
        }
        let elapsed_mod = t0.elapsed();

        // 3) Benchmark large single-shader lowering + opt + write (200 shaders × 400 loop steps).
        let mut big_digest = blake3::Hasher::new();
        let t1 = Instant::now();
        let mut big_bytes = 0usize;
        for k in 0..200u32 {
            let mut s = crate::emit::shader::Shader::new(false);
            s.threads = Some([64, 1, 1]);
            let b = s.entry;
            let h_srv = s.root_srv_handle(0);
            let h_uav = s.root_uav_handle(1);
            let undef = s.m.undef(s.t.i32);
            let mask = s.m.i8(15);
            let four = s.m.i32(4);
            let mut acc = s.m.i32(k);
            for step in 0..400u32 {
                let off = s.m.i32((step % 32) * 4);
                let r = s.op(b, "rawBufferLoad.i32", Attr::ReadOnly, s.t.res_ret, 139, &[h_srv, off, undef, mask, four]);
                let v0 = s.m.extract(b, r, 0);
                let v1 = s.m.extract(b, r, 1);
                let m0 = s.op(b, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[v0, v1]);
                let m1 = s.op(b, "binary.i32", Attr::ReadNone, s.t.i32, 40, &[v0, v1]);
                let sum = s.m.bin(b, Bin::Add, m0, m1);
                acc = s.m.bin(b, Bin::Xor, acc, sum);
            }
            let out_off = s.m.i32(0);
            s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140, &[h_uav, out_off, undef, acc, acc, acc, acc, mask, four]);
            s.m.terminate(b, Term::Ret);
            let dxil = black_box(s.finish());
            if k < 4 {
                big_digest.update(&dxil);
            }
            big_bytes += dxil.len();
        }
        let elapsed_big = t1.elapsed();
        println!("large-shader blake3={}", big_digest.finalize().to_hex());

        println!(
            "2000 complex modules (build+opt+usage+write): {:.2}ms ({total_bytes} bytes)",
            elapsed_mod.as_secs_f64() * 1e3
        );
        println!(
            "200 large shaders (Shader::op+opt+write+md5): {:.2}ms ({big_bytes} bytes)",
            elapsed_big.as_secs_f64() * 1e3
        );
    }

    #[test]
    fn umin_known_bound_and_narrow_raw_loads_and_licm_work_bit_exact() {
        let mut m = Module::default();
        let void = m.void();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let bind_ty = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let ptr_i8 = m.ptr(i8t);
        let handle_ty = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_ret = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);
        let cbuf_ret = m.named_struct("dx.types.CBufRet.i32", vec![i32t, i32t, i32t, i32t]);

        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        let _main = m.function("main", main_ty, None, true);

        let f_bind_ty = m.func_ty(handle_ty, vec![i32t, bind_ty, i32t, i1t]);
        m.ptr(f_bind_ty);
        let f_bind = m.function("dx.op.createHandleFromBinding", f_bind_ty, Some(Attr::ReadNone), false);

        let f_ann_ty = m.func_ty(handle_ty, vec![i32t, handle_ty, props_ty]);
        m.ptr(f_ann_ty);
        let f_ann = m.function("dx.op.annotateHandle", f_ann_ty, Some(Attr::ReadNone), false);

        let f_cb_ty = m.func_ty(cbuf_ret, vec![i32t, handle_ty, i32t]);
        m.ptr(f_cb_ty);
        let f_cb = m.function("dx.op.cbufferLoadLegacy.i32", f_cb_ty, Some(Attr::ReadOnly), false);

        let f_load_ty = m.func_ty(res_ret, vec![i32t, handle_ty, i32t, i32t, i8t, i32t]);
        m.ptr(f_load_ty);
        let f_load = m.function("dx.op.rawBufferLoad.f32", f_load_ty, Some(Attr::ReadOnly), false);

        let f_store_ty = m.func_ty(void, vec![i32t, handle_ty, i32t, i32t, f32t, f32t, f32t, f32t, i8t, i32t]);
        m.ptr(f_store_ty);
        let f_store = m.function("dx.op.rawBufferStore.f32", f_store_ty, Some(Attr::NoUnwind), false);

        let f_bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        m.ptr(f_bin_ty);
        let f_bin = m.function("dx.op.binary.i32", f_bin_ty, Some(Attr::ReadNone), false);

        let f_un_ty = m.func_ty(f32t, vec![i32t, f32t]);
        m.ptr(f_un_ty);
        let f_un = m.function("dx.op.unary.f32", f_un_ty, Some(Attr::ReadNone), false);

        let b_entry = m.new_block();
        let b_loop = m.new_block();
        let b_exit = m.new_block();

        let c0 = m.i32(0);
        let c1 = m.i32(1);
        let c2 = m.i32(2);
        let c4 = m.i32(4);
        let c5 = m.i32(5);
        let c11 = m.i32(11);
        let c13 = m.i32(13);
        let c16 = m.i32(16);
        let c_max_off = m.i32(2_147_483_584);
        let slot = m.i32(u32::from(SLOT_TABLES));
        let space = m.i32(ROOT_CBV_SPACE);
        let srv_cls = m.i8(0);
        let uav_cls = m.i8(1);
        let cbv_cls = m.i8(2);
        let b_false = m.bool(false);
        let undef = m.undef(i32t);
        let mask15 = m.i8(15);

        let bind_cb = m.aggregate(bind_ty, &[c0, c0, c0, cbv_cls]);
        let bind_tbl = m.aggregate(bind_ty, &[slot, slot, space, srv_cls]);
        let bind_uav = m.aggregate(bind_ty, &[c1, c1, space, uav_cls]);
        let props_cb = m.aggregate(props_ty, &[c13, c16]);
        let props_buf = m.aggregate(props_ty, &[c11, c0]);

        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_cb = m.i32(59);
        let op_umin = m.i32(40);
        let op_load = m.i32(139);
        let op_store = m.i32(140);
        let op_sat = m.i32(7);

        let h_cb_raw = m.call(b_entry, f_bind, vec![op_bind, bind_cb, c0, b_false]);
        let h_cb = m.call(b_entry, f_ann, vec![op_ann, h_cb_raw, props_cb]);
        let cb = m.call(b_entry, f_cb, vec![op_cb, h_cb, c0]);
        let base = m.extract(b_entry, cb, 0);
        m.terminate(b_entry, Term::Br(b_loop));

        // Inside loop: binding + redundant UMin((base >> 5) << 2, 2147483584) + SLOT_TABLES load (mask=15, only lane 0 extracted) + Saturate(legacy_mul(0.5, x))
        let iv = m.phi(b_loop, i32t);
        let h_tbl_raw = m.call(b_loop, f_bind, vec![op_bind, bind_tbl, slot, b_false]);
        let h_tbl = m.call(b_loop, f_ann, vec![op_ann, h_tbl_raw, props_buf]);
        let sh = m.bin(b_loop, Bin::LShr, base, c5);
        let byte_off = m.bin(b_loop, Bin::Shl, sh, c2);
        let clamped = m.call(b_loop, f_bin, vec![op_umin, byte_off, c_max_off]);
        let ld = m.call(b_loop, f_load, vec![op_load, h_tbl, clamped, undef, mask15, c4]);
        let val = m.extract(b_loop, ld, 0);
        // Saturate(legacy_mul(0.5, val)) -> legacy_mul select must be dropped
        let half = m.f32(0.5f32.to_bits());
        let fzero = m.f32(0);
        let prod = m.bin(b_loop, Bin::Mul, half, val);
        let is_z = m.cmp(b_loop, pred::OEQ, val, fzero);
        let leg = m.select(b_loop, is_z, fzero, prod);
        let sat = m.call(b_loop, f_un, vec![op_sat, leg]);
        let iv_next = m.bin(b_loop, Bin::Add, iv, c1);
        let cont = m.cmp(b_loop, pred::IULT, iv_next, c16);
        m.set_phi(iv, vec![(c0, b_entry), (iv_next, b_loop)]);
        m.terminate(b_loop, Term::CondBr(cont, b_loop, b_exit));

        let h_uav_raw = m.call(b_exit, f_bind, vec![op_bind, bind_uav, c1, b_false]);
        let h_uav = m.call(b_exit, f_ann, vec![op_ann, h_uav_raw, props_buf]);
        m.call(b_exit, f_store, vec![op_store, h_uav, c0, undef, sat, sat, sat, sat, mask15, c4]);
        m.terminate(b_exit, Term::Ret);

        m.optimise(ALL);

        // 1. All bindings, SLOT_TABLES load, and Saturate(0.5 * val) hoisted out of `b_loop`!
        assert!(
            !m.blocks[b_loop].body.iter().any(|&i| matches!(m.insts[i as usize].op, Op::Call(..))),
            "expected all loop-invariant calls hoisted out of b_loop"
        );
        // 2. Redundant UMin((base >> 5) << 2, 2147483584) eliminated completely!
        assert!(
            !m.funcs.iter().any(|f| f.name == "dx.op.binary.i32"),
            "expected redundant UMin call eliminated and function dropped"
        );
        // 3. Redundant legacy_mul select inside Saturate eliminated completely!
        assert!(
            !m.blocks.iter().flat_map(|b| &b.body).any(|&i| matches!(m.insts[i as usize].op, Op::Select(..))),
            "expected bit-exact Saturate(legacy_mul(0.5, val)) select eliminated"
        );
        // 4. rawBufferLoad mask narrowed from 15 -> 1 since only lane 0 is extracted!
        let load_masks: Vec<u64> = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter_map(|&i| {
                let Op::Call(f, args) = &m.insts[i as usize].op else { return None };
                (m.funcs[*f as usize].name == "dx.op.rawBufferLoad.f32")
                    .then(|| m.int_k(args[4]).map(|k| k.1))
                    .flatten()
            })
            .collect();
        assert_eq!(load_masks, vec![1], "expected rawBufferLoad mask narrowed from 15 to 1");
    }

    #[test]
    fn coalesce_raw_loads_merges_contiguous_shifted_scalars_and_respects_stores() {
        let mut m = Module::default();
        let void = m.void();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let bind_ty = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let props_ty = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let ptr_i8 = m.ptr(i8t);
        let handle_ty = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_ret = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);
        let cbuf_ret = m.named_struct("dx.types.CBufRet.i32", vec![i32t, i32t, i32t, i32t]);

        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        let _main = m.function("main", main_ty, None, true);

        let f_bind_ty = m.func_ty(handle_ty, vec![i32t, bind_ty, i32t, i1t]);
        m.ptr(f_bind_ty);
        let f_bind = m.function("dx.op.createHandleFromBinding", f_bind_ty, Some(Attr::ReadNone), false);
        let f_ann_ty = m.func_ty(handle_ty, vec![i32t, handle_ty, props_ty]);
        m.ptr(f_ann_ty);
        let f_ann = m.function("dx.op.annotateHandle", f_ann_ty, Some(Attr::ReadNone), false);
        let f_cb_ty = m.func_ty(cbuf_ret, vec![i32t, handle_ty, i32t]);
        m.ptr(f_cb_ty);
        let f_cb = m.function("dx.op.cbufferLoadLegacy.i32", f_cb_ty, Some(Attr::ReadOnly), false);
        let f_load_ty = m.func_ty(res_ret, vec![i32t, handle_ty, i32t, i32t, i8t, i32t]);
        m.ptr(f_load_ty);
        let f_load = m.function("dx.op.rawBufferLoad.f32", f_load_ty, Some(Attr::ReadOnly), false);
        let f_store_ty = m.func_ty(void, vec![i32t, handle_ty, i32t, i32t, f32t, f32t, f32t, f32t, i8t, i32t]);
        m.ptr(f_store_ty);
        let f_store = m.function("dx.op.rawBufferStore.f32", f_store_ty, Some(Attr::NoUnwind), false);
        let f_bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        m.ptr(f_bin_ty);
        let f_bin = m.function("dx.op.binary.i32", f_bin_ty, Some(Attr::ReadNone), false);

        let b0 = m.new_block();
        let c0 = m.i32(0);
        let c1 = m.i32(1);
        let c4 = m.i32(4);
        let c11 = m.i32(11);
        let c13 = m.i32(13);
        let c16 = m.i32(16);
        let c_max = m.i32(2_147_483_584);
        let b_false = m.bool(false);
        let undef = m.undef(i32t);
        let mask1 = m.i8(1);
        let mask15 = m.i8(15);
        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_cb = m.i32(59);
        let op_umin = m.i32(40);
        let op_load = m.i32(139);
        let op_store = m.i32(140);

        let space = m.i32(ROOT_CBV_SPACE);
        let srv_cls = m.i8(0);
        let uav_cls = m.i8(1);
        let cbv_cls = m.i8(2);
        let bind_cb = m.aggregate(bind_ty, &[c0, c0, c0, cbv_cls]);
        let bind_srv = m.aggregate(bind_ty, &[c0, c0, space, srv_cls]);
        let bind_uav = m.aggregate(bind_ty, &[c1, c1, space, uav_cls]);
        let props_cb = m.aggregate(props_ty, &[c13, c16]);
        let props_buf = m.aggregate(props_ty, &[c11, c0]);

        let h_cb_r = m.call(b0, f_bind, vec![op_bind, bind_cb, c0, b_false]);
        let h_cb = m.call(b0, f_ann, vec![op_ann, h_cb_r, props_cb]);
        let cb = m.call(b0, f_cb, vec![op_cb, h_cb, c0]);
        let base = m.extract(b0, cb, 0);
        let shift = m.extract(b0, cb, 1);

        let h_srv_r = m.call(b0, f_bind, vec![op_bind, bind_srv, c0, b_false]);
        let h_srv = m.call(b0, f_ann, vec![op_ann, h_srv_r, props_buf]);
        let h_uav_r = m.call(b0, f_bind, vec![op_bind, bind_uav, c1, b_false]);
        let h_uav = m.call(b0, f_ann, vec![op_ann, h_uav_r, props_buf]);

        // 4 contiguous shifted+UMin scalar loads -> must coalesce into ONE mask=15 load!
        let mut vals = Vec::new();
        for k in [0u32, 4, 8, 12] {
            let ck = m.i32(k);
            let raw = m.bin(b0, Bin::Add, base, ck);
            let biased = m.bin(b0, Bin::Add, raw, shift);
            let wrap = m.cmp(b0, pred::IULT, biased, shift);
            let sel = m.select(b0, wrap, raw, biased);
            let cl = m.call(b0, f_bin, vec![op_umin, sel, c_max]);
            let ld = m.call(b0, f_load, vec![op_load, h_srv, cl, undef, mask1, c4]);
            vals.push(m.extract(b0, ld, 0));
        }
        m.call(b0, f_store, vec![op_store, h_uav, c0, undef, vals[0], vals[1], vals[2], vals[3], mask15, c4]);
        // Load at +16 AFTER the store must NOT coalesce across the store!
        let ck16 = m.i32(16);
        let raw16 = m.bin(b0, Bin::Add, base, ck16);
        let biased16 = m.bin(b0, Bin::Add, raw16, shift);
        let wrap16 = m.cmp(b0, pred::IULT, biased16, shift);
        let sel16 = m.select(b0, wrap16, raw16, biased16);
        let cl16 = m.call(b0, f_bin, vec![op_umin, sel16, c_max]);
        let ld16 = m.call(b0, f_load, vec![op_load, h_srv, cl16, undef, mask1, c4]);
        let v16 = m.extract(b0, ld16, 0);
        m.call(b0, f_store, vec![op_store, h_uav, c16, undef, v16, v16, v16, v16, mask15, c4]);
        m.terminate(b0, Term::Ret);

        m.optimise(ALL);

        let masks: Vec<u64> = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter_map(|&i| {
                let Op::Call(f, args) = &m.insts[i as usize].op else { return None };
                (m.funcs[*f as usize].name == "dx.op.rawBufferLoad.f32")
                    .then(|| m.int_k(args[4]).map(|k| k.1))
                    .flatten()
            })
            .collect();
        assert_eq!(masks, vec![15, 1], "expected 4 contiguous loads -> 1 mask=15 and post-store load -> mask=1");
    }

    #[test]
    fn wave5d_and_wave6ab_leading_lane_trim_bitcast_fabs_and_write_free_loop_licm() {
        let mut m = Module::default();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let void = m.void();

        let ptr_i8 = m.ptr(i8t);
        let handle = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_bind = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let res_props = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let res_ret_f32 = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);
        let cb_ret_i32 = m.named_struct("dx.types.CBufRet.i32", vec![i32t, i32t, i32t, i32t]);

        let bind_ty = m.func_ty(handle, vec![i32t, res_bind, i32t, i1t]);
        let ann_ty = m.func_ty(handle, vec![i32t, handle, res_props]);
        let cb_ty = m.func_ty(cb_ret_i32, vec![i32t, handle, i32t]);
        let bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        let un_f32_ty = m.func_ty(f32t, vec![i32t, f32t]);
        let load_ty = m.func_ty(res_ret_f32, vec![i32t, handle, i32t, i32t, i8t, i32t]);
        let store_ty = m.func_ty(
            void,
            vec![i32t, handle, i32t, i32t, f32t, f32t, f32t, f32t, i8t, i32t],
        );

        let f_bind = m.function("dx.op.createHandleFromBinding", bind_ty, Some(Attr::ReadNone), false);
        let f_ann = m.function("dx.op.annotateHandle", ann_ty, Some(Attr::ReadNone), false);
        let f_cb = m.function("dx.op.cbufferLoadLegacy.i32", cb_ty, Some(Attr::ReadOnly), false);
        let f_bin = m.function("dx.op.binary.i32", bin_ty, Some(Attr::ReadNone), false);
        let f_un = m.function("dx.op.unary.f32", un_f32_ty, Some(Attr::ReadNone), false);
        let f_load = m.function("dx.op.rawBufferLoad.f32", load_ty, Some(Attr::ReadOnly), false);
        let f_store = m.function("dx.op.rawBufferStore.f32", store_ty, None, false);

        let b0 = m.new_block();
        let b_loop = m.new_block();
        let b_exit = m.new_block();

        let c0 = m.i32(0);
        let c1 = m.i32(1);
        let c4 = m.i32(4);
        let c8 = m.i32(8);
        let c11 = m.i32(11);
        let c13 = m.i32(13);
        let c16 = m.i32(16);
        let c_max = m.i32(2_147_483_584);
        let c_abs_mask = m.i32(0x7FFF_FFFF);
        let c_sign_bit = m.i32(0x8000_0000);
        let b_false = m.bool(false);
        let undef = m.undef(i32t);
        let mask15 = m.i8(15);

        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_cb = m.i32(59);
        let op_umin = m.i32(40);
        let op_fabs = m.i32(6);
        let op_load = m.i32(139);
        let op_store = m.i32(140);
        let c_space = m.i32(ROOT_CBV_SPACE);
        let cls_srv = m.i8(0);
        let cls_uav = m.i8(1);
        let cls_cbv = m.i8(2);

        let bind_cb = m.aggregate(res_bind, &[c0, c0, c0, cls_cbv]);
        let bind_srv = m.aggregate(res_bind, &[c0, c0, c_space, cls_srv]);
        let bind_uav = m.aggregate(res_bind, &[c1, c1, c_space, cls_uav]);
        let props_cb = m.aggregate(res_props, &[c13, c16]);
        let props_buf = m.aggregate(res_props, &[c11, c0]);

        let h_cb_r = m.call(b0, f_bind, vec![op_bind, bind_cb, c0, b_false]);
        let h_cb = m.call(b0, f_ann, vec![op_ann, h_cb_r, props_cb]);
        let cb = m.call(b0, f_cb, vec![op_cb, h_cb, c0]);
        let idx_in = m.extract(b0, cb, 0);
        let n_iters = m.extract(b0, cb, 1);

        let h_srv_r = m.call(b0, f_bind, vec![op_bind, bind_srv, c0, b_false]);
        let h_srv = m.call(b0, f_ann, vec![op_ann, h_srv_r, props_buf]);
        let h_uav_r = m.call(b0, f_bind, vec![op_bind, bind_uav, c1, b_false]);
        let h_uav = m.call(b0, f_ann, vec![op_ann, h_uav_r, props_buf]);

        // Wave 6A: chained add constants + double XOR cancellation + bitcast-and-bitcast -> FAbs
        let a1 = m.bin(b0, Bin::Add, idx_in, c4);
        let a2 = m.bin(b0, Bin::Add, a1, c8); // folds to idx_in + 12
        let cl = m.call(b0, f_bin, vec![op_umin, a2, c_max]);

        // Wave 5D: mask=15 load where ONLY lane 3 is extracted -> must trim to mask=1 at cl + 12!
        let ld_trim = m.call(b0, f_load, vec![op_load, h_srv, cl, undef, mask15, c16]);
        let lane3 = m.extract(b0, ld_trim, 3);
        let bits1 = m.cast(b0, Cast::Bitcast, lane3, i32t);
        let flip1 = m.bin(b0, Bin::Xor, bits1, c_sign_bit);
        let flip2 = m.bin(b0, Bin::Xor, flip1, c_sign_bit); // cancels back to bits1
        let masked = m.bin(b0, Bin::And, flip2, c_abs_mask);
        let abs1 = m.cast(b0, Cast::Bitcast, masked, f32t); // becomes FAbs(lane3)
        let abs2 = m.call(b0, f_un, vec![op_fabs, abs1]); // redundant FAbs(FAbs) -> abs1
        m.terminate(b0, Term::Br(b_loop));

        // Write-free loop reading invariant SRV at offset 16 (shader stores AFTER the loop!)
        let phi_i = m.phi(b_loop, i32t);
        let phi_acc = m.phi(b_loop, f32t);
        let ld_inv = m.call(b_loop, f_load, vec![op_load, h_srv, c16, undef, mask15, c16]);
        let v_inv = m.extract(b_loop, ld_inv, 2); // ONLY lane 2 extracted -> mask=1 at offset 24!
        let acc_next = m.bin(b_loop, Bin::Add, phi_acc, v_inv);
        let i_next = m.bin(b_loop, Bin::Add, phi_i, c1);
        let cond = m.cmp(b_loop, pred::IULT, i_next, n_iters);
        m.set_phi(phi_i, vec![(c0, b0), (i_next, b_loop)]);
        m.set_phi(phi_acc, vec![(abs2, b0), (acc_next, b_loop)]);
        m.terminate(b_loop, Term::CondBr(cond, b_loop, b_exit));

        // Store AFTER the loop -> makes `stores_to_buffers() == true` globally!
        m.call(
            b_exit,
            f_store,
            vec![op_store, h_uav, c0, undef, acc_next, acc_next, acc_next, acc_next, mask15, c4],
        );
        m.terminate(b_exit, Term::Ret);

        m.optimise(ALL);

        // 1) Verify write-free loop LICM hoisted `ld_inv` OUT of `b_loop`!
        let loads_in_loop = m.blocks[b_loop]
            .body
            .iter()
            .filter(|&&i| {
                matches!(
                    &m.insts[i as usize].op,
                    Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.rawBufferLoad.f32"
                )
            })
            .count();
        assert_eq!(loads_in_loop, 0, "write-free loop invariant rawBufferLoad must be hoisted out of loop");

        // 2) Verify Wave 5D trimmed BOTH mask=15 loads (lane 3 & lane 2) to mask=1!
        let load_masks_and_offs: Vec<(u64, Option<u64>)> = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter_map(|&i| {
                let Op::Call(f, args) = &m.insts[i as usize].op else { return None };
                (m.funcs[*f as usize].name == "dx.op.rawBufferLoad.f32").then(|| {
                    (m.int_k(args[4]).unwrap().1, m.int_k(args[2]).map(|k| k.1))
                })
            })
            .collect();
        assert_eq!(load_masks_and_offs.len(), 2);
        assert!(load_masks_and_offs.iter().all(|&(mask, _)| mask == 1), "both leading-dead loads must narrow to mask=1: {load_masks_and_offs:?}");
        assert!(load_masks_and_offs.iter().any(|&(_, off)| off == Some(24)), "constant offset 16 + lane 2*4 must become 24: {load_masks_and_offs:?}");

        // 3) Verify Wave 6A eliminated double XOR and collapsed bitcast+and+bitcast+FAbs into ONE FAbs!
        let fabs_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| {
                matches!(
                    &m.insts[i as usize].op,
                    Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.unary.f32" && m.int_k(args[0]) == Some((32, 6))
                )
            })
            .count();
        let xor_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Bin(Bin::Xor, _, _)))
            .count();
        assert_eq!(fabs_count, 1, "bitcast+and+bitcast+FAbs should collapse into 1 FAbs");
        assert_eq!(xor_count, 0, "double sign-bit XOR should cancel completely");
    }

    #[test]
    fn wave7_saturate_fusion_and_select_flip_work_bit_exact() {
        let mut m = Module::default();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let void = m.void();

        let ptr_i8 = m.ptr(i8t);
        let handle = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_bind = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let res_props = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let cb_ret_f32 = m.named_struct("dx.types.CBufRet.f32", vec![f32t, f32t, f32t, f32t]);

        let bind_ty = m.func_ty(handle, vec![i32t, res_bind, i32t, i1t]);
        let ann_ty = m.func_ty(handle, vec![i32t, handle, res_props]);
        let cb_ty = m.func_ty(cb_ret_f32, vec![i32t, handle, i32t]);
        let un_f32_ty = m.func_ty(f32t, vec![i32t, f32t]);
        let bin_f32_ty = m.func_ty(f32t, vec![i32t, f32t, f32t]);
        let store_ty = m.func_ty(
            void,
            vec![i32t, handle, i32t, i32t, f32t, f32t, f32t, f32t, i8t, i32t],
        );

        let f_bind = m.function("dx.op.createHandleFromBinding", bind_ty, Some(Attr::ReadNone), false);
        let f_ann = m.function("dx.op.annotateHandle", ann_ty, Some(Attr::ReadNone), false);
        let f_cb = m.function("dx.op.cbufferLoadLegacy.f32", cb_ty, Some(Attr::ReadOnly), false);
        let f_un = m.function("dx.op.unary.f32", un_f32_ty, Some(Attr::ReadNone), false);
        let f_bin = m.function("dx.op.binary.f32", bin_f32_ty, Some(Attr::ReadNone), false);
        let f_store = m.function("dx.op.rawBufferStore.f32", store_ty, None, false);

        let b0 = m.new_block();
        let c0 = m.i32(0);
        let c1 = m.i32(1);
        let c4 = m.i32(4);
        let c11 = m.i32(11);
        let c13 = m.i32(13);
        let c16 = m.i32(16);
        let f0 = m.f32(0.0f32.to_bits());
        let f1 = m.f32(1.0f32.to_bits());
        let b_false = m.bool(false);
        let b_true = m.bool(true);
        let undef = m.undef(i32t);
        let mask15 = m.i8(15);

        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_cb = m.i32(59);
        let op_fmax = m.i32(35);
        let op_fmin = m.i32(36);
        let op_sat = m.i32(7);
        let op_store = m.i32(140);

        let cls_cbv = m.i8(2);
        let bind_cb = m.aggregate(res_bind, &[c0, c0, c0, cls_cbv]);
        let c_space = m.i32(ROOT_CBV_SPACE);
        let cls_uav = m.i8(1);
        let bind_uav = m.aggregate(res_bind, &[c1, c1, c_space, cls_uav]);
        let props_cb = m.aggregate(res_props, &[c13, c16]);
        let props_buf = m.aggregate(res_props, &[c11, c0]);

        let h_cb_r = m.call(b0, f_bind, vec![op_bind, bind_cb, c0, b_false]);
        let h_cb = m.call(b0, f_ann, vec![op_ann, h_cb_r, props_cb]);
        let cb = m.call(b0, f_cb, vec![op_cb, h_cb, c0]);
        let x = m.extract(b0, cb, 0);
        let y = m.extract(b0, cb, 1);

        let h_uav_r = m.call(b0, f_bind, vec![op_bind, bind_uav, c1, b_false]);
        let h_uav = m.call(b0, f_ann, vec![op_ann, h_uav_r, props_buf]);

        // Wave 7A: FMin(1.0, FMax(0.0, x)) -> Saturate(x), then Saturate(Saturate(x)) -> Saturate(x)!
        let mx = m.call(b0, f_bin, vec![op_fmax, x, f0]);
        let mn = m.call(b0, f_bin, vec![op_fmin, f1, mx]);
        let sat2 = m.call(b0, f_un, vec![op_sat, mn]);

        // Wave 7B: select(xor(cond, true), x, y) -> select(cond, y, x) + icmp ne (select c, 1, 0), 0 -> c
        let cond = m.cmp(b0, pred::OGT, x, y);
        let c_i32 = m.select(b0, cond, c1, c0);
        let cond_again = m.cmp(b0, pred::NE, c_i32, c0);
        let inv = m.bin(b0, Bin::Xor, cond_again, b_true);
        let picked = m.select(b0, inv, x, y);

        m.call(b0, f_store, vec![op_store, h_uav, c0, undef, sat2, picked, sat2, picked, mask15, c4]);
        m.terminate(b0, Term::Ret);

        m.optimise(ALL);

        let fminmax_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| {
                matches!(
                    &m.insts[i as usize].op,
                    Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.binary.f32"
                )
            })
            .count();
        let sat_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| {
                matches!(
                    &m.insts[i as usize].op,
                    Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.unary.f32" && m.int_k(args[0]) == Some((32, 7))
                )
            })
            .count();
        let xor_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Bin(Bin::Xor, _, _)))
            .count();
        assert_eq!(fminmax_count, 0, "FMin(1.0, FMax(0.0, x)) must fuse completely into Saturate(x)");
        assert_eq!(sat_count, 1, "Saturate(FMin(1.0, FMax(0.0, x))) must collapse to 1 Saturate(x)");
        assert_eq!(xor_count, 0, "select(xor(c, true), x, y) must flip arms and drop xor");
    }

    #[test]
    fn wave8_fmad_fusion_sign_bit_cmp_and_smoothstep_legacy_mul_elision() {
        let mut m = Module::default();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let void = m.void();

        let ptr_i8 = m.ptr(i8t);
        let handle = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_bind = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let res_props = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let cb_ret_f32 = m.named_struct("dx.types.CBufRet.f32", vec![f32t, f32t, f32t, f32t]);

        let bind_ty = m.func_ty(handle, vec![i32t, res_bind, i32t, i1t]);
        let ann_ty = m.func_ty(handle, vec![i32t, handle, res_props]);
        let cb_ty = m.func_ty(cb_ret_f32, vec![i32t, handle, i32t]);
        let un_f32_ty = m.func_ty(f32t, vec![i32t, f32t]);
        let ter_f32_ty = m.func_ty(f32t, vec![i32t, f32t, f32t, f32t]);
        let f32_to_f16_ty = m.func_ty(i32t, vec![i32t, f32t]);
        let store_ty = m.func_ty(
            void,
            vec![i32t, handle, i32t, i32t, f32t, f32t, f32t, f32t, i8t, i32t],
        );

        let f_bind = m.function("dx.op.createHandleFromBinding", bind_ty, Some(Attr::ReadNone), false);
        let f_ann = m.function("dx.op.annotateHandle", ann_ty, Some(Attr::ReadNone), false);
        let f_cb = m.function("dx.op.cbufferLoadLegacy.f32", cb_ty, Some(Attr::ReadOnly), false);
        let f_un = m.function("dx.op.unary.f32", un_f32_ty, Some(Attr::ReadNone), false);
        let f_ter = m.function("dx.op.tertiary.f32", ter_f32_ty, Some(Attr::ReadNone), false);
        let f_f16 = m.function("dx.op.legacyF32ToF16", f32_to_f16_ty, Some(Attr::ReadNone), false);
        let f_store = m.function("dx.op.rawBufferStore.f32", store_ty, None, false);

        let b0 = m.new_block();
        let c0 = m.i32(0);
        let c1 = m.i32(1);
        let c4 = m.i32(4);
        let c11 = m.i32(11);
        let c13 = m.i32(13);
        let c16 = m.i32(16);
        let c31 = m.i32(31);
        let c_ffff = m.i32(0xFFFF);
        let f0 = m.f32(0.0f32.to_bits());
        let f_m2 = m.f32((-2.0f32).to_bits());
        let f_3 = m.f32(3.0f32.to_bits());
        let b_false = m.bool(false);
        let undef = m.undef(i32t);
        let mask15 = m.i8(15);

        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_cb = m.i32(59);
        let op_sat = m.i32(7);
        let op_f16 = m.i32(130);
        let op_store = m.i32(140);
        let cls_cbv = m.i8(2);
        let cls_uav = m.i8(1);
        let c_space = m.i32(ROOT_CBV_SPACE);

        let bind_cb = m.aggregate(res_bind, &[c0, c0, c0, cls_cbv]);
        let bind_uav = m.aggregate(res_bind, &[c1, c1, c_space, cls_uav]);
        let props_cb = m.aggregate(res_props, &[c13, c16]);
        let props_buf = m.aggregate(res_props, &[c11, c0]);

        let h_cb_r = m.call(b0, f_bind, vec![op_bind, bind_cb, c0, b_false]);
        let h_cb = m.call(b0, f_ann, vec![op_ann, h_cb_r, props_cb]);
        let cb = m.call(b0, f_cb, vec![op_cb, h_cb, c0]);
        let x = m.extract(b0, cb, 0);
        let y = m.extract(b0, cb, 1);

        let h_uav_r = m.call(b0, f_bind, vec![op_bind, bind_uav, c1, b_false]);
        let h_uav = m.call(b0, f_ann, vec![op_ann, h_uav_r, props_buf]);

        // Wave 8C: smoothstep `-2.0 * sat(x) + 3.0` fuses to FMad AND kills v_mul_legacy_f32 guard!
        let s = m.call(b0, f_un, vec![op_sat, x]);
        let s2 = m.bin(b0, Bin::Mul, s, s);
        let m2s = m.bin(b0, Bin::Mul, f_m2, s);
        let poly = m.bin(b0, Bin::Add, m2s, f_3); // fuses -> FMad(-2.0, s, 3.0) in [1.0, 3.0]
        let prod = m.bin(b0, Bin::Mul, s2, poly);
        let z1 = m.cmp(b0, pred::OEQ, s2, f0);
        let z2 = m.cmp(b0, pred::OEQ, poly, f0); // folds -> false!
        let z = m.bin(b0, Bin::Or, z1, z2);
        let smooth = m.select(b0, z, f0, prod); // elided -> prod!

        // Wave 8A: legacyF32ToF16 + redundant `& 0xFFFF` drops `& 0xFFFF`!
        let h16 = m.call(b0, f_f16, vec![op_f16, smooth]);
        let h16_m = m.bin(b0, Bin::And, h16, c_ffff);
        let h16_f = m.cast(b0, Cast::Bitcast, h16_m, f32t);

        // Wave 8B: `icmp ne (lshr y_bits, 31), 0` -> `icmp slt y_bits, 0` (drops `lshr`)!
        let yb = m.cast(b0, Cast::Bitcast, y, i32t);
        let sh = m.bin(b0, Bin::LShr, yb, c31);
        let neg = m.cmp(b0, pred::NE, sh, c0);
        let chosen = m.select(b0, neg, smooth, h16_f);

        // Keep `f_ter` declared in module so FMad fusion can emit it.
        let _keep = f_ter;
        m.call(b0, f_store, vec![op_store, h_uav, c0, undef, chosen, chosen, chosen, chosen, mask15, c4]);
        m.terminate(b0, Term::Ret);

        m.optimise(ALL);

        let fmad_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| {
                matches!(
                    &m.insts[i as usize].op,
                    Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.tertiary.f32" && m.int_k(args[0]) == Some((32, 46))
                )
            })
            .count();
        let lshr_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Bin(Bin::LShr, _, _)))
            .count();
        let and_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Bin(Bin::And, _, _)))
            .count();
        let sel_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Select(..)))
            .count();
        assert_eq!(fmad_count, 1, "FAdd(FMul(-2.0, s), 3.0) must fuse into FMad");
        assert_eq!(lshr_count, 0, "icmp ne (lshr x, 31), 0 must collapse to icmp slt x, 0");
        assert_eq!(and_count, 0, "legacyF32ToF16 & 0xFFFF must be elided via max_u32");
        assert_eq!(sel_count, 1, "smoothstep legacy_mul select must be elided (leaving only sign select)");
    }

    #[test]
    fn wave9_sign_of_zero_blind_legacy_mul_elision_and_fmad_fusion() {
        let mut m = Module::default();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let void = m.void();

        let ptr_i8 = m.ptr(i8t);
        let handle = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_bind = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let res_props = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let cb_ret_f32 = m.named_struct("dx.types.CBufRet.f32", vec![f32t, f32t, f32t, f32t]);

        let bind_ty = m.func_ty(handle, vec![i32t, res_bind, i32t, i1t]);
        let ann_ty = m.func_ty(handle, vec![i32t, handle, res_props]);
        let cb_ty = m.func_ty(cb_ret_f32, vec![i32t, handle, i32t]);
        let store_out_ty = m.func_ty(void, vec![i32t, i32t, i32t, i8t, f32t]);
        let store_uav_ty = m.func_ty(
            void,
            vec![i32t, handle, i32t, i32t, i32t, i32t, i32t, i32t, i8t, i32t],
        );

        let f_bind = m.function("dx.op.createHandleFromBinding", bind_ty, Some(Attr::ReadNone), false);
        let f_ann = m.function("dx.op.annotateHandle", ann_ty, Some(Attr::ReadNone), false);
        let f_cb = m.function("dx.op.cbufferLoadLegacy.f32", cb_ty, Some(Attr::ReadOnly), false);
        let f_out = m.function("dx.op.storeOutput.f32", store_out_ty, None, false);
        let f_uav = m.function("dx.op.rawBufferStore.i32", store_uav_ty, None, false);

        let b0 = m.new_block();
        let c0 = m.i32(0);
        let c1 = m.i32(1);
        let c4 = m.i32(4);
        let c11 = m.i32(11);
        let c13 = m.i32(13);
        let c16 = m.i32(16);
        let f0 = m.f32(0.0f32.to_bits());
        let f_m2 = m.f32((-2.0f32).to_bits());
        let f_3 = m.f32(3.0f32.to_bits());
        let b_false = m.bool(false);
        let undef = m.undef(i32t);
        let col0 = m.i8(0);
        let mask15 = m.i8(15);

        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_cb = m.i32(59);
        let op_out = m.i32(5);
        let op_store = m.i32(140);
        let cls_cbv = m.i8(2);
        let cls_uav = m.i8(1);
        let c_space = m.i32(ROOT_CBV_SPACE);

        let bind_cb = m.aggregate(res_bind, &[c0, c0, c0, cls_cbv]);
        let bind_uav = m.aggregate(res_bind, &[c1, c1, c_space, cls_uav]);
        let props_cb = m.aggregate(res_props, &[c13, c16]);
        let props_buf = m.aggregate(res_props, &[c11, c0]);

        let h_cb_r = m.call(b0, f_bind, vec![op_bind, bind_cb, c0, b_false]);
        let h_cb = m.call(b0, f_ann, vec![op_ann, h_cb_r, props_cb]);
        let cb = m.call(b0, f_cb, vec![op_cb, h_cb, c0]);
        let x = m.extract(b0, cb, 0);
        let y = m.extract(b0, cb, 1);

        let h_uav_r = m.call(b0, f_bind, vec![op_bind, bind_uav, c1, b_false]);
        let h_uav = m.call(b0, f_ann, vec![op_ann, h_uav_r, props_buf]);

        // Case 1 (SAFE): `select(oeq(x, 0.0), +0.0, x * -2.0) + 3.0` -> storeOutput.f32.
        // Even though `x` is arbitrary (may be NaN/Inf/-0.0) and `-2.0` is negative,
        // `storeOutput.f32` is sign-of-zero-blind -> select elided AND fused into FMad
        // (even though `dx.op.tertiary.f32` was NOT initially declared!).
        let m1 = m.bin(b0, Bin::Mul, x, f_m2);
        let z1 = m.cmp(b0, pred::OEQ, x, f0);
        let s1 = m.select(b0, z1, f0, m1);
        let a1 = m.bin(b0, Bin::Add, s1, f_3);
        m.call(b0, f_out, vec![op_out, c0, c0, col0, a1]);

        // Case 2 (SENSITIVE): `select(oeq(y, 0.0), +0.0, y * -2.0)` -> bitcast to i32 -> store.
        // Bitcast observes `-0.0` (0x80000000) vs `+0.0` (0x00000000) -> MUST NOT be elided!
        let m2 = m.bin(b0, Bin::Mul, y, f_m2);
        let z2 = m.cmp(b0, pred::OEQ, y, f0);
        let s2 = m.select(b0, z2, f0, m2);
        let bits = m.cast(b0, Cast::Bitcast, s2, i32t);
        m.call(b0, f_uav, vec![op_store, h_uav, c0, undef, bits, bits, bits, bits, mask15, c4]);
        m.terminate(b0, Term::Ret);

        m.optimise(ALL);

        let fmad_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| {
                matches!(
                    &m.insts[i as usize].op,
                    Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.tertiary.f32" && m.int_k(args[0]) == Some((32, 46))
                )
            })
            .count();
        let sel_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Select(..)))
            .count();
        assert_eq!(fmad_count, 1, "sign-of-zero-blind legacy_mul + fadd must elide select and auto-declare/fuse FMad");
        assert_eq!(sel_count, 1, "bitcast-consumed legacy_mul select MUST be preserved (bit-exact ±0.0)");
    }

    #[test]
    fn wave10_saturate_legacy_mul_fmax_soz_select_i1_and_zext_shift() {
        let mut m = Module::default();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let void = m.void();

        let ptr_i8 = m.ptr(i8t);
        let handle = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_bind = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let res_props = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let cb_ret_f32 = m.named_struct("dx.types.CBufRet.f32", vec![f32t, f32t, f32t, f32t]);

        let bind_ty = m.func_ty(handle, vec![i32t, res_bind, i32t, i1t]);
        let ann_ty = m.func_ty(handle, vec![i32t, handle, res_props]);
        let cb_ty = m.func_ty(cb_ret_f32, vec![i32t, handle, i32t]);
        let un_f32_ty = m.func_ty(f32t, vec![i32t, f32t]);
        let bin_f32_ty = m.func_ty(f32t, vec![i32t, f32t, f32t]);
        let store_out_ty = m.func_ty(void, vec![i32t, i32t, i32t, i8t, f32t]);

        let f_bind = m.function("dx.op.createHandleFromBinding", bind_ty, Some(Attr::ReadNone), false);
        let f_ann = m.function("dx.op.annotateHandle", ann_ty, Some(Attr::ReadNone), false);
        let f_cb = m.function("dx.op.cbufferLoadLegacy.f32", cb_ty, Some(Attr::ReadOnly), false);
        let f_un = m.function("dx.op.unary.f32", un_f32_ty, Some(Attr::ReadNone), false);
        let f_bin = m.function("dx.op.binary.f32", bin_f32_ty, Some(Attr::ReadNone), false);
        let f_out = m.function("dx.op.storeOutput.f32", store_out_ty, None, false);

        let b0 = m.new_block();
        let c0 = m.i32(0);
        let c13 = m.i32(13);
        let c16 = m.i32(16);
        let c24 = m.i32(24);
        let c_mag = m.i32(0x7FFF_FFFF);
        let f0 = m.f32(0.0f32.to_bits());
        let f1 = m.f32(1.0f32.to_bits());
        let b_false = m.bool(false);
        let b_true = m.bool(true);
        let col0 = m.i8(0);
        let col1 = m.i8(1);
        let col2 = m.i8(2);

        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_cb = m.i32(59);
        let op_sat = m.i32(7);
        let op_fmax = m.i32(35);
        let op_out = m.i32(5);
        let cls_cbv = m.i8(2);

        let bind_cb = m.aggregate(res_bind, &[c0, c0, c0, cls_cbv]);
        let props_cb = m.aggregate(res_props, &[c13, c16]);
        let h_cb_r = m.call(b0, f_bind, vec![op_bind, bind_cb, c0, b_false]);
        let h_cb = m.call(b0, f_ann, vec![op_ann, h_cb_r, props_cb]);
        let cb = m.call(b0, f_cb, vec![op_cb, h_cb, c0]);
        let x = m.extract(b0, cb, 0);
        let y = m.extract(b0, cb, 1);

        // 1) Saturate(v_mul_legacy_f32(x, 1.0 / y)): even though `1.0 / y` may be ±Inf,
        //    Saturate(NaN) == +0.0 so the entire legacy_mul guard vanishes!
        let rcp = m.bin(b0, Bin::SDiv, f1, y);
        let prod = m.bin(b0, Bin::Mul, x, rcp);
        let zx = m.cmp(b0, pred::OEQ, x, f0);
        let zr = m.cmp(b0, pred::OEQ, rcp, f0);
        let zo = m.bin(b0, Bin::Or, zx, zr);
        let leg = m.select(b0, zo, f0, prod);
        let sat = m.call(b0, f_un, vec![op_sat, leg]);
        m.call(b0, f_out, vec![op_out, c0, c0, col0, sat]);

        // 2) Sign-of-zero-blind `v_max_f32(x, y)` 10-inst signed-zero guard -> elided to raw FMax!
        let fmx = m.call(b0, f_bin, vec![op_fmax, x, y]);
        let ix = m.cast(b0, Cast::Bitcast, x, i32t);
        let iy = m.cast(b0, Cast::Bitcast, y, i32t);
        let e1 = m.bin(b0, Bin::Or, ix, iy);
        let e2 = m.bin(b0, Bin::And, e1, c_mag);
        let zs = m.cmp(b0, pred::EQ, e2, c0);
        let sg = m.bin(b0, Bin::And, ix, iy);
        let sf_v = m.cast(b0, Cast::Bitcast, sg, f32t);
        let fmx_g = m.select(b0, zs, sf_v, fmx);
        m.call(b0, f_out, vec![op_out, c0, c0, col1, fmx_g]);

        // 3) `lshr(shl(ix, 24), 24)` -> `and(ix, 255)` AND `select(c, false, true)` -> `xor(c, true)`!
        let shl = m.bin(b0, Bin::Shl, ix, c24);
        let shr = m.bin(b0, Bin::LShr, shl, c24);
        let c1 = m.i32(1);
        let is_one = m.cmp(b0, pred::EQ, shr, c1);
        let inv = m.select(b0, is_one, b_false, b_true);
        let pick = m.select(b0, inv, x, y);
        m.call(b0, f_out, vec![op_out, c0, c0, col2, pick]);
        m.terminate(b0, Term::Ret);

        m.optimise(ALL);

        let sel_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Select(..)))
            .count();
        let shl_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Bin(Bin::Shl, _, _)))
            .count();
        let oeq_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Cmp(pred::OEQ, _, _)))
            .count();
        assert_eq!(oeq_count, 0, "Saturate(v_mul_legacy_f32) must drop fcmp oeq guards even for fdiv/Inf");
        assert_eq!(shl_count, 0, "lshr(shl(x, 24), 24) must fold to and(x, 255) and drop shl");
        assert_eq!(sel_count, 1, "only the final `select(is_one, y, x)` should remain (legacy_mul, FMax guard, and i1 not-select all elided)");
    }

    #[test]
    fn wave11_slot_shifts_bounds_and_unsigned_add_wrap_elision() {
        let mut m = Module::default();
        let i1t = m.int(1);
        let i8t = m.int(8);
        let i32t = m.int(32);
        let f32t = m.float();
        let void = m.void();

        let ptr_i8 = m.ptr(i8t);
        let handle = m.named_struct("dx.types.Handle", vec![ptr_i8]);
        let res_bind = m.named_struct("dx.types.ResBind", vec![i32t, i32t, i32t, i8t]);
        let res_props = m.named_struct("dx.types.ResourceProperties", vec![i32t, i32t]);
        let res_ret_f32 = m.named_struct("dx.types.ResRet.f32", vec![f32t, f32t, f32t, f32t, i32t]);

        let bind_ty = m.func_ty(handle, vec![i32t, res_bind, i32t, i1t]);
        let ann_ty = m.func_ty(handle, vec![i32t, handle, res_props]);
        let load_ty = m.func_ty(res_ret_f32, vec![i32t, handle, i32t, i32t, i8t, i32t]);
        let bin_i32_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        let store_out_ty = m.func_ty(void, vec![i32t, i32t, i32t, i8t, f32t]);

        let f_bind = m.function("dx.op.createHandleFromBinding", bind_ty, Some(Attr::ReadNone), false);
        let f_ann = m.function("dx.op.annotateHandle", ann_ty, Some(Attr::ReadNone), false);
        let f_load = m.function("dx.op.rawBufferLoad.f32", load_ty, Some(Attr::ReadOnly), false);
        let f_bin = m.function("dx.op.binary.i32", bin_i32_ty, Some(Attr::ReadNone), false);
        let f_out = m.function("dx.op.storeOutput.f32", store_out_ty, None, false);

        let b0 = m.new_block();
        let c0 = m.i32(0);
        let c4 = m.i32(4);
        let c11 = m.i32(11);
        let c20 = m.i32(20);
        let c_max_off = m.i32(0x7FFF_FFC0);
        let slot_sh = m.i32(u32::from(SLOT_SHIFTS));
        let slot_dat = m.i32(5);
        let space = m.i32(ROOT_CBV_SPACE);
        let srv_cls = m.i8(0);
        let b_false = m.bool(false);
        let undef = m.undef(i32t);
        let mask1 = m.i8(1);
        let col0 = m.i8(0);

        let op_bind = m.i32(217);
        let op_ann = m.i32(216);
        let op_load = m.i32(139);
        let op_umin = m.i32(40);
        let op_out = m.i32(5);

        let bind_sh = m.aggregate(res_bind, &[slot_sh, slot_sh, space, srv_cls]);
        let bind_dat = m.aggregate(res_bind, &[slot_dat, slot_dat, c0, srv_cls]);
        let props_buf = m.aggregate(res_props, &[c11, c0]);

        let h_sh_r = m.call(b0, f_bind, vec![op_bind, bind_sh, slot_sh, b_false]);
        let h_sh = m.call(b0, f_ann, vec![op_ann, h_sh_r, props_buf]);
        let ld_sh = m.call(b0, f_load, vec![op_load, h_sh, c0, undef, mask1, c4]);
        let sh_f = m.extract(b0, ld_sh, 0);
        let shift = m.cast(b0, Cast::Bitcast, sh_f, i32t);

        // `shifted(20, shift)` + `UMin(_, 0x7FFF_FFC0)` must eliminate BOTH the
        // `icmp ult` + `select` wrap guard AND the trailing `UMin` clamp!
        let biased = m.bin(b0, Bin::Add, c20, shift);
        let wrapped = m.cmp(b0, pred::IULT, biased, shift);
        let safe_off = m.select(b0, wrapped, c20, biased);
        let clamped = m.call(b0, f_bin, vec![op_umin, safe_off, c_max_off]);

        let h_dat_r = m.call(b0, f_bind, vec![op_bind, bind_dat, slot_dat, b_false]);
        let h_dat = m.call(b0, f_ann, vec![op_ann, h_dat_r, props_buf]);
        let ld_dat = m.call(b0, f_load, vec![op_load, h_dat, clamped, undef, mask1, c4]);
        let val = m.extract(b0, ld_dat, 0);
        m.call(b0, f_out, vec![op_out, c0, c0, col0, val]);
        m.terminate(b0, Term::Ret);

        m.optimise(ALL);

        let sel_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| matches!(m.insts[i as usize].op, Op::Select(..)))
            .count();
        let umin_count = m
            .blocks
            .iter()
            .flat_map(|b| &b.body)
            .filter(|&&i| {
                matches!(
                    &m.insts[i as usize].op,
                    Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.binary.i32"
                )
            })
            .count();
        assert_eq!(sel_count, 0, "SLOT_SHIFTS <= 0x80 must prove add(20, shift) never wraps and drop select");
        assert_eq!(umin_count, 0, "20 + 0x80 <= 0x7FFF_FFC0 must drop trailing UMin clamp");
    }
}
