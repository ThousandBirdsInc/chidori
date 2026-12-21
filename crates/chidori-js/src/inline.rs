//! Call inlining for the register tier: a call whose callee is a small
//! function declared in an enclosing scope runs a copy of the callee's
//! register code in the caller's frame, behind a guard, instead of making
//! the call.
//!
//! # When
//!
//! After a whole compilation unit is compiled (the root function's
//! `finish`), [`inline_tree`] walks the function tree. A function
//! declaration `function c(…){…}` hoisted into a scope is stored by its
//! scope's code as `Closure(k); StoreCell(cell)` (or `DefineGlobalFunc`
//! at a script's top level). A call `c(…)` in that scope or below loads its
//! callee through an upvalue chain ending at that cell (or through
//! `LoadGlobal`); when `c` is small and its register code keeps to the ops
//! below, the call's register op gets the copy.
//!
//! # Shape
//!
//! ```text
//!   InlineCall { func, site, fail }   ; guard: callee is a closure of `c`
//!   <copy of c's body>                ; c's registers above the caller's
//!   …InlineRet { dst, src, cont }     ; each return
//! fail:
//!   Call { … }                        ; the original call, untouched
//! cont:
//! ```
//!
//! The guard passes only when the callee value is a closure of exactly the
//! copied function whose captured variables, for each one the copy reads,
//! are the very cells the caller's matching upvalues hold (the copy reads
//! them through the caller's upvalues), when the call depth would allow the
//! call, and when no op budget, interrupt, tracer or `with` scope is
//! active. So whatever the binding later holds, a copy runs only for a call
//! that would have run exactly that code over exactly those variables; any
//! other callee takes the original call.
//!
//! # What a copy keeps of the call
//!
//! * The call level: the guard enters one (`call_depth + 1`, as the call
//!   would), each return leaves it, and a throw leaves it on its way out
//!   (`Vm::leave_inline`), so everything the body calls runs at the depth it
//!   would have.
//! * `this` and the arguments: `This` reads the call's `this` register (or
//!   `undefined`), `Arg i` the call's `i`th argument register (or
//!   `undefined`); a sloppy callee still binds `this` with its own
//!   `BindThisSloppy`. Callees with `finally`, loop kernels or suspension
//!   are not copied; what else a copy cannot do, it leaves to the call
//!   (exits, below).
//! * `new`: a `new c(…)` of a plain function `c` is expanded the same way
//!   behind [`ROp::InlineNew`], which also makes the fresh `this` (from
//!   `c`'s own `prototype` data property, which must be an object, or the
//!   original `new` runs) in a register above the copy's. `This` reads it,
//!   `NewTarget` the callee register, a `return x` gives `x` when it is an
//!   object and `this` otherwise ([`ROp::InlineRetNew`]), and a `return;`
//!   gives `this`.
//! * Captured variables: the copy reads them through the caller's
//!   upvalues (or its own cells); a caller that does not capture one comes
//!   to, as does each function between it and the variable's scope.
//! * `try`/`catch`: the copy pushes its handlers on the caller's frame
//!   (their slots placed in the copy's registers); a return pops those the
//!   callee had pushed, and a throw one of them catches stays in the call
//!   (`Vm::leave_inline` leaves a copy only for a handler outside it).
//!   Every handler a copy pushes is gone when it is done, so a caller on
//!   the lean path still leaves with none (`Vm::recycle_lean_frame`).
//! * Strictness: only a callee as strict as the caller is copied (the ops
//!   take their mode from the frame's function).
//! * Throws: a copied op's position entry is marked (`reg::INLINE_POS`)
//!   and names the callee position; a throw there adds the callee's frame
//!   to the stack trace at that position, then the caller's at the call.
//! * Calls inside the callee: copied as they are (they run one level
//!   deeper, as they would have). A block that throws (calls on its way
//!   or not) and is reached only through ops without effects (a guard
//!   clause's error path) is not copied: its first op becomes a jump to the
//!   original call, which then runs the whole call from the start — nothing
//!   done so far was observable.
//! * Exits: an op a copy cannot hold (one that needs the callee's own
//!   frame: its cells, a closure over them, its arguments as an object or
//!   by index, a for-in, …), and a block that throws after the copy did
//!   something, become [`ROp::InlineExit`] in the copy: there the copy
//!   becomes the call it stands for. `Vm::inline_exit` makes the frame the
//!   call would have made (function, `this`, cells, the arguments when the
//!   code past an exit may read them) and moves the copy's registers into
//!   it ([`crate::reg::InlineExitInfo`]); the frame runs on from that op of
//!   the callee's own code (`fix_exits` finds where it went once every
//!   round has rewritten it), and the caller waits under it as under a
//!   call, at the op after the original call, at the call level the guard
//!   entered. From there on it is the call: its throws and stack traces
//!   are a frame's, the closures it makes capture its own cells (a copy
//!   touches no cell of its callee's), and it may be suspended or imaged as
//!   any frame. Nothing before an exit is run twice. An exit is placed
//!   only where the callee has no handler pushed, a `new` copies no exit,
//!   and a callee with no path to a return that does not exit is not
//!   copied.
//! * A call inside a copy is expanded in turn by the next round (three in
//!   all): its copy goes above the enclosing copy's registers, and its
//!   site's call position is the enclosing copy's mark, so a throw there
//!   leaves both copies (each adds its frame to the trace). No function
//!   comes to hold a copy of itself through others (recursion stays a
//!   call).
//! * Op budgets: a budgeted run never enters a copy (the guard fails under
//!   `COUNTING`), so the call charges exactly what it always did; the copy's
//!   ops carry no units.

use std::collections::HashMap as StdHashMap;
use std::rc::Rc;

/// The pass's maps are keyed by addresses and small indices.
type HashMap<K, V> = StdHashMap<K, V, std::hash::BuildHasherDefault<crate::fxhash::FxHasher>>;

use crate::bytecode::{CmpOp, Const, FuncKind, FuncProto, Op, UpvalueSource};
use crate::reg::{
    rop_target_mut, InlineExitInfo, InlineSite, ROp, RUnary, RegProto, SwitchTable, INLINE_POS,
    NO_POS, REG_WINDOW, TAKE,
};

/// The most register ops a copied body may have.
const BODY_MAX: usize = 96;

/// Marks an [`InlineSite::ups`] caller index that is a cell of the
/// caller's own frame (the callee is declared in the caller).
pub const UP_CELL: u32 = 0x8000_0000;

/// A function worth copying, as it was before any call in the unit was
/// expanded (a copy is always of a function's own code).
struct Callee {
    addr: usize,
    code: Vec<ROp>,
    switches: Vec<SwitchTable>,
    pos: Box<[u32]>,
    num_regs: u16,
    num_locals: u32,
    /// [`crate::reg::RegProto::entry_init`]/`entry_mask`: the locals the
    /// callee's code may read before it writes them.
    entry_init: u16,
    entry_mask: u64,
    /// Per local: whether the code writes it only with its one leading
    /// argument load (`ROp::Arg`), so a copy may read the argument's own
    /// register in its place ([`read_only_params`]).
    ro_params: Vec<bool>,
    ic_len: usize,
    direct_args: Vec<u16>,
    consts: Vec<Const>,
    obj_tpls: Vec<Rc<crate::bytecode::ObjTemplate>>,
    upvalues: Vec<UpvalueSource>,
    is_strict: bool,
    uses_arguments: bool,
    kind: FuncKind,
    /// How a call copies it, and how a `new` does (a `new`'s copy has no
    /// exits).
    plan: Option<Copyable>,
    plan_new: Option<Copyable>,
}

/// What a function enclosing the one being rewritten (or that function
/// itself, last) tells about its variables.
struct Level {
    /// The function's upvalue descriptors (relative to its parent level),
    /// with those the rewrite adds (written back once it is done).
    upvalues: Vec<UpvalueSource>,
    decls: Rc<Decls>,
}

/// The function declarations worth copying a function's scope holds (the
/// same in every round).
#[derive(Default)]
struct Decls {
    /// Cells holding a hoisted function declaration worth copying.
    cells: HashMap<u32, Rc<Callee>>,
    /// The same for the function's own local registers (a declaration
    /// nothing captures lives in one).
    locals: HashMap<u32, Rc<Callee>>,
    /// Script-level function declarations worth copying, by name.
    globals: HashMap<String, Rc<Callee>>,
}

/// The unit-wide state of a rewrite.
struct Unit {
    /// Each function declaration found so far, by address: what copying it
    /// takes, or `None` when it is not worth copying. Filled when its
    /// parent's declarations are first looked at (in the first round,
    /// before anything in the parent's subtree was rewritten), so only
    /// functions some scope declares are examined.
    callees: HashMap<usize, Option<Rc<Callee>>>,
    /// Which functions' copies each function holds (by address): a copy
    /// keeps its function alive, so no function may come to hold a copy of
    /// itself through others.
    edges: HashMap<usize, Vec<usize>>,
    /// The register just above each expanded call's copy, by (function,
    /// site): a call expanded inside that copy puts its own copy there.
    tops: HashMap<(usize, u32), u16>,
    /// Which round of expansion is running (the first is 0).
    round: usize,
    /// Per function whose code a round rewrote: where each op of its own
    /// code went.
    pcmaps: HashMap<usize, Vec<u32>>,
    /// Each function's declarations worth copying, found in the first round.
    decls: HashMap<usize, Rc<Decls>>,
    /// Per function, the sites the last round expanded in it: only calls in
    /// their copies are new to the next round.
    fresh: HashMap<usize, std::ops::Range<u32>>,
    /// The same for the round running.
    made: HashMap<usize, std::ops::Range<u32>>,
}

impl Unit {
    fn reaches(&self, from: usize, to: usize) -> bool {
        let mut seen = vec![from];
        let mut work = vec![from];
        while let Some(x) = work.pop() {
            if x == to {
                return true;
            }
            for &y in self.edges.get(&x).map_or(&[][..], |v| &v[..]) {
                if !seen.contains(&y) {
                    seen.push(y);
                    work.push(y);
                }
            }
        }
        false
    }
}

/// Expand calls in place throughout the function tree under `root`.
pub fn inline_tree(root: &mut FuncProto) {
    let mut unit = Unit {
        callees: HashMap::default(),
        edges: HashMap::default(),
        tops: HashMap::default(),
        round: 0,
        pcmaps: HashMap::default(),
        decls: HashMap::default(),
        fresh: HashMap::default(),
        made: HashMap::default(),
    };
    if children(root).next().is_none() {
        return;
    }
    // Each round expands the calls the copies of the last one brought in
    // (a copy is of the callee's own code, so its calls are still calls).
    for round in 0..rounds() {
        unit.round = round;
        let mut chain = Vec::new();
        visit(root, &mut chain, &mut unit);
        unit.fresh = std::mem::take(&mut unit.made);
        if unit.fresh.is_empty() {
            break;
        }
    }
    // An exit resumes its callee where the op it stands for is now.
    fix_exits(root, &unit.pcmaps);
    // Each expanded call's guard compares against its function, which the
    // site now keeps alive.
    let mut protos: HashMap<usize, Rc<FuncProto>> = HashMap::default();
    collect(root, &mut protos);
    attach(root, &protos);
}

/// How many rounds of expansion run (calls nested in copies this deep
/// are expanded too).
fn rounds() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("CHIDORI_INLINE_ROUNDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3)
    })
}

fn children(f: &FuncProto) -> impl Iterator<Item = &Rc<FuncProto>> {
    f.consts.iter().filter_map(|k| match k {
        Const::Func(c) => Some(c.get()),
        _ => None,
    })
}

fn fix_exits(f: &mut FuncProto, pcmaps: &HashMap<usize, Vec<u32>>) {
    if let Some(reg) = f.reg.as_mut().and_then(Rc::get_mut) {
        let RegProto { code, inlines, .. } = reg;
        for op in code.iter_mut() {
            if let ROp::InlineExit { site, pc, .. } = op {
                if let Some(m) = inlines
                    .get(*site as usize)
                    .and_then(|s| pcmaps.get(&s.addr))
                {
                    *pc = m[*pc as usize];
                }
            }
        }
    }
    for k in f.consts.iter_mut() {
        if let Const::Func(child) = k {
            if let Some(c) = child.get_mut() {
                fix_exits(c, pcmaps);
            }
        }
    }
}

fn collect(f: &FuncProto, out: &mut HashMap<usize, Rc<FuncProto>>) {
    for c in children(f) {
        out.insert(Rc::as_ptr(c) as usize, c.clone());
        collect(c, out);
    }
}

fn attach(f: &FuncProto, protos: &HashMap<usize, Rc<FuncProto>>) {
    if let Some(reg) = f.reg.as_deref() {
        for s in reg.inlines.iter() {
            if let Some(p) = protos.get(&s.addr) {
                let _ = s.proto.set(p.clone());
            }
        }
    }
    for c in children(f) {
        attach(c, protos);
    }
}

fn visit(f: &mut FuncProto, chain: &mut Vec<Level>, unit: &mut Unit) {
    chain.push(level_of(f, unit));
    rewrite_calls(f, chain, unit);
    for k in f.consts.iter_mut() {
        if let Const::Func(child) = k {
            if let Some(c) = child.get_mut() {
                visit(c, chain, unit);
            }
        }
    }
    // The upvalues copies in it and below needed it to capture too.
    if let Some(l) = chain.pop() {
        f.upvalues = l.upvalues;
    }
}

/// The index of the upvalue of the function at level `lvl` that holds cell
/// `w` of an enclosing level, added (and to the levels between, as each
/// must capture it to hand it on) when it has none.
fn ensure_up(chain: &mut [Level], lvl: usize, w: (usize, u32)) -> u32 {
    if let Some(k) = chain[lvl]
        .upvalues
        .iter()
        .position(|d| resolve(chain, lvl - 1, *d) == Some(w))
    {
        return k as u32;
    }
    let d = if w.0 == lvl - 1 {
        UpvalueSource::ParentCell(w.1)
    } else {
        UpvalueSource::ParentUpvalue(ensure_up(chain, lvl - 1, w))
    };
    chain[lvl].upvalues.push(d);
    chain[lvl].upvalues.len() as u32 - 1
}

fn level_of(f: &FuncProto, unit: &mut Unit) -> Level {
    let me = f as *const FuncProto as usize;
    let decls = match unit.decls.get(&me) {
        Some(d) => d.clone(),
        None => {
            let d = Rc::new(decls_of(f, unit));
            unit.decls.insert(me, d.clone());
            d
        }
    };
    Level {
        upvalues: f.upvalues.clone(),
        decls,
    }
}

fn decls_of(f: &FuncProto, unit: &mut Unit) -> Decls {
    let mut cells: HashMap<u32, Option<Rc<Callee>>> = HashMap::default();
    let mut locals: HashMap<u32, Option<Rc<Callee>>> = HashMap::default();
    let mut globals: HashMap<String, Option<Rc<Callee>>> = HashMap::default();
    for w in f.code.windows(2) {
        let Op::Closure(k) = w[0] else { continue };
        let Some(Const::Func(child)) = f.consts.get(k as usize) else {
            continue;
        };
        if !matches!(
            w[1],
            Op::StoreCell(_) | Op::StoreLocal(_) | Op::DefineGlobalFunc { .. }
        ) {
            continue;
        }
        let addr = Rc::as_ptr(child.get()) as usize;
        let callee = unit
            .callees
            .entry(addr)
            .or_insert_with(|| callee_of(child.get(), addr).map(Rc::new))
            .clone();
        match w[1] {
            Op::StoreCell(c) => {
                // A cell stored twice has no one function to copy.
                cells.entry(c).and_modify(|e| *e = None).or_insert(callee);
            }
            Op::StoreLocal(l) => {
                locals.entry(l).and_modify(|e| *e = None).or_insert(callee);
            }
            Op::DefineGlobalFunc { name, .. } => {
                if let Some(Const::String(s)) = f.consts.get(name as usize) {
                    globals
                        .entry(s.as_str().to_string())
                        .and_modify(|e| *e = None)
                        .or_insert(callee);
                }
            }
            _ => {}
        }
    }
    Decls {
        cells: cells
            .into_iter()
            .filter_map(|(c, p)| p.map(|p| (c, p)))
            .collect(),
        locals: locals
            .into_iter()
            .filter_map(|(c, p)| p.map(|p| (c, p)))
            .collect(),
        globals: globals
            .into_iter()
            .filter_map(|(n, p)| p.map(|p| (n, p)))
            .collect(),
    }
}

/// Resolve the upvalue descriptor `d` of a child of the function at level
/// `lvl` to the cell it names: `(level, cell)`.
fn resolve(chain: &[Level], mut lvl: usize, mut d: UpvalueSource) -> Option<(usize, u32)> {
    loop {
        match d {
            UpvalueSource::ParentCell(c) => return Some((lvl, c)),
            UpvalueSource::ParentUpvalue(u) => {
                if lvl == 0 {
                    return None;
                }
                d = *chain[lvl].upvalues.get(u as usize)?;
                lvl -= 1;
            }
        }
    }
}

/// Ops without an effect anything outside the call could see (they may
/// throw — a throw is the callee's either way).
fn pure(op: &ROp) -> bool {
    let strict = |c: &CmpOp| matches!(c, CmpOp::StrictEq | CmpOp::StrictNe);
    match op {
        ROp::Mov { .. }
        | ROp::Const { .. }
        | ROp::Undef { .. }
        | ROp::Null { .. }
        | ROp::Bool { .. }
        | ROp::Hole { .. }
        | ROp::This { .. }
        | ROp::NewTarget { .. }
        | ROp::Arg { .. }
        | ROp::TdzCheck { .. }
        | ROp::InitLocalTdz { .. }
        | ROp::LoadUpvalue { .. }
        | ROp::Jmp { .. }
        | ROp::BrTrue { .. }
        | ROp::BrFalse { .. }
        | ROp::BrFalsyKeep { .. }
        | ROp::BrTruthyKeep { .. }
        | ROp::BrNotNullishKeep { .. }
        | ROp::BrNullishUndef { .. }
        | ROp::TypeofBr { .. }
        | ROp::Switch { .. }
        | ROp::Charge => true,
        ROp::Cmp { cmp, .. }
        | ROp::CmpK { cmp, .. }
        | ROp::CmpBr { cmp, .. }
        | ROp::CmpBrK { cmp, .. } => strict(cmp),
        ROp::CmpNil { cmp, .. } | ROp::CmpBrNil { cmp, .. } => cmp.is_equality(),
        ROp::Unary { kind, .. } => matches!(kind, RUnary::Not | RUnary::Typeof),
        _ => false,
    }
}

/// Throws: a block ending in one is better not copied when it need not be
/// (see [`Copyable`]). A block that only calls is copied: the path through
/// it is often the hot one, and a copy that jumps back to the call there
/// runs the guard and its work for nothing.
fn leaves_copy(op: &ROp) -> bool {
    matches!(op, ROp::Throw { .. } | ROp::ThrowConstAssign)
}

/// Ops that end a block without falling through.
fn ends_flow(op: &ROp) -> bool {
    matches!(
        op,
        ROp::Jmp { .. }
            | ROp::Ret { .. }
            | ROp::RetUndef
            | ROp::RetCompletion
            | ROp::Throw { .. }
            | ROp::ThrowConstAssign
            | ROp::Switch { .. }
    )
}

/// Visit every register field of a copyable op (`None` for an op a copy
/// may not hold). Range operands (`at`) shift with their base.
fn regs_mut(op: &mut ROp, f: &mut impl FnMut(&mut u16)) -> Option<()> {
    match op {
        ROp::Charge | ROp::Jmp { .. } | ROp::RetUndef | ROp::RetCompletion => {}
        // A `catch`-only handler (`copyable` turns away a `finally`).
        ROp::PushTryHandler { .. } | ROp::PopTryHandler => {}
        ROp::Mov { dst, src }
        | ROp::Unary { dst, src, .. }
        | ROp::StoreLocalChecked { local: dst, src } => {
            f(dst);
            f(src);
        }
        ROp::Const { dst, .. }
        | ROp::Undef { dst }
        | ROp::Null { dst }
        | ROp::Bool { dst, .. }
        | ROp::Hole { dst }
        | ROp::This { dst }
        | ROp::NewTarget { dst }
        | ROp::Arg { dst, .. }
        | ROp::BindThisSloppy { reg: dst }
        | ROp::TdzCheck { src: dst }
        | ROp::InitLocalTdz { local: dst }
        | ROp::IncLocal { local: dst, .. }
        | ROp::LoadUpvalue { dst, .. }
        | ROp::StoreUpvalue { src: dst, .. }
        | ROp::StoreUpvalueChecked { src: dst, .. }
        | ROp::LoadGlobal { dst, .. }
        | ROp::StoreGlobal { src: dst, .. }
        | ROp::LoadGlobalTypeof { dst, .. }
        | ROp::BrTrue { src: dst, .. }
        | ROp::BrFalse { src: dst, .. }
        | ROp::BrFalsyKeep { src: dst, .. }
        | ROp::BrTruthyKeep { src: dst, .. }
        | ROp::BrNotNullishKeep { src: dst, .. }
        | ROp::BrNullishUndef { reg: dst, .. }
        | ROp::CmpBrK { a: dst, .. }
        | ROp::CmpBrNil { a: dst, .. }
        | ROp::Switch { a: dst, .. }
        | ROp::TypeofBr { src: dst, .. }
        | ROp::NewObject { dst }
        | ROp::RequireObjectCoercible { src: dst }
        | ROp::RequireCoercible { src: dst }
        | ROp::Ret { src: dst } => f(dst),
        ROp::AddK { dst, a, .. }
        | ROp::ArithK { dst, a, .. }
        | ROp::CmpK { dst, a, .. }
        | ROp::CmpNil { dst, a, .. }
        | ROp::GetProp { dst, obj: a, .. }
        | ROp::DelProp { dst, obj: a, .. }
        | ROp::NewArray { dst, at: a, .. }
        | ROp::NewObjectTpl { dst, at: a, .. }
        | ROp::ConcatStrings { dst, at: a, .. } => {
            f(dst);
            f(a);
        }
        ROp::CmpBr { a, b, .. } => {
            f(a);
            f(b);
        }
        ROp::Add { dst, a, b }
        | ROp::Arith { dst, a, b, .. }
        | ROp::Cmp { dst, a, b, .. }
        | ROp::InstanceOf { dst, a, b }
        | ROp::GetElem {
            dst,
            obj: a,
            key: b,
        }
        | ROp::DelElem {
            dst,
            obj: a,
            key: b,
        }
        | ROp::HasProp {
            dst,
            key: a,
            obj: b,
        }
        | ROp::SetProp {
            dst,
            obj: a,
            src: b,
            ..
        } => {
            f(dst);
            f(a);
            f(b);
        }
        ROp::SetElem { dst, obj, key, src } => {
            f(dst);
            f(obj);
            f(key);
            f(src);
        }
        ROp::Throw { src } => f(src),
        ROp::ThrowConstAssign => {}
        ROp::Call {
            dst,
            func,
            this,
            at,
            ..
        } => {
            f(dst);
            f(func);
            f(this);
            f(at);
        }
        ROp::CallRegs {
            dst,
            func,
            this,
            at,
            args,
            argc_this,
        } => {
            f(dst);
            f(func);
            f(this);
            f(at);
            for a in args.iter_mut().take((*argc_this & 0x7f) as usize) {
                f(a);
            }
        }
        ROp::New { dst, ctor, at, .. } => {
            f(dst);
            f(ctor);
            f(at);
        }
        _ => return None,
    }
    Some(())
}

/// Per local below `num_locals`: whether `code` writes it only with one
/// argument load (`ROp::Arg`). An op [`regs_mut`] visits writes the first
/// register it visits unless it is one of the pure readers listed here, and
/// a read that consumes a temp (`TAKE`) counts as a write; so this errs
/// only toward `false`.
fn read_only_params(code: &[ROp], num_locals: u32) -> Vec<bool> {
    let n = num_locals as usize;
    let mut args = vec![0u32; n];
    let mut writes = vec![0u32; n];
    for op in code {
        let reader = matches!(
            op,
            ROp::CmpBr { .. }
                | ROp::CmpBrK { .. }
                | ROp::CmpBrNil { .. }
                | ROp::Switch { .. }
                | ROp::TypeofBr { .. }
                | ROp::BrTrue { .. }
                | ROp::BrFalse { .. }
                | ROp::BrFalsyKeep { .. }
                | ROp::BrTruthyKeep { .. }
                | ROp::BrNotNullishKeep { .. }
                | ROp::Ret { .. }
                | ROp::Throw { .. }
                | ROp::StoreUpvalue { .. }
                | ROp::StoreUpvalueChecked { .. }
                | ROp::StoreGlobal { .. }
                | ROp::RequireObjectCoercible { .. }
                | ROp::RequireCoercible { .. }
                | ROp::TdzCheck { .. }
        );
        let mut first = true;
        let mut op = op.clone();
        let copyable = regs_mut(&mut op, &mut |r| {
            let i = (*r & !TAKE) as usize;
            let written = (first && !reader) || *r & TAKE != 0;
            first = false;
            if written && i < n {
                writes[i] += 1;
            }
        });
        if copyable.is_none() {
            return vec![false; n];
        }
        if let ROp::Arg { dst, .. } = op {
            if let Some(c) = args.get_mut(dst as usize) {
                *c += 1;
            }
        }
    }
    // The argument load is counted among the writes too.
    (0..n).map(|l| args[l] == 1 && writes[l] == 1).collect()
}

/// Whether no path from `start` reads register `r` before it writes it
/// or the function returns (in a function with no try-handler, where a
/// throw leaves the frame). Errs toward `false`: an op it does not know, or
/// one reading a register range, counts as a read, as does any operand of
/// an op not listed as writing its first one only.
fn unread_after(code: &[ROp], switches: &[SwitchTable], start: usize, r: u16) -> bool {
    // At most `budget` ops are visited: a short list is the visited set.
    let mut seen: Vec<usize> = Vec::with_capacity(64);
    let mut work = vec![start];
    let mut s = Vec::new();
    let mut budget = 64;
    while let Some(pc) = work.pop() {
        let Some(op) = code.get(pc) else {
            return false;
        };
        if seen.contains(&pc) {
            continue;
        }
        seen.push(pc);
        budget -= 1;
        if budget == 0 {
            return false;
        }
        match op {
            ROp::RetUndef | ROp::RetCompletion => continue,
            ROp::Ret { src } => {
                if *src & !TAKE == r {
                    return false;
                }
                continue;
            }
            ROp::NewArray { .. }
            | ROp::NewObjectTpl { .. }
            | ROp::ConcatStrings { .. }
            | ROp::Call { .. }
            | ROp::CallRegs { .. }
            | ROp::New { .. } => return false,
            _ => {}
        }
        let writes_first = matches!(
            op,
            ROp::Mov { .. }
                | ROp::Const { .. }
                | ROp::Undef { .. }
                | ROp::Null { .. }
                | ROp::Bool { .. }
                | ROp::Hole { .. }
                | ROp::This { .. }
                | ROp::NewTarget { .. }
                | ROp::Arg { .. }
                | ROp::LoadUpvalue { .. }
                | ROp::LoadGlobal { .. }
                | ROp::LoadGlobalTypeof { .. }
                | ROp::NewObject { .. }
                | ROp::AddK { .. }
                | ROp::ArithK { .. }
                | ROp::CmpK { .. }
                | ROp::CmpNil { .. }
                | ROp::GetProp { .. }
                | ROp::Add { .. }
                | ROp::Arith { .. }
                | ROp::Cmp { .. }
                | ROp::InstanceOf { .. }
                | ROp::GetElem { .. }
                | ROp::HasProp { .. }
                | ROp::Unary { .. }
        );
        let (mut read, mut written, mut first) = (false, false, true);
        let known = regs_mut(&mut op.clone(), &mut |x| {
            if *x & !TAKE == r {
                if first && writes_first {
                    written = true;
                } else {
                    read = true;
                }
            }
            first = false;
        });
        if known.is_none() || read {
            return false;
        }
        if written {
            continue;
        }
        succs(code, switches, pc, &mut s);
        work.extend_from_slice(&s);
    }
    true
}

/// Visit every const-table index of an op.
fn consts_mut(op: &mut ROp, f: &mut impl FnMut(&mut u32)) {
    match op {
        ROp::Const { idx: k, .. }
        | ROp::AddK { konst: k, .. }
        | ROp::ArithK { konst: k, .. }
        | ROp::CmpK { konst: k, .. }
        | ROp::CmpBrK { konst: k, .. }
        | ROp::GetProp { name: k, .. }
        | ROp::SetProp { name: k, .. }
        | ROp::DelProp { name: k, .. }
        | ROp::LoadGlobal { name: k, .. }
        | ROp::StoreGlobal { name: k, .. }
        | ROp::LoadGlobalTypeof { name: k, .. } => f(k),
        _ => {}
    }
}

/// Successor pcs of op `pc` (its fall-through and targets).
fn succs(code: &[ROp], switches: &[SwitchTable], pc: usize, out: &mut Vec<usize>) {
    out.clear();
    let op = &code[pc];
    if !ends_flow(op) || matches!(op, ROp::Switch { .. }) {
        out.push(pc + 1);
    }
    if let ROp::Switch { table, .. } = op {
        if let Some(t) = switches.get(*table as usize) {
            out.extend(t.dense.iter().map(|a| a.target as usize));
            out.extend(t.nums.iter().map(|(_, a)| a.target as usize));
            out.extend(t.strs.iter().map(|(_, a)| a.target as usize));
            out.push(t.default.target as usize);
        }
    }
    if let Some(t) = rop_target_mut(&mut op.clone()) {
        out.push(*t as usize);
    }
    if let ROp::PushTryHandler { catch, .. } = op {
        out.push(*catch as usize);
    }
}

/// How a function is copied: which blocks become a jump to the original
/// call (`cut[pc]` at the block's first op), which ops are not copied
/// (`dropped`: the rest of a cut block, and what nothing reaches), and the
/// upvalues the copy reads.
#[derive(Clone)]
struct Copyable {
    /// How many try-handlers the function has pushed at each op.
    handlers: Vec<u16>,
    cut: Vec<bool>,
    /// Ops a copy does not run: it becomes a real call there
    /// ([`ROp::InlineExit`]).
    exit: Vec<bool>,
    dropped: Vec<bool>,
    used_ups: Vec<u32>,
    /// Whether some exit is copied.
    has_exit: bool,
    /// Whether the code past an exit may read the call's arguments as
    /// arguments (so the copy leaves them where they are).
    needs_args: bool,
}

fn callee_of(p: &FuncProto, addr: usize) -> Option<Callee> {
    let plan = copyable(p);
    // A plan without exits is the one a `new` would make.
    let plan_new = match &plan {
        Some(c) if !c.has_exit && p.cells_live == 0 && !p.uses_arguments && !p.has_rest => {
            Some(c.clone())
        }
        _ => copyable0(p, false),
    };
    if plan.is_none() && plan_new.is_none() {
        return None;
    }
    let reg = p.reg.as_deref()?;
    Some(Callee {
        addr,
        code: reg.code.clone(),
        switches: reg.switches.to_vec(),
        pos: reg.pos.clone(),
        num_regs: reg.num_regs,
        num_locals: p.num_locals,
        entry_init: reg.entry_init,
        entry_mask: reg.entry_mask,
        ro_params: read_only_params(&reg.code, p.num_locals),
        ic_len: reg.ic.len(),
        direct_args: reg.direct_args.as_deref().unwrap_or(&[]).to_vec(),
        obj_tpls: p.obj_tpls.clone(),
        consts: p
            .consts
            .iter()
            .map(|k| match k {
                // A copy never makes closures: keep the table's shape only.
                Const::Func(_) => Const::Undefined,
                k => k.clone(),
            })
            .collect(),
        upvalues: p.upvalues.clone(),
        is_strict: p.is_strict,
        uses_arguments: p.uses_arguments,
        kind: p.kind,
        plan,
        plan_new,
    })
}

fn copyable(p: &FuncProto) -> Option<Copyable> {
    copyable0(p, true)
}

fn copyable0(p: &FuncProto, exits: bool) -> Option<Copyable> {
    let reg = p.reg.as_deref()?;
    if !exits && (p.cells_live != 0 || p.uses_arguments || p.has_rest) {
        return None;
    }
    if !matches!(p.kind, FuncKind::Normal | FuncKind::Arrow)
        || reg.code.len() > BODY_MAX
        || !reg.kernel_resume.is_empty()
        || reg.pos.len() != reg.code.len()
    {
        return None;
    }
    let code = &reg.code;
    let n = code.len();
    // An op a copy cannot hold (it touches the callee's own frame: its
    // cells, its arguments, a for-in, a closure over its variables…) is
    // where the copy becomes a real call.
    let nocopy: Vec<bool> = code
        .iter()
        .map(|op| regs_mut(&mut op.clone(), &mut |_| {}).is_none())
        .collect();
    let mut s = Vec::new();
    // The try-handlers pushed at each op (the same on every path, or the
    // function is not copied): a return pops them, as the call's return
    // would have, and only `catch` handlers are copied.
    let mut handlers: Vec<Option<u16>> = vec![None; n];
    let mut work = vec![(0usize, 0u16)];
    while let Some((pc, d)) = work.pop() {
        if pc >= n {
            return None;
        }
        match handlers[pc] {
            Some(e) if e == d => continue,
            Some(_) => return None,
            None => handlers[pc] = Some(d),
        }
        match &code[pc] {
            ROp::PushTryHandler { catch, finally, .. } => {
                if *finally != u32::MAX || *catch == u32::MAX {
                    return None;
                }
                work.push((pc + 1, d + 1));
                work.push((*catch as usize, d));
            }
            ROp::PopTryHandler => work.push((pc + 1, d.checked_sub(1)?)),
            ROp::RetCompletion if d != 0 => return None,
            _ => {
                succs(code, &reg.switches, pc, &mut s);
                work.extend(s.iter().map(|&t| (t, d)));
            }
        }
    }
    let handlers: Vec<u16> = handlers.into_iter().map(|d| d.unwrap_or(0)).collect();
    // Block starts.
    let mut start = vec![false; n + 1];
    start[0] = true;
    for pc in 0..n {
        let branches = ends_flow(&code[pc])
            || rop_target_mut(&mut code[pc].clone()).is_some()
            || matches!(code[pc], ROp::PushTryHandler { .. });
        succs(code, &reg.switches, pc, &mut s);
        for &t in &s {
            if t > n {
                return None;
            }
            if branches {
                start[t] = true;
            }
        }
        if branches {
            start[pc + 1] = true;
        }
    }
    // Which ops some path from the entry reaches after an op with an effect
    // (`seen[pc][1]`), and which a path reaches with none (`seen[pc][0]`).
    let mut seen = vec![[false; 2]; n + 1];
    let mut work = vec![(0usize, false)];
    while let Some((pc, dirty)) = work.pop() {
        if pc >= n || seen[pc][dirty as usize] {
            continue;
        }
        seen[pc][dirty as usize] = true;
        let d = dirty || !pure(&code[pc]);
        succs(code, &reg.switches, pc, &mut s);
        for &t in &s {
            work.push((t, d));
        }
    }
    // A block that throws, reached only through ops without an effect,
    // need not be copied: it becomes a jump to the original call. One
    // reached after an effect becomes a real call where it starts (outside
    // any handler the callee pushed: a handler of the copy's is the
    // caller's frame's).
    let mut cut = vec![false; n];
    let mut exit = vec![false; n];
    for x in 0..n {
        let reached = seen[x][0] || seen[x][1];
        if nocopy[x] && reached {
            if handlers[x] != 0 || !exits {
                return None;
            }
            exit[x] = true;
        }
        if !leaves_copy(&code[x]) || !reached {
            continue;
        }
        let b = (0..=x).rev().find(|&i| start[i]).unwrap_or(0);
        if b != 0 && !seen[b][1] {
            cut[b] = true;
        } else if exits && b != 0 && handlers[b] == 0 {
            exit[b] = true;
        }
    }
    // What still runs once the cuts and exits leave: everything else is
    // dropped.
    let mut live = vec![false; n];
    let mut work = vec![0usize];
    let mut returns = false;
    while let Some(pc) = work.pop() {
        if pc >= n || live[pc] {
            continue;
        }
        live[pc] = true;
        if cut[pc] || exit[pc] {
            continue;
        }
        returns |= matches!(
            code[pc],
            ROp::Ret { .. } | ROp::RetUndef | ROp::RetCompletion
        );
        succs(code, &reg.switches, pc, &mut s);
        work.extend_from_slice(&s);
    }
    // A copy that cannot return without becoming a call is no copy.
    let has_exit = (0..n).any(|pc| live[pc] && exit[pc]);
    if has_exit && !returns {
        return None;
    }
    let mut used_ups = Vec::new();
    for (pc, op) in code.iter().enumerate() {
        if !live[pc] || cut[pc] || exit[pc] {
            continue;
        }
        if let ROp::LoadUpvalue { idx, .. }
        | ROp::StoreUpvalue { idx, .. }
        | ROp::StoreUpvalueChecked { idx, .. } = op
        {
            if !used_ups.contains(idx) {
                used_ups.push(*idx);
            }
        }
    }
    // Whether the code an exit runs may read an argument as one.
    let mut needs_args = has_exit && (p.uses_arguments || p.has_rest);
    if has_exit && !needs_args {
        let mut past = vec![false; n];
        let mut work: Vec<usize> = (0..n).filter(|&pc| live[pc] && exit[pc]).collect();
        while let Some(pc) = work.pop() {
            if pc >= n || past[pc] {
                continue;
            }
            past[pc] = true;
            if !matches!(
                code[pc],
                ROp::Arg { .. } | ROp::ArgsLength { .. } | ROp::ArgsGet { .. }
            ) {
                succs(code, &reg.switches, pc, &mut s);
                work.extend_from_slice(&s);
            } else {
                needs_args = true;
                break;
            }
        }
    }
    Some(Copyable {
        handlers,
        cut,
        exit,
        dropped: live.iter().map(|l| !l).collect(),
        used_ups,
        has_exit,
        needs_args,
    })
}

/// One call site to expand: where, and what the copy needs.
struct Site {
    /// The call op's pc.
    pc: usize,
    /// Index in the caller's [`RegProto::inlines`].
    site: u32,
    /// The call's callee register.
    func: u16,
    /// For a `new`, where its `this` goes.
    new_this: Option<u16>,
    /// The copied body, its targets local (see `splice`).
    body: Vec<ROp>,
    pos: Vec<u32>,
    /// The body's switch tables (in the caller's table list).
    tables: std::ops::Range<usize>,
    /// How many argument `Mov`s just before the call move behind the
    /// copy, in front of the call (the copy reads their sources).
    moved: usize,
    /// Whether the copy has an exit (it reads the callee from the call's
    /// callee register, so the guard does not load it itself).
    has_exit: bool,
}

/// Rewrite `f`'s call sites (`chain.last()` is `f`'s own level).
fn rewrite_calls(f: &mut FuncProto, chain: &mut [Level], unit: &mut Unit) {
    let depth = chain.len() - 1;
    let strict = f.is_strict;
    let me = f as *const FuncProto as usize;
    // After the first round, only calls in the copies the last one made
    // are new.
    let fresh = if unit.round == 0 {
        None
    } else {
        match unit.fresh.get(&me) {
            Some(r) => Some(r.clone()),
            None => return,
        }
    };
    let mut up_of: Vec<Option<(usize, u32)>> = if depth == 0 {
        Vec::new()
    } else {
        chain[depth]
            .upvalues
            .iter()
            .map(|d| resolve(chain, depth - 1, *d))
            .collect()
    };
    let num_locals = f.num_locals;
    let consts = &mut f.consts;
    let obj_tpls = &mut f.obj_tpls;
    let Some(reg) = f.reg.as_mut().and_then(Rc::get_mut) else {
        return;
    };
    if reg.pos.len() != reg.code.len() {
        return;
    }
    let base = reg.num_regs;
    let mut num_regs = base;
    let mut ic_len = reg.ic.len();
    let mut switches: Vec<SwitchTable> = std::mem::take(&mut reg.switches).into_vec();
    // A later round adds to what earlier ones expanded.
    let mut inlines: Vec<InlineSite> = std::mem::take(&mut reg.inlines).into_vec();
    let mut inline_pos: Vec<(u32, u32)> = std::mem::take(&mut reg.inline_pos).into_vec();
    let first_site = inlines.len() as u32;
    // An expanded call's own op (the guard's fallback) stays a call.
    let mut fallback = vec![false; reg.code.len() + 1];
    for op in reg.code.iter() {
        if let ROp::InlineCall { fail, .. }
        | ROp::InlineCallUp { fail, .. }
        | ROp::InlineNew { fail, .. } = op
        {
            // Past the argument moves that run only for it.
            let mut f = *fail as usize;
            while matches!(reg.code.get(f), Some(ROp::Mov { .. })) {
                f += 1;
            }
            if let Some(x) = fallback.get_mut(f) {
                *x = true;
            }
        }
    }
    let targeted = targeted(&reg.code, &switches, &reg.kernel_resume);
    let has_try = reg
        .code
        .iter()
        .any(|op| matches!(op, ROp::PushTryHandler { .. }));
    let mut sites: Vec<Site> = Vec::new();
    // Per callee: where each of its constants went in the caller's table.
    let mut const_map: HashMap<usize, Vec<u32>> = HashMap::default();
    let mut tpl_map: HashMap<(usize, u32), u32> = HashMap::default();
    // Per-site scratch, reused from one call to the next.
    let mut args: Vec<u16> = Vec::new();
    let mut ups: Vec<(u32, u32)> = Vec::new();
    let mut ws: Vec<(u32, (usize, u32))> = Vec::new();
    let mut srcs: Vec<(usize, u16)> = Vec::new();
    let mut dsts: Vec<u16> = Vec::new();
    let mut renamed: Vec<Option<u16>> = Vec::new();
    let mut at: Vec<u32> = Vec::new();
    for pc in 0..reg.code.len() {
        // The argument registers; a dying temp is tagged `TAKE`.
        let mut is_new = false;
        args.clear();
        let (dst, func, this, has_this): (u16, u16, u16, bool) = match &reg.code[pc] {
            ROp::New {
                dst,
                ctor,
                at,
                argc,
            } => {
                is_new = true;
                args.extend((*at..*at + *argc).map(|r| r | TAKE));
                (*dst, *ctor, 0, false)
            }
            ROp::Call {
                dst,
                func,
                this,
                at,
                argc,
                has_this,
            } => {
                args.extend((*at..*at + *argc).map(|r| r | TAKE));
                (*dst, *func, *this, *has_this)
            }
            ROp::CallRegs {
                dst,
                func,
                this,
                args: regs,
                argc_this,
                ..
            } => {
                args.extend_from_slice(&regs[..(argc_this & 0x7f).min(3) as usize]);
                (*dst, *func, *this, argc_this & 0x80 != 0)
            }
            _ => continue,
        };
        // After the first round, only a call in a copy can be new.
        let within = reg.pos[pc] & INLINE_POS != 0;
        if fallback.get(pc) == Some(&true) || (unit.round > 0 && !within) {
            continue;
        }
        if let Some(fr) = &fresh {
            let s = inline_pos
                .get((reg.pos[pc] & !INLINE_POS) as usize)
                .map_or(u32::MAX, |p| p.0);
            if !fr.contains(&s) {
                continue;
            }
        }
        let fr = func & !TAKE;
        // The op that loaded the callee: the nearest write of its register
        // in the straight run before the call (a guess the guard checks).
        // `lvl` is the level of the callee's parent.
        let mut callee: Option<(Rc<Callee>, usize)> = None;
        if u32::from(fr) < num_locals {
            callee = chain[depth]
                .decls
                .locals
                .get(&u32::from(fr))
                .map(|p| (p.clone(), depth));
        }
        for back in (pc.saturating_sub(24)..pc).rev() {
            if callee.is_some() {
                break;
            }
            let op = &reg.code[back];
            match op {
                ROp::LoadUpvalue { dst, idx } if *dst == fr => {
                    if let Some(&Some((l, c))) = up_of.get(*idx as usize) {
                        callee = chain[l].decls.cells.get(&c).map(|p| (p.clone(), l));
                    }
                    break;
                }
                ROp::LoadCell { dst, cell } if *dst == fr => {
                    callee = chain[depth]
                        .decls
                        .cells
                        .get(cell)
                        .map(|p| (p.clone(), depth));
                    break;
                }
                ROp::LoadGlobal { dst, name, .. } if *dst == fr => {
                    if let Some(Const::String(s)) = consts.get(*name as usize) {
                        callee = chain[0]
                            .decls
                            .globals
                            .get(s.as_str())
                            .map(|p| (p.clone(), 0));
                    }
                    break;
                }
                _ => {}
            }
            if ends_flow(op) || rop_target_mut(&mut op.clone()).is_some() {
                break;
            }
            let mut touches = false;
            match op {
                // Cell traffic between the load and the call (an argument
                // read from a captured variable) leaves other registers be.
                ROp::LoadCell { dst, .. } => touches = *dst == fr,
                ROp::StoreCell { .. } | ROp::StoreCellChecked { .. } | ROp::InitCell { .. } => {}
                _ => {
                    if regs_mut(&mut op.clone(), &mut |r| touches |= *r & !TAKE == fr).is_none() {
                        break;
                    }
                }
            }
            if touches {
                break;
            }
        }
        let Some((cp, lvl)) = callee else { continue };
        if cp.is_strict != strict {
            continue;
        }
        // A copy keeps its function alive: none may hold itself.
        if cp.addr == me || unit.reaches(cp.addr, me) {
            continue;
        }
        // A copy goes above its caller's registers, and above the copy it
        // sits in, if any (copies that never run at once may share).
        let cbase = if within {
            let outer = inline_pos
                .get((reg.pos[pc] & !INLINE_POS) as usize)
                .and_then(|&(s, _)| unit.tops.get(&(me, s)));
            match outer {
                Some(&t) => t,
                None => continue,
            }
        } else {
            base
        };
        // Only a plain function constructs (an arrow does not).
        if is_new && cp.kind != FuncKind::Normal {
            continue;
        }
        let Some(plan) = (if is_new { &cp.plan_new } else { &cp.plan }) else {
            continue;
        };
        // An expanded `new` keeps its `this` just above the callee's
        // registers.
        let new_this = cbase + cp.num_regs;
        let top = cbase as usize + cp.num_regs as usize + usize::from(is_new);
        if top > REG_WINDOW || top >= TAKE as usize {
            continue;
        }
        // The callee's upvalues, read through the caller's (or, for a
        // callee declared in the caller, the caller's own cells); one the
        // caller lacks is added to it when its parent can supply it.
        ups.clear();
        // Every variable the copy reads is the caller's own cell or one of
        // its upvalues; one it lacks is added (with what each enclosing
        // function needs to hand it on).
        ws.clear();
        for &i in &plan.used_ups {
            match cp
                .upvalues
                .get(i as usize)
                .and_then(|d| resolve(chain, lvl, *d))
            {
                Some(w) if w.0 <= depth => ws.push((i, w)),
                _ => break,
            }
        }
        if ws.len() != plan.used_ups.len() {
            continue;
        }
        for &(i, w) in &ws {
            if w.0 == depth {
                ups.push((i, UP_CELL | w.1));
                continue;
            }
            let k = match up_of.iter().position(|u| *u == Some(w)) {
                Some(k) => k,
                None => {
                    let d = if w.0 == depth - 1 {
                        UpvalueSource::ParentCell(w.1)
                    } else {
                        UpvalueSource::ParentUpvalue(ensure_up(chain, depth - 1, w))
                    };
                    chain[depth].upvalues.push(d);
                    up_of.push(Some(w));
                    up_of.len() - 1
                }
            };
            ups.push((i, k as u32));
        }
        // The `Mov`s that put arguments in place just before the call (no
        // branch landing among them or on the call) need only run for the
        // original call: the copy reads each one's source instead, a
        // register of the caller it writes nothing to.
        let moved;
        {
            srcs.clear();
            dsts.clear();
            let mut b = pc;
            while b > 0 && !targeted[b] {
                let ROp::Mov { dst, src } = reg.code[b - 1] else {
                    break;
                };
                // Only into a temp the call consumes (`Call`'s window is).
                let Some(i) = args.iter().position(|&a| a == dst | TAKE) else {
                    break;
                };
                if u32::from(dst) < num_locals {
                    break;
                }
                let s = src & !TAKE;
                if dsts.contains(&dst)
                    || s >= cbase
                    || s == fr
                    || args.iter().any(|&a| a & !TAKE == s)
                    || srcs.iter().any(|&(_, x)| x & !TAKE == s)
                {
                    break;
                }
                dsts.push(dst);
                srcs.push((i, src));
                b -= 1;
            }
            // Nor on the first of them.
            if targeted[b] {
                srcs.pop();
            }
            for (i, src) in srcs.iter().copied() {
                args[i] = src;
            }
            moved = srcs.len();
        }
        // Nothing reads the call's result: a return only leaves the call.
        let unread = !has_try && unread_after(&reg.code, &switches, pc + 1, dst);
        let site = inlines.len() as u32;
        let has_cut = plan.cut.iter().any(|&c| c);
        // An argument moves out of a dying temp only when the copy reads it
        // once (a leading argument load) and no cut may re-run the call.
        let arg_reg = |i: usize| -> Option<u16> {
            let take = !has_cut && !plan.needs_args && i < cp.direct_args.len();
            args.get(i).map(|&a| if take { a } else { a & !TAKE })
        };
        // A parameter the callee only reads is the argument's register
        // itself: the copy writes nothing below `cbase` before it returns,
        // so that register holds the argument throughout (and still does
        // for the original call, should a cut run it).
        let read_first =
            |l: u16| l < cp.entry_init && (cp.entry_init > 64 || cp.entry_mask >> l & 1 != 0);
        renamed.clear();
        renamed.resize(cp.ro_params.len(), None);
        for op in &cp.code {
            if let ROp::Arg { dst, idx } = *op {
                if cp.ro_params.get(dst as usize) == Some(&true) && !read_first(dst) {
                    renamed[dst as usize] = args.get(idx as usize).map(|&a| a & !TAKE);
                }
            }
        }
        let m = |r: u16| match renamed.get((r & !TAKE) as usize) {
            Some(&Some(a)) => a,
            _ => (cbase + (r & !TAKE)) | (r & TAKE),
        };
        let this_reg = has_this.then_some(this & !TAKE);
        let code = &cp.code;
        let n = code.len();
        // Room for the copy, its leading `Undef`s and its returns' pops.
        let room = n + cp.num_locals as usize + 8;
        let mut body: Vec<ROp> = Vec::with_capacity(room);
        let mut bpos: Vec<u32> = Vec::with_capacity(room);
        inline_pos.reserve(room);
        at.clear();
        at.resize(n + 1, 0);
        let mark = |inline_pos: &mut Vec<(u32, u32)>, cpc: usize| -> u32 {
            let cpos = cp.pos.get(cpc).copied().unwrap_or(NO_POS);
            inline_pos.push((site, cpos));
            INLINE_POS | (inline_pos.len() as u32 - 1)
        };
        // The callee's own variables start `undefined`, as in a fresh
        // frame, except parameters bound by the leading argument loads and
        // those the code writes before it reads them (the registers the
        // lean entry leaves alone, `RegProto::entry_init`).
        for l in 0..cp.num_locals.min(cp.num_regs as u32) as u16 {
            if read_first(l) && !cp.direct_args.contains(&l) {
                body.push(ROp::Undef { dst: m(l) });
                bpos.push(mark(&mut inline_pos, 0));
            }
        }
        let mut tables: Vec<SwitchTable> = Vec::new();
        let cmap = const_map
            .entry(cp.addr)
            .or_insert_with(|| vec![u32::MAX; cp.consts.len()]);
        let mut konst = |k: u32, consts: &mut Vec<Const>| -> u32 {
            let e = &mut cmap[k as usize];
            if *e == u32::MAX {
                consts.push(cp.consts[k as usize].clone());
                *e = consts.len() as u32 - 1;
            }
            *e
        };
        for cpc in 0..n {
            at[cpc] = body.len() as u32;
            if plan.dropped[cpc] {
                continue;
            }
            let p = mark(&mut inline_pos, cpc);
            if plan.cut[cpc] {
                body.push(ROp::InlineRet {
                    dst: m(0),
                    src: m(0),
                    target: FALLBACK,
                });
                bpos.push(p);
                continue;
            }
            if plan.exit[cpc] {
                // The callee's pc in its own code (once that is final,
                // `fix_exits` maps it there).
                body.push(ROp::InlineExit {
                    site,
                    pc: cpc as u32,
                    target: CONT,
                });
                bpos.push(p);
                continue;
            }
            let mut op = code[cpc].clone();
            let mut emit = |body: &mut Vec<ROp>, op: ROp| {
                body.push(op);
                bpos.push(p);
            };
            match op {
                ROp::Charge => {}
                ROp::Arg { dst, .. } if renamed.get(dst as usize).is_some_and(|r| r.is_some()) => {}
                ROp::Arg { dst, idx } => match arg_reg(idx as usize) {
                    Some(src) => emit(&mut body, ROp::Mov { dst: m(dst), src }),
                    None => emit(&mut body, ROp::Undef { dst: m(dst) }),
                },
                ROp::This { dst } if is_new => emit(
                    &mut body,
                    ROp::Mov {
                        dst: m(dst),
                        src: new_this,
                    },
                ),
                ROp::NewTarget { dst } if is_new => emit(
                    &mut body,
                    ROp::Mov {
                        dst: m(dst),
                        src: func & !TAKE,
                    },
                ),
                ROp::This { dst } => match this_reg {
                    Some(src) => emit(&mut body, ROp::Mov { dst: m(dst), src }),
                    None => emit(&mut body, ROp::Undef { dst: m(dst) }),
                },
                ROp::NewTarget { dst } => emit(&mut body, ROp::Undef { dst: m(dst) }),
                ROp::Ret { src } => {
                    for _ in 0..plan.handlers[cpc] {
                        emit(&mut body, ROp::PopTryHandler);
                    }
                    let ret = if unread {
                        ROp::InlineLeave { target: CONT }
                    } else if is_new {
                        ROp::InlineRetNew {
                            dst,
                            src: m(src),
                            this: new_this,
                            target: CONT,
                        }
                    } else {
                        ROp::InlineRet {
                            dst,
                            src: m(src),
                            target: CONT,
                        }
                    };
                    emit(&mut body, ret);
                }
                // The canonical slots start at the callee's own locals.
                ROp::PushTryHandler {
                    catch,
                    finally,
                    depth,
                } => emit(
                    &mut body,
                    ROp::PushTryHandler {
                        catch,
                        finally,
                        depth: cbase + cp.num_locals as u16 + depth - num_locals as u16,
                    },
                ),
                ROp::RetUndef | ROp::RetCompletion => {
                    for _ in 0..plan.handlers[cpc] {
                        emit(&mut body, ROp::PopTryHandler);
                    }
                    // A constructor's `return;` gives its `this`.
                    let ret = if unread {
                        ROp::InlineLeave { target: CONT }
                    } else if is_new {
                        ROp::InlineRet {
                            dst,
                            src: new_this,
                            target: CONT,
                        }
                    } else {
                        ROp::InlineRetUndef { dst, target: CONT }
                    };
                    emit(&mut body, ret);
                }
                _ => {
                    regs_mut(&mut op, &mut |r| *r = m(*r)).expect("copyable op");
                    consts_mut(&mut op, &mut |k| *k = konst(*k, consts));
                    let up = |idx: u32| ups.iter().find(|u| u.0 == idx).expect("mapped").1;
                    op = match op {
                        ROp::LoadUpvalue { dst, idx } => match up(idx) {
                            c if c & UP_CELL != 0 => ROp::LoadCell {
                                dst,
                                cell: c & !UP_CELL,
                            },
                            idx => ROp::LoadUpvalue { dst, idx },
                        },
                        ROp::StoreUpvalue { idx, src } => match up(idx) {
                            c if c & UP_CELL != 0 => ROp::StoreCell {
                                cell: c & !UP_CELL,
                                src,
                            },
                            idx => ROp::StoreUpvalue { idx, src },
                        },
                        ROp::StoreUpvalueChecked { idx, src } => match up(idx) {
                            c if c & UP_CELL != 0 => ROp::StoreCellChecked {
                                cell: c & !UP_CELL,
                                src,
                            },
                            idx => ROp::StoreUpvalueChecked { idx, src },
                        },
                        op => op,
                    };
                    match &mut op {
                        ROp::GetProp { ic, .. }
                        | ROp::SetProp { ic, .. }
                        | ROp::LoadGlobal { ic, .. } => {
                            *ic += ic_len as u32;
                        }
                        ROp::NewObjectTpl { tpl, .. } => {
                            // The template goes in the caller's table.
                            *tpl = *tpl_map.entry((cp.addr, *tpl)).or_insert_with(|| {
                                obj_tpls.push(cp.obj_tpls[*tpl as usize].clone());
                                obj_tpls.len() as u32 - 1
                            });
                        }
                        ROp::Switch { table, .. } => {
                            let mut t = cp.switches[*table as usize].clone();
                            for (k, _) in t.strs.iter_mut() {
                                *k = konst(*k, consts);
                            }
                            *table = (switches.len() + tables.len()) as u32;
                            tables.push(t);
                        }
                        _ => {}
                    }
                    emit(&mut body, op);
                }
            }
        }
        at[n] = body.len() as u32;
        // Local targets: callee pcs to body indices.
        for op in &mut body {
            if let Some(t) = rop_target_mut(op) {
                if *t != FALLBACK && *t != CONT {
                    *t = at[*t as usize];
                }
            }
            if let ROp::PushTryHandler { catch, .. } = op {
                *catch = at[*catch as usize];
            }
        }
        for t in &mut tables {
            for arm in arms_mut(t) {
                arm.target = at[arm.target as usize];
                // Copies carry no budget units (a budgeted run never enters).
                arm.units = 0;
            }
        }
        let first_table = switches.len();
        switches.extend(tables);
        ic_len += cp.ic_len;
        num_regs = num_regs.max(top as u16);
        unit.edges.entry(me).or_default().push(cp.addr);
        unit.tops.insert((me, site), top as u16);
        // The caller's own cells first (see `InlineSite::cell_ups`).
        ups.sort_by_key(|u| u.1 & UP_CELL == 0);
        let exit = plan.has_exit.then(|| {
            Box::new(InlineExitInfo {
                regs: (0..cp.num_regs)
                    .map(|r| match renamed.get(r as usize) {
                        Some(&Some(a)) => a,
                        _ => (cbase + r) | TAKE,
                    })
                    .collect(),
                args: plan
                    .needs_args
                    .then(|| args.iter().map(|&a| a & !TAKE).collect()),
                func: func & !TAKE,
                this: this_reg,
                dst,
                func_obj: cp.uses_arguments,
            })
        });
        inlines.push(InlineSite {
            addr: cp.addr,
            proto: std::cell::OnceCell::new(),
            lazy: Default::default(),
            cell_ups: ups.iter().filter(|u| u.1 & UP_CELL != 0).count(),
            ups: ups.as_slice().into(),
            call_pos: reg.pos[pc],
            seen: Default::default(),
            seen_at: Default::default(),
            seen_obj: Default::default(),
            exit,
        });
        sites.push(Site {
            pc,
            site,
            func,
            new_this: is_new.then_some(new_this),
            body,
            pos: bpos,
            tables: first_table..switches.len(),
            moved,
            has_exit: plan.has_exit,
        });
    }
    if sites.is_empty() {
        reg.switches = switches.into_boxed_slice();
        reg.inlines = inlines.into_boxed_slice();
        reg.inline_pos = inline_pos.into_boxed_slice();
        return;
    }
    unit.made.insert(me, first_site..inlines.len() as u32);
    let map = splice(reg, sites, &mut switches, &targeted);
    // Where each op of the function's own code is now (an exit of a copy of
    // it resumes there).
    let pm = unit
        .pcmaps
        .entry(me)
        .or_insert_with(|| (0..map.len() as u32).collect());
    for p in pm.iter_mut() {
        *p = map[*p as usize];
    }
    reg.switches = switches.into_boxed_slice();
    reg.num_regs = num_regs;
    reg.ic = (0..ic_len)
        .map(|_| crate::bytecode::IcEntry::new())
        .collect();
    reg.inlines = inlines.into_boxed_slice();
    reg.inline_pos = inline_pos.into_boxed_slice();
}

/// A local target meaning the original call op.
const FALLBACK: u32 = u32::MAX - 1;
/// A local target meaning the op after the original call.
const CONT: u32 = u32::MAX;

fn arms_mut(t: &mut SwitchTable) -> impl Iterator<Item = &mut crate::reg::SwitchArm> {
    t.dense
        .iter_mut()
        .chain(t.nums.iter_mut().map(|(_, a)| a))
        .chain(t.strs.iter_mut().map(|(_, a)| a))
        .chain(std::iter::once(&mut t.default))
}

/// Which ops of `code` something other than falling through reaches: a
/// branch, a handler, a switch arm or a loop kernel's exit.
fn targeted(code: &[ROp], switches: &[SwitchTable], resume: &[(u32, u32)]) -> Vec<bool> {
    let mut t = vec![false; code.len() + 1];
    let mut mark = |x: u32| {
        if let Some(b) = t.get_mut(x as usize) {
            *b = true;
        }
    };
    for op in code {
        if let Some(x) = rop_target_mut(&mut op.clone()) {
            mark(*x);
        }
        if let ROp::PushTryHandler { catch, finally, .. } = op {
            mark(*catch);
            mark(*finally);
        }
    }
    for tab in switches {
        for arm in tab
            .dense
            .iter()
            .chain(tab.nums.iter().map(|(_, a)| a))
            .chain(tab.strs.iter().map(|(_, a)| a))
            .chain(std::iter::once(&tab.default))
        {
            mark(arm.target);
        }
    }
    for &(_, x) in resume {
        mark(x);
    }
    t
}

/// Put each site's guard and body in front of its call op, and move every
/// original target to where its op went.
///
/// Returns where each op of the old code went (an argument move or callee
/// load the guard took in, to the guard).
fn splice(
    reg: &mut RegProto,
    sites: Vec<Site>,
    switches: &mut [SwitchTable],
    targeted: &[bool],
) -> Vec<u32> {
    let old = std::mem::take(&mut reg.code);
    let old_costs = std::mem::take(&mut reg.costs);
    let old_pos = std::mem::take(&mut reg.pos);
    let n = old.len();
    let first_site_table = sites.first().map_or(switches.len(), |s| s.tables.start);
    let mut map = vec![0u32; n + 1];
    let mut out: Vec<ROp> =
        Vec::with_capacity(n + sites.iter().map(|s| s.body.len() + 1).sum::<usize>());
    let mut costs: Vec<u32> = Vec::with_capacity(out.capacity());
    let mut pos: Vec<u32> = Vec::with_capacity(out.capacity());
    let mut orig: Vec<bool> = Vec::with_capacity(out.capacity());
    let mut sites = sites.into_iter().peekable();
    for (pc, op) in old.into_iter().enumerate() {
        map[pc] = out.len() as u32;
        if sites.peek().is_some_and(|s| s.pc == pc) {
            let s = sites.next().expect("peeked");
            // The argument moves go behind the copy, in front of the call.
            let at = out.len() - s.moved;
            let moved: Vec<(ROp, u32, u32)> = out
                .drain(at..)
                .zip(costs.drain(at..))
                .zip(pos.drain(at..))
                .map(|((o, c), p)| (o, c, p))
                .collect();
            orig.truncate(at);
            // A call whose callee is loaded from an upvalue just before it
            // (and consumed by it) has the load fused into the guard
            // (`ROp::InlineCallUp`): the guard takes the load's place, its
            // cost and its position.
            let fused = match (out.last(), orig.last()) {
                (Some(&ROp::LoadUpvalue { dst, idx }), Some(true))
                    if s.new_this.is_none()
                        && !s.has_exit
                        && s.func & TAKE != 0
                        && dst == s.func & !TAKE
                        && !targeted[pc - s.moved] =>
                {
                    Some(idx)
                }
                _ => None,
            };
            let (cost, at) = match fused {
                Some(_) => {
                    out.pop();
                    orig.pop();
                    let at = pos.pop().unwrap_or(NO_POS);
                    (costs.pop().unwrap_or(0), at)
                }
                None => (0, old_pos[pc]),
            };
            // The ops the guard went in front of (or took in) resume at it.
            let guard = out.len() as u32;
            let first = pc - s.moved - usize::from(fused.is_some());
            for m in &mut map[first..pc] {
                *m = guard;
            }
            let start = out.len() as u32 + 1;
            let fallback = start + s.body.len() as u32;
            let call = fallback + s.moved as u32;
            out.push(match (s.new_this, fused) {
                (Some(this), _) => ROp::InlineNew {
                    func: s.func,
                    this,
                    site: s.site,
                    fail: fallback,
                },
                (None, Some(idx)) => ROp::InlineCallUp {
                    func: s.func & !TAKE,
                    idx,
                    site: s.site,
                    fail: fallback,
                },
                (None, None) => ROp::InlineCall {
                    func: s.func,
                    site: s.site,
                    fail: fallback,
                },
            });
            costs.push(cost);
            pos.push(at);
            orig.push(false);
            for (mut bop, p) in s.body.into_iter().zip(s.pos) {
                if let Some(t) = rop_target_mut(&mut bop) {
                    *t = match *t {
                        FALLBACK => fallback,
                        CONT => call + 1,
                        local => start + local,
                    };
                }
                if let ROp::PushTryHandler { catch, .. } = &mut bop {
                    *catch += start;
                }
                out.push(bop);
                costs.push(0);
                pos.push(p);
                orig.push(false);
            }
            for t in &mut switches[s.tables] {
                for arm in arms_mut(t) {
                    arm.target += start;
                }
            }
            for (o, c, p) in moved {
                out.push(o);
                costs.push(c);
                pos.push(p);
                orig.push(true);
            }
            debug_assert_eq!(out.len() as u32, call);
        }
        out.push(op);
        costs.push(old_costs[pc]);
        pos.push(old_pos[pc]);
        orig.push(true);
    }
    map[n] = out.len() as u32;
    for (op, _) in out.iter_mut().zip(&orig).filter(|(_, o)| **o) {
        if let ROp::PushTryHandler { catch, finally, .. } = op {
            if *catch != u32::MAX {
                *catch = map[*catch as usize];
            }
            if *finally != u32::MAX {
                *finally = map[*finally as usize];
            }
            continue;
        }
        if let Some(t) = rop_target_mut(op) {
            *t = map[*t as usize];
        }
    }
    for (_, rpc) in reg.kernel_resume.iter_mut() {
        *rpc = map[*rpc as usize];
    }
    for t in &mut switches[..first_site_table] {
        for arm in arms_mut(t) {
            arm.target = map[arm.target as usize];
        }
    }
    reg.code = out;
    reg.costs = costs.into_boxed_slice();
    reg.pos = pos.into_boxed_slice();
    map
}
