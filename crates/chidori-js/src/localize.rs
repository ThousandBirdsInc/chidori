//! Cells→locals localization pass (the §3.2 item of
//! `docs/js-performance-roadmap.md`).
//!
//! The binding model compiles **every** source binding as a heap cell
//! (`Rc<RefCell<Value>>`) so that closure capture is always correct. But most
//! bindings are never captured: loop counters, temporaries, parameters of
//! leaf functions. For those, the cell buys nothing and costs a pool
//! round-trip per call plus `Rc`-deref + `RefCell`-borrow on every access.
//!
//! This pass runs once per function at compile finish (before op fusion) and
//! rewrites accesses to provably-uncaptured cells into `frame.locals` slots
//! (a flat, pooled `Vec<Value>`):
//!
//! - `LoadCell(i)`          → `LoadLocal(l)`      (same TDZ check)
//! - `StoreCell(i)`         → `StoreLocal(l)`
//! - `StoreCellChecked(i)`  → `StoreLocalChecked(l)`
//! - `InitCell(i)`          → `StoreLocal(l)`     (fresh-`Rc` identity is
//!   unobservable when nothing can capture the binding)
//! - `InitCellTdz(i)`       → `InitLocalTdz(l)`
//!
//! ## Why this never changes behavior
//!
//! A cell index is **protected** (stays a cell, at its ORIGINAL index) when
//! anything could observe cell identity or reach the binding from outside
//! this frame:
//!
//! - it is captured by a nested function (some direct child proto lists it as
//!   `UpvalueSource::ParentCell`) — grandchildren capture transitively
//!   through the child's own upvalue list, so direct children are exhaustive;
//! - it is in `stable_cells` (module top-level bindings pre-wired by the
//!   linker; a derived constructor's `%this` watched by [[Construct]]);
//! - it is `this_cell` or a mapped-`arguments` parameter alias;
//! - it is the operand of `BindThisCell` (`super()` writes `%this` in place).
//!
//! Because protected cells keep their original indices, child protos'
//! `ParentCell` references stay valid with **no child patching**; the
//! localized indices simply become dummy slots in the frame's cell vec
//! (filled with one shared placeholder `Rc`, never accessed).
//!
//! The whole function **bails** (nothing is localized) when any binding
//! could be resolved dynamically at runtime — direct `eval` (its scope
//! descriptors address cells by index), `with` (the `*Name`/`*Base` ops
//! carry `Load/StoreCell` fallbacks), or an `arguments` object (parameter
//! aliasing). Bailing preserves the status quo exactly.
//!
//! Localized bindings whose live ranges never overlap then share a slot
//! ([`share_slots`]), so the local file — and the register file built on
//! it — holds no more slots than the function keeps values at once.
//!
//! Determinism: this is a compile-time-only rewrite; for a given source it
//! always produces the same bytecode, and the runtime semantics of every
//! rewritten op are identical to the original (same values, same TDZ
//! ReferenceErrors, same coercion order). The `tests/localize.rs`
//! differential corpus asserts localize-on ≡ localize-off observable
//! behavior; Test262 and the replay byte-identity suite gate it end to end.

use crate::bytecode::{Const, Op, UpvalueSource};

pub struct Localized {
    pub code: Vec<Op>,
    pub num_locals: u32,
    /// Per original cell index: `true` when the index was rewritten to a
    /// local (its cell-vec slot is a never-read placeholder).
    pub localized: Box<[bool]>,
    /// One past the highest local slot the code may read before writing it
    /// (from the function's entry, on some path): the slots a frame must
    /// hold `undefined` in when the body starts. Every slot at or above it
    /// is written before it is read. `num_locals` when not worked out.
    pub entry_init: u32,
    /// The slots below `entry_init` the code may read before writing them,
    /// one bit each, when `entry_init` is at most 64 (it writes the others
    /// first); every bit below `entry_init` otherwise.
    pub entry_mask: u64,
}

/// Every bit below `n` (all 64 from 64 up).
pub fn low_bits(n: u32) -> u64 {
    if n >= 64 {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

fn bail(code: Vec<Op>, num_cells: u32) -> Localized {
    Localized {
        code,
        entry_init: 0,
        entry_mask: 0,
        num_locals: 0,
        localized: vec![false; num_cells as usize].into_boxed_slice(),
    }
}

/// `true` for ops that can resolve a binding dynamically (or carry a nested
/// static fallback op) — presence of any means the function must keep every
/// binding as a cell.
fn is_dynamic_resolution(op: &Op) -> bool {
    matches!(
        op,
        Op::LoadName { .. }
            | Op::StoreName { .. }
            | Op::DeleteName(_)
            | Op::ResolveNameBase(_)
            | Op::LoadFromBase { .. }
            | Op::StoreToBase { .. }
            | Op::PushWithScope
            | Op::PopWithScope
            | Op::DirectEval { .. }
            | Op::DirectEvalSpread { .. }
            | Op::InitEvalVars
            // Global lexicals alias frame cells into the realm registry;
            // localizing those cells into registers would sever the alias.
            | Op::DeclareGlobalLex { .. }
    )
}

#[allow(clippy::too_many_arguments)]
pub fn localize(
    code: Vec<Op>,
    num_cells: u32,
    consts: &[Const],
    stable_cells: &[u32],
    this_cell: Option<u32>,
    mapped_param_cells: &[Option<u32>],
    uses_arguments: bool,
    has_eval_scopes: bool,
) -> Localized {
    let n = num_cells as usize;
    if n == 0 {
        return bail(code, num_cells);
    }
    if uses_arguments || has_eval_scopes || code.iter().any(is_dynamic_resolution) {
        return bail(code, num_cells);
    }

    let mut protected = vec![false; n];
    for &c in stable_cells {
        protected[c as usize] = true;
    }
    if let Some(t) = this_cell {
        protected[t as usize] = true;
    }
    for c in mapped_param_cells.iter().flatten() {
        protected[*c as usize] = true;
    }
    for op in &code {
        if let Op::BindThisCell(i) = op {
            protected[*i as usize] = true;
        }
    }
    // Everything a DIRECT child captures. Children are already finished when
    // the parent reaches this pass, so their upvalue lists are final.
    for c in consts {
        if let Const::Func(f) = c {
            for uv in &f.upvalues {
                if let UpvalueSource::ParentCell(i) = uv {
                    protected[*i as usize] = true;
                }
            }
        }
    }

    // Dense local numbering for the unprotected indices.
    let mut local_of = vec![u32::MAX; n];
    let mut num_locals = 0u32;
    for (i, prot) in protected.iter().enumerate() {
        if !prot {
            local_of[i] = num_locals;
            num_locals += 1;
        }
    }
    if num_locals == 0 {
        return bail(code, num_cells);
    }

    let mut out = code;
    for op in &mut out {
        let rewrite = match *op {
            Op::LoadCell(i) if !protected[i as usize] => Op::LoadLocal(local_of[i as usize]),
            Op::StoreCell(i) if !protected[i as usize] => Op::StoreLocal(local_of[i as usize]),
            Op::StoreCellChecked(i) if !protected[i as usize] => {
                Op::StoreLocalChecked(local_of[i as usize])
            }
            Op::InitCell(i) if !protected[i as usize] => Op::StoreLocal(local_of[i as usize]),
            Op::InitCellTdz(i) if !protected[i as usize] => Op::InitLocalTdz(local_of[i as usize]),
            _ => continue,
        };
        *op = rewrite;
    }

    let (num_locals, entry_init, entry_mask) = share_slots(&mut out, num_locals);
    let localized: Box<[bool]> = protected.iter().map(|p| !p).collect();
    Localized {
        code: out,
        entry_init,
        entry_mask,
        num_locals,
        localized,
    }
}

/// How an op touches a local slot (only the four local ops exist before
/// fusion, which runs after this pass).
#[derive(Clone, Copy)]
enum Access {
    Read(u32),
    /// Overwrites the slot without reading it.
    Write(u32),
    /// Reads the slot (the TDZ check) and then overwrites it.
    ReadWrite(u32),
}

fn access(op: &Op) -> Option<Access> {
    match *op {
        Op::LoadLocal(l) => Some(Access::Read(l)),
        Op::StoreLocal(l) | Op::InitLocalTdz(l) => Some(Access::Write(l)),
        Op::StoreLocalChecked(l) => Some(Access::ReadWrite(l)),
        _ => None,
    }
}

fn local_mut(op: &mut Op) -> Option<&mut u32> {
    match op {
        Op::LoadLocal(l) | Op::StoreLocal(l) | Op::InitLocalTdz(l) | Op::StoreLocalChecked(l) => {
            Some(l)
        }
        _ => None,
    }
}

/// Bit `i` of the set stored in `words`.
fn bit(words: &[u64], i: u32) -> bool {
    words[i as usize / 64] & (1 << (i % 64)) != 0
}

fn set_bit(words: &mut [u64], i: u32) {
    words[i as usize / 64] |= 1 << (i % 64);
}

fn clear_bit(words: &mut [u64], i: u32) {
    words[i as usize / 64] &= !(1 << (i % 64));
}

/// The members of the set stored in `words`, ascending.
fn ones(words: &[u64]) -> impl Iterator<Item = u32> + '_ {
    words.iter().enumerate().flat_map(|(w, &bits)| {
        let mut b = bits;
        std::iter::from_fn(move || {
            if b == 0 {
                return None;
            }
            let t = b.trailing_zeros();
            b &= b - 1;
            Some(w as u32 * 64 + t)
        })
    })
}

/// Give locals whose live ranges never overlap the same slot, so the
/// frame's local (and register) file shrinks: every slot a function
/// addresses is cleared when its frame is recycled, and fewer slots touch
/// fewer cache lines. Returns the new number of slots.
///
/// The slot-level behavior of the code is unchanged: two locals share a
/// slot only when neither is live (may still be read) at any point where
/// the other is written, so every read sees exactly the value it saw
/// before — including the implicit `undefined` a fresh frame starts with
/// (a local read before any write is live from the entry) and the TDZ
/// marker `InitLocalTdz` writes (that write is a definition like any
/// other, and a TDZ-checking store is a read).
///
/// Control flow the op stream does not spell out is handled
/// conservatively: a local live on entry to any exception handler (catch,
/// finally, or `yield*` delegation) may be needed after a throw from
/// anywhere, so it keeps a slot of its own; a finally's `EndFinally` may
/// continue at any parked completion's target. Functions that suspend
/// (generators, async) and parameters bound by the prologue keep the old
/// layout among themselves.
///
/// Also returns the slot bound [`Localized::entry_init`] and the slots
/// [`Localized::entry_mask`], from the same liveness: a local live into the
/// entry block is one the code may read before writing it.
fn share_slots(code: &mut [Op], num_locals: u32) -> (u32, u32, u64) {
    let n = num_locals as usize;
    let len = code.len();
    let unchanged = (num_locals, num_locals, low_bits(num_locals));
    // Bound the analysis cost (blocks × locals bits, locals² interference)
    // for pathological bodies; they keep one slot per local.
    if !(1..=4096).contains(&n) || len == 0 || len.saturating_mul(n) > 64 << 20 {
        return unchanged;
    }
    // Block leaders, handler entries and parked-completion targets.
    let mut leader = vec![false; len + 1];
    leader[0] = true;
    let mut handlers: Vec<u32> = Vec::new();
    let mut completions: Vec<u32> = Vec::new();
    let mut targets: Vec<u32> = Vec::new();
    for (i, op) in code.iter().enumerate() {
        if matches!(
            op,
            Op::Yield
                | Op::YieldStar
                | Op::Await
                | Op::GeneratorStart
                | Op::AsyncReturn
                | Op::DisposeAsyncNext
        ) {
            return unchanged;
        }
        targets.clear();
        crate::kernel::op_targets_into(op, &mut targets);
        for &t in &targets {
            match leader.get_mut(t as usize) {
                Some(l) => *l = true,
                None => return unchanged,
            }
        }
        match op {
            Op::PushTryHandler { .. } | Op::MarkDelegationHandler(_) => {
                handlers.extend_from_slice(&targets)
            }
            Op::CompletionJump { target, .. } => completions.push(*target),
            _ => {}
        }
        if !targets.is_empty()
            || matches!(
                op,
                Op::Jump(_) | Op::Return | Op::ReturnUndefined | Op::Throw | Op::EndFinally
            )
        {
            leader[i + 1] = true;
        }
    }
    // Basic blocks: ops `starts[b]..starts[b + 1]`.
    let mut starts: Vec<u32> = Vec::new();
    let mut block_of = vec![u32::MAX; len];
    for i in 0..len {
        if leader[i] {
            starts.push(i as u32);
        }
        block_of[i] = starts.len() as u32 - 1;
    }
    let nb = starts.len();
    starts.push(len as u32);
    let ops = |b: usize| &code[starts[b] as usize..starts[b + 1] as usize];
    // Successor lists, flattened: `succ[succ_at[b]..succ_at[b + 1]]`. A
    // target at the end of the code returns: nothing is live there.
    let mut succ_at: Vec<u32> = Vec::with_capacity(nb + 1);
    let mut succ: Vec<u32> = Vec::new();
    for b in 0..nb {
        succ_at.push(succ.len() as u32);
        let last = &code[starts[b + 1] as usize - 1];
        targets.clear();
        crate::kernel::op_targets_into(last, &mut targets);
        if !matches!(
            last,
            Op::Jump(_) | Op::Return | Op::ReturnUndefined | Op::Throw
        ) {
            targets.push(starts[b + 1]);
        }
        if matches!(last, Op::EndFinally) {
            targets.extend_from_slice(&completions);
            targets.extend_from_slice(&handlers);
        }
        let from = succ.len();
        succ.extend(
            targets
                .iter()
                .filter(|&&t| (t as usize) < len)
                .map(|&t| block_of[t as usize]),
        );
        succ[from..].sort_unstable();
        let mut keep = from;
        for k in from..succ.len() {
            if k == from || succ[k] != succ[keep - 1] {
                succ[keep] = succ[k];
                keep += 1;
            }
        }
        succ.truncate(keep);
    }
    succ_at.push(succ.len() as u32);
    // Per-block sets, `w` words each: upward-exposed reads (`gen`), slots
    // the block touches (`kill`), and liveness.
    let w = n.div_ceil(64);
    let mut gen = vec![0u64; nb * w];
    let mut kill = vec![0u64; nb * w];
    for b in 0..nb {
        let (g, k) = (&mut gen[b * w..][..w], &mut kill[b * w..][..w]);
        for op in ops(b).iter().rev() {
            match access(op) {
                Some(Access::Read(l)) | Some(Access::ReadWrite(l)) => {
                    set_bit(g, l);
                    set_bit(k, l);
                }
                Some(Access::Write(l)) => {
                    clear_bit(g, l);
                    set_bit(k, l);
                }
                None => {}
            }
        }
    }
    // Backward liveness to a fixpoint.
    let mut live_in = gen.clone();
    let mut live_out = vec![0u64; nb * w];
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..nb).rev() {
            for k in 0..w {
                let mut out = 0;
                for &s in &succ[succ_at[b] as usize..succ_at[b + 1] as usize] {
                    out |= live_in[s as usize * w + k];
                }
                live_out[b * w + k] = out;
                let inn = (out & !kill[b * w + k]) | gen[b * w + k];
                if inn != live_in[b * w + k] {
                    live_in[b * w + k] = inn;
                    changed = true;
                }
            }
        }
    }
    // A local live into a handler may be read after a throw from anywhere:
    // it keeps a slot of its own.
    let mut pinned = vec![0u64; w];
    for &h in &handlers {
        if (h as usize) < len {
            let hb = block_of[h as usize] as usize;
            for k in 0..w {
                pinned[k] |= live_in[hb * w + k];
            }
        }
    }
    // Interference: a write conflicts with everything live after it.
    let mut conflict = vec![0u64; n * w];
    let mut live = vec![0u64; w];
    for b in 0..nb {
        live.copy_from_slice(&live_out[b * w..][..w]);
        for op in ops(b).iter().rev() {
            match access(op) {
                Some(a @ (Access::Write(l) | Access::ReadWrite(l))) => {
                    let row = &mut conflict[l as usize * w..][..w];
                    for k in 0..w {
                        row[k] |= live[k];
                    }
                    clear_bit(&mut live, l);
                    if matches!(a, Access::ReadWrite(_)) {
                        set_bit(&mut live, l);
                    }
                }
                Some(Access::Read(l)) => set_bit(&mut live, l),
                None => {}
            }
        }
    }
    // Parameters bound by the prologue (`LoadArg`/`LoadRestArgs` then a
    // store) keep distinct slots: the direct-argument plan writes them all
    // before the body runs.
    let mut params = vec![0u64; w];
    for pair in code.windows(2) {
        if let (Op::LoadArg(_) | Op::LoadRestArgs(_), Op::StoreLocal(l)) = (&pair[0], &pair[1]) {
            set_bit(&mut params, *l);
        }
    }
    for l in ones(&params).collect::<Vec<_>>() {
        let row = &mut conflict[l as usize * w..][..w];
        for k in 0..w {
            row[k] |= params[k];
        }
    }
    // Make the relation symmetric (and irreflexive).
    for l in 0..n as u32 {
        for u in ones(&conflict[l as usize * w..][..w]).collect::<Vec<_>>() {
            set_bit(&mut conflict[u as usize * w..][..w], l);
        }
    }
    for l in 0..n as u32 {
        clear_bit(&mut conflict[l as usize * w..][..w], l);
    }
    // Greedy coloring in declaration order; pinned locals take a slot of
    // their own.
    let mut color = vec![u32::MAX; n];
    let mut exclusive: Vec<bool> = Vec::new();
    let mut taken: Vec<bool> = Vec::new();
    for l in 0..n {
        let c = if bit(&pinned, l as u32) {
            exclusive.len()
        } else {
            taken.clear();
            taken.resize(exclusive.len(), false);
            for u in ones(&conflict[l * w..][..w]) {
                let c = color[u as usize];
                if c != u32::MAX {
                    taken[c as usize] = true;
                }
            }
            (0..exclusive.len())
                .find(|&c| !taken[c] && !exclusive[c])
                .unwrap_or(exclusive.len())
        };
        if c == exclusive.len() {
            exclusive.push(bit(&pinned, l as u32));
        }
        color[l] = c as u32;
    }
    let slots = exclusive.len() as u32;
    // The entry block is block 0 (op 0 is a leader).
    let entry_init = ones(&live_in[..w])
        .map(|l| color[l as usize] + 1)
        .max()
        .unwrap_or(0);
    let entry_mask = if entry_init <= 64 {
        ones(&live_in[..w]).fold(0u64, |m, l| m | 1 << color[l as usize])
    } else {
        u64::MAX
    };
    if slots == num_locals {
        debug_assert!(color.iter().enumerate().all(|(l, &c)| c == l as u32));
        return (num_locals, entry_init, entry_mask);
    }
    for op in code.iter_mut() {
        if let Some(l) = local_mut(op) {
            *l = color[*l as usize];
        }
    }
    (slots, entry_init, entry_mask)
}
