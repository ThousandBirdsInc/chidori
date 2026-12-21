//! Register bytecode tier (docs/js-performance-roadmap.md §3.5): translate a
//! whole eligible function body from the stack bytecode into a register
//! program executed by `Vm::run_reg_frame` (exec.rs) — no operand stack, no
//! per-value push/pop traffic, and one dispatch where the stack machine pays
//! two or three (`LoadLocal a; LoadLocal b; Add; StoreLocal c` is a single
//! `Add { dst: c, a, b }`).
//!
//! The model mirrors the loop-kernel tier's discipline (kernel.rs), applied
//! to BOXED values over the whole body instead of unboxed `f64`s over loop
//! regions:
//!
//! - **Same helpers, same semantics.** Every register op calls the SAME
//!   `Vm` helper as its stack twin (`op_add`, `Vm::arith`, `cmp_values`,
//!   `get_prop`/`put_value`, the inline-cache fast paths, `call_valuevec`,
//!   …), so coercion order, thrown errors, and observable effects are
//!   identical by construction. The translation changes only WHERE operands
//!   live (indexed registers instead of a stack), never what runs.
//! - **Whole-function eligibility.** Translation is all-or-nothing per
//!   function: any op outside the translated subset (`with`/direct-`eval`
//!   scope machinery, class `super`/private elements, suspension ops, …)
//!   declines the function and it keeps the stack interpreter.
//! - **Loop kernels EMBED** (docs §6.10.2/§6.18): `Op::LoopKernel` becomes
//!   [`ROp::LoopKernel`] followed by its translated fallback twin, so a
//!   kernel-carrying glue function no longer forfeits the register tier.
//!   The unboxed kernel stays in charge of its loop when its guard passes;
//!   exits and bails materialize into canonical registers (on top of the
//!   header's base depth) and resume at mapped register pcs
//!   ([`RegProto::kernel_resume`]).
//! - **Registers are `frame.locals`.** Register `0..num_locals` ARE the
//!   localized bindings (same slots, same TDZ marker); `num_locals..` are the
//!   canonical homes of the stack machine's operand-stack depths. A frame
//!   running in register mode is an ordinary `Frame` — the GC tracer, the
//!   frame pool, `arguments`, cells, and upvalues all work unchanged.
//! - **Determinism.** The register program is compiled from the final stack
//!   bytecode at compile finish — a pure function of the source. Execution
//!   order of every observable operation is identical to the stack path
//!   (gated by the reg-on/off differential corpus in `tests/reg.rs`), so the
//!   replay journal is byte-identical either way. Unlike the kernel tiers,
//!   the register tier stays ON under an op budget: [`RegProto::costs`]
//!   charges each register op its EXACT stack-op units, so a budgeted run
//!   drains — and exhausts — identically on both tiers (gated by the
//!   budget-sweep and corpus budget differentials in `tests/reg.rs`).
//!
//! # Translation scheme
//!
//! A virtual stack of [`Entry`] values abstract-interprets the stack code.
//! The entry at depth `d` is either **canonical** (its value lives in
//! register `canon(d) = num_locals + d`) or **lazy** — a reference to a
//! local register, a constant, or a keyword value (`undefined`, `this`, …)
//! that has not been materialized. Lazy entries make the classic stack
//! shuffle free: `LoadLocal` emits NOTHING; the consuming op reads the local
//! register directly.
//!
//! Soundness of lazy references:
//! - A `Local(l)` entry aliases a MUTABLE register, so every op that writes
//!   local `l` first flushes any live `Local(l)` entries to their canonical
//!   slots (the stack machine's push took a copy at push time; the flush
//!   reproduces it). Locals are unaliasable outside the frame (that is what
//!   the localization pass proved), so explicit local-writing ops are the
//!   ONLY writers.
//! - A `Reg(r)` entry (created by `Dup` of a canonical entry) may only alias
//!   a register BELOW its own depth: results always land at `canon(top)`,
//!   which can only revisit `r` after the aliasing entry itself was consumed.
//! - At every branch, jump target, and label fall-in the whole virtual stack
//!   is flushed to canonical form, so control-flow joins agree on where every
//!   live value lives regardless of path.
//!
//! TDZ: reads of locals that MIGHT hold the `Uninitialized` marker emit an
//! explicit [`ROp::TdzCheck`]; a small forward dataflow (intersection at
//! joins, to a fixpoint) proves most reads — every loop variable after its
//! init — never need one, so they alias with zero checks where the stack
//! machine re-checks on every `LoadLocal`.

use std::collections::HashMap;

use crate::bytecode::{CmpOp, IcEntry, Op};
use crate::exec::ArithKind;

/// One of the eight `typeof` result names, held as its index in
/// [`TYPEOF_NAMES`]: one byte, where a string reference would be sixteen and
/// would set the size (and alignment) of every [`ROp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeofTag(u8);

const TYPEOF_NAMES: [&str; 8] = [
    "undefined",
    "object",
    "boolean",
    "number",
    "string",
    "symbol",
    "function",
    "bigint",
];

impl TypeofTag {
    /// The tag for `s`, when `s` is a `typeof` result name.
    pub fn of(s: &str) -> Option<TypeofTag> {
        TYPEOF_NAMES
            .iter()
            .position(|n| *n == s)
            .map(|i| TypeofTag(i as u8))
    }
    /// The name, equal by content to what `Value::type_of` returns.
    #[inline]
    pub fn name(self) -> &'static str {
        TYPEOF_NAMES[self.0 as usize & 7]
    }
    /// Whether `typeof v` is this tag's name: the same answer as comparing
    /// `v.type_of()` with [`TypeofTag::name`], read off the value's kind
    /// rather than by comparing the names' bytes.
    #[inline]
    pub fn matches(self, v: &crate::value::Value) -> bool {
        use crate::value::Value;
        let t = match v {
            Value::Undefined | Value::Uninitialized | Value::Hole => 0,
            Value::Null => 1,
            Value::Bool(_) => 2,
            Value::Number(_) => 3,
            Value::String(_) => 4,
            Value::Symbol(_) => 5,
            Value::BigInt(_) => 7,
            Value::Object(o) => {
                if o.borrow().is_callable() {
                    6
                } else {
                    1
                }
            }
        };
        debug_assert_eq!(t == self.0, v.type_of() == self.name());
        t == self.0
    }
}

/// Compiled register program for one function. Stored on
/// [`crate::bytecode::FuncProto::reg`]; executed by `Vm::run_reg_frame`.
#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub struct RegProto {
    pub code: Vec<ROp>,
    /// Per-op budget charge, index-parallel to `code`: the EXACT number of
    /// final stack-bytecode ops this register op stands for, so a budgeted
    /// run drains and exhausts identically on both tiers.
    ///
    /// The charge is hard-checked before the op runs: `budget < cost`
    /// throws the budget-exceeded RangeError WITHOUT executing it, exactly
    /// where the stack loop's per-op check would have fired — no observable
    /// op (user code, throw, heap write, host effect) can run that the
    /// stack tier would not have reached. PURE stack ops (elided lazy
    /// loads, a fused window's trailing `Swap`) accumulate into the next
    /// anchor's charge on the same path — or a [`ROp::Charge`] at a
    /// fall-through join — which is exact both ways: between a pure stack
    /// op and the next anchor nothing observable runs, so dying at the
    /// anchor's check is indistinguishable from dying mid-pures, and a
    /// window's trailing units are charged only after its user-visible part
    /// (a getter inside the fused method-call window) already ran, with the
    /// budget it would have seen on the stack tier.
    ///
    /// Termination stays guaranteed: every control op (branch, jump,
    /// return) is an anchor with cost >= 1, so no cycle executes at 0.
    pub costs: Box<[u32]>,
    /// Total register-file size: `num_locals` localized bindings followed by
    /// the canonical operand slots. `Frame.locals` is resized to this on
    /// register-mode entry.
    pub num_regs: u16,
    /// Set when the function's arguments are read only by a leading run of
    /// [`ROp::Arg`] ops, one per parameter in order: the destination
    /// register of each. A direct call then moves the arguments straight
    /// into those registers and enters after the run, instead of filling
    /// the frame's argument buffer and copying each one out. `None` when
    /// anything else can observe the arguments (`arguments`, a rest
    /// parameter, a later or out-of-order read) or the run is a jump target.
    /// The skipped ops carry budget units: a call under an op budget charges
    /// their exact total before binding, and takes the ordinary entry when
    /// the budget cannot cover it.
    pub direct_args: Option<Box<[u16]>>,
    /// The budget units of the argument loads a direct call skips (the sum
    /// of their `costs`); 0 without `direct_args`.
    pub direct_units: u32,
    /// Whether, and how, the register loop may enter a call of this
    /// function on its lean path, which sets up only what the function can
    /// use of a frame and scrubs only what it can have touched, registers
    /// aside (a pooled frame is blank otherwise; see [`RegProto::entry_init`]
    /// for the registers):
    /// * [`LEAN_NONE`]: it may not. The function has an `arguments`
    ///   object or a function kernel (the compiler clears the class for
    ///   those), or its code suspends or declares globals.
    /// * [`LEAN_REGS`]: the code keeps to the registers, the function,
    ///   `this` and `new.target`.
    /// * [`LEAN_FRAME`]: it also uses the argument buffer, try-handlers
    ///   with their parked completions, or for-in enumerators, which are
    ///   cleared when it leaves.
    /// * [`LEAN_CELLS`]: as [`LEAN_FRAME`], and the function has cells
    ///   (the compiler raises the class to this when it has any): the lean
    ///   entry gives the frame its cells as the ordinary one does, and
    ///   leaving gives them back.
    pub lean: u8,
    /// How many leading registers the lean entry resets to `undefined`:
    /// one past the highest localized binding the code may read before
    /// writing it ([`crate::localize::Localized::entry_init`]). A lean call
    /// enters a pooled frame whose registers may still hold an earlier
    /// call's values (`Frame::stale`); every register at or above this is
    /// written before it is read: a later binding by its first store, an
    /// operand slot by the op that pushes it.
    pub entry_init: u16,
    /// When `entry_init` is at most 64: the registers below it the lean
    /// entry resets, one bit each
    /// ([`crate::localize::Localized::entry_mask`]); the code writes the
    /// others before it reads them too. Above 64 every register below
    /// `entry_init` is reset.
    pub entry_mask: u64,
    /// Whether the lean entry has more to do than bind the arguments:
    /// registers to reset (`entry_init`) or cells to give the frame
    /// ([`LEAN_CELLS`]). Set by the compiler.
    pub entry_work: bool,
    /// Inline-cache entries for `GetProp`/`SetProp`/`LoadGlobal` sites,
    /// indexed by the op's `ic` payload. Same key-verified discipline as
    /// [`crate::bytecode::FuncProto::ic`].
    #[serde(with = "crate::codecache::ic_len")]
    pub ic: Box<[IcEntry]>,
    /// Per-op source position, index-parallel to `code`: the
    /// [`crate::bytecode::FuncProto::pos`] entry of the stack op each
    /// register op was translated from, so a throw on this tier reports the
    /// same statement/call-site position as the stack tier. Empty when the
    /// input carried no position table.
    pub pos: Box<[u32]>,
    /// Kernel resume map for embedded loop kernels ([`ROp::LoopKernel`]):
    /// `(stack ip, register pc)` pairs, sorted by stack ip, for every
    /// `KOp::Exit` target of every kernel in the function. Each such ip is
    /// forced to be a LABEL during translation, so its register pc receives
    /// exactly the canonical state the kernel's exit materialization writes
    /// (operand shape into `canon(d)` registers). Empty for kernel-free
    /// functions.
    pub kernel_resume: Box<[(u32, u32)]>,
    /// Jump tables of the [`ROp::Switch`] ops, indexed by the op's `table`.
    pub switches: Box<[SwitchTable]>,
    /// The calls expanded in place by inline.rs, indexed by the `site` of
    /// their [`ROp::InlineCall`]. Kept in the compiled-code cache with each
    /// site's function named by its place in the cache file
    /// ([`crate::codecache::LazyCallee`]), so a program read back from it
    /// runs its expanded calls as a fresh compile does.
    pub inlines: Box<[InlineSite]>,
    /// Where an op of an expanded body stands in the function it was copied
    /// from: the [`RegProto::pos`] entry of such an op is
    /// `INLINE_POS | k`, and entry `k` here is `(site, position in the
    /// callee)` ([`NO_POS`] for none). A throw there reports the callee's
    /// frame at that position, then this one at the call.
    pub inline_pos: Box<[(u32, u32)]>,
}

/// One call expanded in place ([`RegProto::inlines`]). Its compiled-code
/// cache form (`codecache.rs`) keeps what the copy was made from; the
/// guard's memory of what it last let through starts empty.
#[derive(Debug)]
pub struct InlineSite {
    /// The address of the function whose body was copied, while the unit
    /// is being rewritten.
    pub addr: usize,
    /// That function (set once the whole unit is rewritten). Stored in the
    /// compiled-code cache as the function's index in the file.
    pub proto: std::cell::OnceCell<std::rc::Rc<crate::bytecode::FuncProto>>,
    /// For a site read back from the compiled-code cache: the function
    /// `proto` is to be, found the first time the guard asks
    /// ([`InlineSite::callee`]), which then lets go of the cache file.
    pub lazy: std::cell::RefCell<Option<crate::codecache::LazyCallee>>,
    /// `(callee upvalue, caller upvalue)`: the captured variables the copy
    /// reads through the caller's upvalue of the same variable. The guard
    /// checks each pair holds the same cell. The first `cell_ups` pairs
    /// name cells of the caller's own frame (`inline::UP_CELL`).
    pub ups: Box<[(u32, u32)]>,
    /// How many of `ups` lead it, naming the caller's own cells.
    pub cell_ups: usize,
    /// The position of the original call.
    pub call_pos: u32,
    /// The last callee and caller closures the guard let through. Both
    /// hold their captured variables for good, so the pair decides every
    /// check but the caller's own cells (`ups[..cell_ups]`), which a frame
    /// can replace. Weak: a closure freed and another made in its place
    /// never matches a stale entry.
    pub seen: std::cell::RefCell<(
        std::rc::Weak<crate::value::BytecodeFunction>,
        std::rc::Weak<crate::value::BytecodeFunction>,
    )>,
    /// The addresses of `seen`'s pair, for the guard to compare without a
    /// borrow (`seen` keeps both allocations, so no other closure can come
    /// to have either address while they are here).
    pub seen_at: std::cell::Cell<(usize, usize)>,
    /// The heap slot of the function object whose closure `seen.0` is,
    /// with the caller's address and the slot epoch
    /// ([`crate::gc::slot_epoch`]) the guard let it through at: until
    /// slots are freed the slot holds that same function, so a callee in
    /// it passes without a look inside (but for the caller's own cells).
    pub seen_obj: std::cell::Cell<(usize, usize, u64)>,
    /// What an [`ROp::InlineExit`] in the copy needs to make the callee's
    /// frame (`None` when the copy has none).
    pub exit: Option<Box<InlineExitInfo>>,
}

impl InlineSite {
    /// The function whose body was copied here, when it is known: always
    /// after a compile; for a site read back from the compiled-code cache,
    /// once the cache has read the function that holds it (until then no
    /// closure of it can exist, so no guard can want it).
    #[inline]
    pub fn callee(&self) -> Option<&std::rc::Rc<crate::bytecode::FuncProto>> {
        if let Some(p) = self.proto.get() {
            return Some(p);
        }
        let p = self.lazy.borrow().as_ref()?.resolve()?;
        *self.lazy.borrow_mut() = None;
        Some(self.proto.get_or_init(|| p))
    }
}

/// How a copy's state becomes a frame of its callee ([`ROp::InlineExit`]).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct InlineExitInfo {
    /// Per callee register: the caller register holding it, tagged
    /// [`TAKE`] when it is the copy's own (it moves into the frame) and
    /// not when it is an argument the copy reads in place (it is copied).
    pub regs: Box<[u16]>,
    /// The registers of the call's arguments, when the frame's code after
    /// an exit may read them as arguments (`Frame::args`).
    pub args: Option<Box<[u16]>>,
    /// The call's callee register (it holds the closure the guard let
    /// through), and its `this` register (`None`: `undefined`).
    pub func: u16,
    pub this: Option<u16>,
    /// The call's destination register.
    pub dst: u16,
    /// Whether the frame keeps its function object (`arguments.callee`).
    pub func_obj: bool,
}

/// Marks a [`RegProto::pos`] entry of an expanded body's op.
pub const INLINE_POS: u32 = 0x8000_0000;
/// No position (in [`RegProto::inline_pos`]).
pub const NO_POS: u32 = u32::MAX;

/// Where one outcome of a [`ROp::Switch`] goes, and what it costs.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwitchArm {
    /// Absolute index into [`RegProto::code`].
    pub target: u32,
    /// Budget units of the compares after the first that the run would
    /// have executed to get here (the first one's are the `Switch` op's own
    /// charge in [`RegProto::costs`]).
    pub units: u32,
}

/// The jump table of one [`ROp::Switch`]: a run of strict-equality compares
/// of one register against number and string constants, each branching when
/// equal. Strict equality with such a constant is only ever true for a
/// value of the constant's own type, so numbers and strings are looked up
/// separately; among equal constants the earliest compare wins, as it
/// would in the run.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct SwitchTable {
    /// `dense[v]` is the outcome for the integer `v` (`0` covers `-0` too:
    /// they are strictly equal). A `v` that is no case holds `default`.
    pub dense: Box<[SwitchArm]>,
    /// Number constants `dense` does not cover, in compare order.
    pub nums: Box<[(f64, SwitchArm)]>,
    /// String constants (const-table indices), in compare order.
    pub strs: Box<[(u32, SwitchArm)]>,
    /// No compare matched: the op after the run.
    pub default: SwitchArm,
}

/// Shortest run of compares worth a table.
const SWITCH_MIN: usize = 3;
/// Integer case constants up to this are looked up by index.
const SWITCH_DENSE_MAX: f64 = 255.0;

/// The register, constant and target of a compare that branches exactly
/// when its register strictly equals a number or string constant.
fn switch_case(op: &ROp, consts: &[crate::bytecode::Const]) -> Option<(u16, u32, u32)> {
    use crate::bytecode::Const;
    match op {
        ROp::CmpBrK {
            cmp,
            a,
            konst,
            if_true,
            target,
        } if matches!(
            (cmp, if_true),
            (CmpOp::StrictEq, true) | (CmpOp::StrictNe, false)
        ) && matches!(
            consts.get(*konst as usize),
            Some(Const::Number(_) | Const::String(_))
        ) =>
        {
            Some((*a, *konst, *target))
        }
        _ => None,
    }
}

/// Replace the first compare of each run of [`SWITCH_MIN`] or more
/// consecutive [`switch_case`] compares of one register (a `switch`
/// statement, or `x === 1 || x === 2 || ...`) with a [`ROp::Switch`] that
/// goes straight to the matching compare's target, or past the run when
/// none matches. The rest of the run stays where it is, for a jump that
/// lands inside it.
///
/// The compares run nothing and cannot throw, and each reads the same
/// register, so deciding them together is unobservable. Budget: the op
/// keeps the first compare's charge as its own, and each outcome carries
/// the charges of the further compares the run would have executed to
/// reach it, which the op charges before it jumps — a run that the stack
/// tier would have abandoned part-way for lack of budget is abandoned here
/// too, before anything else runs.
fn build_switches(
    code: &mut [ROp],
    costs: &[u32],
    consts: &[crate::bytecode::Const],
) -> Vec<SwitchTable> {
    use crate::bytecode::Const;
    let mut tables = Vec::new();
    let mut i = 0;
    while i < code.len() {
        let Some((reg, ..)) = switch_case(&code[i], consts) else {
            i += 1;
            continue;
        };
        let mut n = 1;
        while matches!(code.get(i + n).and_then(|op| switch_case(op, consts)), Some((r, ..)) if r == reg)
        {
            n += 1;
        }
        if n < SWITCH_MIN {
            i += n;
            continue;
        }
        let default = SwitchArm {
            target: (i + n) as u32,
            units: costs[i + 1..i + n].iter().sum(),
        };
        let mut dense: Vec<SwitchArm> = Vec::new();
        let mut nums: Vec<(f64, SwitchArm)> = Vec::new();
        let mut strs: Vec<(u32, SwitchArm)> = Vec::new();
        for j in 0..n {
            let (_, konst, target) = switch_case(&code[i + j], consts).expect("in the run");
            let arm = SwitchArm {
                target,
                units: costs[i + 1..=i + j].iter().sum(),
            };
            match &consts[konst as usize] {
                Const::Number(x) if x.fract() == 0.0 && (0.0..=SWITCH_DENSE_MAX).contains(x) => {
                    let v = *x as usize;
                    if dense.len() <= v {
                        dense.resize(v + 1, default);
                    }
                    // A repeated constant never gets past its first compare.
                    if dense[v] == default {
                        dense[v] = arm;
                    }
                }
                // `x === NaN` is never true.
                Const::Number(x) if x.is_nan() => {}
                Const::Number(x) => nums.push((*x, arm)),
                _ => strs.push((konst, arm)),
            }
        }
        code[i] = ROp::Switch {
            a: reg,
            table: tables.len() as u32,
        };
        tables.push(SwitchTable {
            dense: dense.into_boxed_slice(),
            nums: nums.into_boxed_slice(),
            strs: strs.into_boxed_slice(),
            default,
        });
        i += n;
    }
    tables
}

/// Bit set on a SOURCE register-index field when the operand is consumed
/// from a dying stack temp: the interpreter MOVES the value out
/// (`mem::take`) instead of cloning it, eliding an `Rc` round-trip per
/// operand. The translator sets it only via [`Emitter::pop_reg_take`] — a
/// popped virtual-stack entry whose value lives in its canonical register
/// (never a `Local`, whose binding survives, and never a `Reg` alias,
/// whose value is shared with a live lower slot). After a pop that
/// position's canonical register is dead until a later push writes it
/// fresh, so the `Undefined` left behind is unobservable. Only fields
/// their interpreter arm reads through the take-aware `rd!` may carry the
/// bit; by-reference reads (`Cmp`, the branch tests) never do.
/// [`translate`] declines the rare function needing >= 0x8000 registers.
pub const TAKE: u16 = 0x8000;

/// Size of the register window the interpreter addresses without bounds
/// checks (a power of two: indices are masked to it). A function needing
/// more registers stays on the stack tier.
pub const REG_WINDOW: usize = 256;

// `ROp::CallRegs` fills the op's 16 bytes exactly; a field more would grow
// every op of every function.
const _: () = assert!(std::mem::size_of::<ROp>() == 16);

/// Unary value ops sharing one register shape (`dst = op(src)`).
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RUnary {
    Neg,
    Pos,
    ToNumeric,
    Inc,
    Dec,
    BitNot,
    Not,
    Typeof,
    ToStr,
    ToKey,
}

/// Property-definition kinds sharing one register shape (`DefineProp`),
/// mapping 1:1 onto the six stack `Define*` ops.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefKind {
    Field,
    Method,
    Getter,
    Setter,
    MethodGetter,
    MethodSetter,
}

/// The register instruction set. `dst`/`src`/operand fields index the
/// frame's register file (`frame.locals`); `target` fields are absolute
/// indices into [`RegProto::code`]; `name`/`konst`/`idx` fields index the
/// function's const table exactly like their stack twins.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub enum ROp {
    // ---- moves / constants / frame values ----
    /// Embedded loop kernel (§6.10.2): attempt the unboxed kernel at
    /// `FuncProto::kernels[kernel]`. Guard declined (or an op budget is
    /// installed — kernels stay off under a budget, matching the stack
    /// tier) → fall through to the translated FALLBACK twin emitted
    /// immediately after this op. A kernel exit/bail materializes locals +
    /// the operand shape into canonical registers and jumps to the mapped
    /// pc ([`RegProto::kernel_resume`]). Budget-pure: its stack op's unit
    /// is carried by the fallback twin.
    LoopKernel {
        kernel: u32,
        /// Operand depth at the loop header (an enclosing construct — e.g. a
        /// for-of iterator — may hold live operands below the loop). Exit
        /// shapes materialize ON TOP of this base: the runtime writes shape
        /// slot `d` to `canon(base + d)`.
        base: u16,
    },
    /// Pure budget landing: runs nothing; exists so stranded pure stack-op
    /// units on a fall-through edge into a label are charged on that path
    /// (jump-in paths charged theirs at their control op). Its units live
    /// in [`RegProto::costs`] like any anchor's.
    Charge,
    Mov {
        dst: u16,
        src: u16,
    },
    Const {
        dst: u16,
        idx: u32,
    },
    Undef {
        dst: u16,
    },
    Null {
        dst: u16,
    },
    Bool {
        dst: u16,
        v: bool,
    },
    Hole {
        dst: u16,
    },
    This {
        dst: u16,
    },
    NewTarget {
        dst: u16,
    },
    Arg {
        dst: u16,
        idx: u32,
    },
    RestArgs {
        dst: u16,
        from: u32,
    },
    Arguments {
        dst: u16,
    },
    /// `Op::ArgsLength`: the argument count, without an arguments object.
    ArgsLength {
        dst: u16,
    },
    /// `Op::ArgsGet`: `arguments[key]`, without an arguments object.
    ArgsGet {
        dst: u16,
        key: u16,
    },
    /// OrdinaryCallBindThis (sloppy): rebind `regs[reg]` in place.
    BindThisSloppy {
        reg: u16,
    },

    // ---- locals (registers 0..num_locals) ----
    /// Throw a ReferenceError if `regs[src]` is the TDZ marker. Emitted only
    /// where the init dataflow could not prove the read safe.
    TdzCheck {
        src: u16,
    },
    StoreLocalChecked {
        local: u16,
        src: u16,
    },
    InitLocalTdz {
        local: u16,
    },
    /// Statement-position `i++`/`--i` on a local (mirror of
    /// `Op::IncLocalStmt`, TDZ check included).
    IncLocal {
        local: u16,
        dec: bool,
    },

    // ---- cells / upvalues ----
    LoadCell {
        dst: u16,
        cell: u32,
    },
    StoreCell {
        cell: u32,
        src: u16,
    },
    StoreCellChecked {
        cell: u32,
        src: u16,
    },
    InitCell {
        cell: u32,
        src: u16,
    },
    InitCellTdz {
        cell: u32,
    },
    IncCell {
        cell: u32,
        dec: bool,
    },
    LoadCellInit {
        src: u32,
        dest: u32,
    },
    AddCellK {
        dst: u16,
        cell: u32,
        konst: u32,
    },
    ArithCellK {
        kind: ArithKind,
        dst: u16,
        cell: u32,
        konst: u32,
    },
    CmpBrCellK {
        cmp: CmpOp,
        cell: u32,
        konst: u32,
        if_true: bool,
        target: u32,
    },
    LoadUpvalue {
        dst: u16,
        idx: u32,
    },
    StoreUpvalue {
        idx: u32,
        src: u16,
    },
    StoreUpvalueChecked {
        idx: u32,
        src: u16,
    },

    // ---- globals ----
    LoadGlobal {
        dst: u16,
        name: u32,
        ic: u32,
    },
    StoreGlobal {
        name: u32,
        src: u16,
    },
    LoadGlobalTypeof {
        dst: u16,
        name: u32,
    },
    DeclareGlobal {
        name: u32,
        deletable: bool,
    },
    CanDeclareGlobalFunc {
        name: u32,
    },
    DefineGlobalFunc {
        name: u32,
        deletable: bool,
        src: u16,
    },

    // ---- arithmetic / unary / comparison ----
    Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    AddK {
        dst: u16,
        a: u16,
        konst: u32,
    },
    Arith {
        kind: ArithKind,
        dst: u16,
        a: u16,
        b: u16,
    },
    ArithK {
        kind: ArithKind,
        dst: u16,
        a: u16,
        konst: u32,
    },
    Unary {
        kind: RUnary,
        dst: u16,
        src: u16,
    },
    /// Mirror of `Op::Await`: suspend the frame on the value in `src`. The
    /// frame leaves the register loop whole (`Flow::Suspend`) with `ip` at
    /// the op after this one; when it is resumed the awaited result is
    /// written to `dst` and execution continues there. A rejection is
    /// delivered as a throw at this op. Registers are the frame's `locals`,
    /// so everything live across the suspension is already in the frame.
    Await {
        dst: u16,
        src: u16,
    },
    Cmp {
        cmp: CmpOp,
        dst: u16,
        a: u16,
        b: u16,
    },
    InstanceOf {
        dst: u16,
        a: u16,
        b: u16,
    },

    // ---- control flow ----
    Jmp {
        target: u32,
    },
    BrTrue {
        src: u16,
        target: u32,
    },
    BrFalse {
        src: u16,
        target: u32,
    },
    /// `&&`: branch when falsy keeping the value (fallthrough abandons it).
    BrFalsyKeep {
        src: u16,
        target: u32,
    },
    /// `||`: branch when truthy keeping the value.
    BrTruthyKeep {
        src: u16,
        target: u32,
    },
    /// `??`: branch when NOT nullish keeping the value.
    BrNotNullishKeep {
        src: u16,
        target: u32,
    },
    /// Optional-chain short-circuit: when nullish, overwrite with `undefined`
    /// and branch (the value survives on both edges).
    BrNullishUndef {
        reg: u16,
        target: u32,
    },
    CmpBr {
        cmp: CmpOp,
        a: u16,
        b: u16,
        if_true: bool,
        target: u32,
    },
    /// `dst = a <cmp> consts[konst]`: a compare whose right operand is a
    /// constant, read from the const table instead of a register.
    CmpK {
        cmp: CmpOp,
        dst: u16,
        a: u16,
        konst: u32,
    },
    /// `dst = a <cmp> null` (or `undefined` when `undef`).
    CmpNil {
        cmp: CmpOp,
        dst: u16,
        a: u16,
        undef: bool,
    },
    /// Branch on `a <cmp> null` (or `undefined` when `undef`).
    CmpBrNil {
        cmp: CmpOp,
        a: u16,
        undef: bool,
        if_true: bool,
        target: u32,
    },
    /// `return undefined`.
    RetUndef,
    CmpBrK {
        cmp: CmpOp,
        a: u16,
        konst: u32,
        if_true: bool,
        target: u32,
    },
    /// A run of compares of `a` against constants, decided at once: go to
    /// the target of the first compare that would have branched, or past
    /// the run ([`RegProto::switches`], built by `build_switches`).
    Switch {
        a: u16,
        table: u32,
    },
    /// Fused `typeof x ===/!== "<one of the eight typeof names>"` in branch
    /// position — a direct type-tag test replacing the
    /// `Unary{Typeof}; CmpBrK` pair: no typeof string materialized, no
    /// `Value` clone/drop, no string comparison, no const load. Sound
    /// because `typeof` is total and effect-free (dropping its intermediate
    /// string is unobservable) and `Value::type_of` returns exactly these
    /// eight statics, so content equality against such a literal is
    /// `type_of(x) == tag` (loose `==` on two strings is strict). Literals
    /// outside the eight names keep the generic compare. `br_on_eq` folds
    /// the comparison kind and branch polarity: branch when
    /// `(type_of == tag) == br_on_eq`.
    TypeofBr {
        src: u16,
        #[serde(with = "crate::codecache::typeof_tag")]
        tag: TypeofTag,
        br_on_eq: bool,
        target: u32,
    },

    // ---- property access ----
    GetProp {
        dst: u16,
        obj: u16,
        name: u32,
        ic: u32,
    },
    SetProp {
        dst: u16,
        obj: u16,
        name: u32,
        src: u16,
        ic: u32,
    },
    GetElem {
        dst: u16,
        obj: u16,
        key: u16,
    },
    SetElem {
        dst: u16,
        obj: u16,
        key: u16,
        src: u16,
    },
    DelProp {
        dst: u16,
        obj: u16,
        name: u32,
    },
    DelElem {
        dst: u16,
        obj: u16,
        key: u16,
    },
    HasProp {
        dst: u16,
        key: u16,
        obj: u16,
    },

    // ---- calls ----
    /// Arguments live in the CONTIGUOUS canonical registers `at..at+argc`
    /// (moved out by the callee — they are dead operand slots). `func`/`this`
    /// may be any register and are cloned, never moved.
    Call {
        dst: u16,
        func: u16,
        this: u16,
        at: u16,
        argc: u16,
        has_this: bool,
    },
    /// A [`ROp::Call`] of one to three arguments that reads them from the
    /// registers in `args` (a dying temp tagged [`TAKE`] moves, a local is
    /// copied) instead of from `at..at+argc`: the moves that would have
    /// gathered them there are not emitted. `at` is still where they would
    /// have gone, for the paths that want them contiguous. `argc_this` is
    /// the argument count, with bit 7 set when `this` is supplied.
    CallRegs {
        dst: u16,
        func: u16,
        this: u16,
        at: u16,
        args: [u16; 3],
        argc_this: u8,
    },
    New {
        dst: u16,
        ctor: u16,
        at: u16,
        argc: u16,
    },
    CallSpread {
        dst: u16,
        func: u16,
        this: u16,
        args: u16,
    },
    NewSpread {
        dst: u16,
        ctor: u16,
        args: u16,
    },
    /// The head of a call expanded in place (inline.rs): when `regs[func]`
    /// is a closure of the function [`RegProto::inlines`]`[site]` names,
    /// sharing the captured variables the copy reads, the copied body that
    /// follows runs as the call, one call level deep; otherwise (and always
    /// under an op budget) this goes to `fail`, the original call op.
    InlineCall {
        func: u16,
        site: u32,
        fail: u32,
    },
    /// `LoadUpvalue { dst: func, idx }` fused with the [`ROp::InlineCall`]
    /// that follows it: the guard reads the callee from upvalue `idx`
    /// itself, and only when it fails is the callee loaded into
    /// `regs[func]` (as the `LoadUpvalue` would have, uninitialized binding
    /// and all) on the way to `fail`. The call op consumes `regs[func]`, so
    /// nothing else reads it.
    InlineCallUp {
        func: u16,
        idx: u32,
        site: u32,
        fail: u32,
    },
    /// The head of a `new` expanded in place (inline.rs): as
    /// [`ROp::InlineCall`], and when the guard passes and `regs[func]`'s
    /// own `prototype` is an object, a fresh object inheriting from it goes
    /// in `regs[this]` (what [[Construct]] would make). A `prototype` that
    /// is anything else goes to `fail` too, before anything is made.
    InlineNew {
        func: u16,
        this: u16,
        site: u32,
        fail: u32,
    },
    /// A `return` in a body expanded by [`ROp::InlineNew`]: as
    /// [`ROp::InlineRet`], with the constructor's result — `regs[src]` when
    /// it is an object, `regs[this]` otherwise.
    InlineRetNew {
        dst: u16,
        src: u16,
        this: u16,
        target: u32,
    },
    /// The return of a body expanded by [`ROp::InlineCall`]: leave the call
    /// level it entered, put `regs[src]` in the call's destination `dst`,
    /// and go on at `target`, the op after the original call.
    InlineRet {
        dst: u16,
        src: u16,
        target: u32,
    },
    /// [`ROp::InlineRet`] of `undefined`.
    InlineRetUndef {
        dst: u16,
        target: u32,
    },
    /// [`ROp::InlineRet`] for a call whose result nothing reads: leave the
    /// call level and go on at `target`.
    InlineLeave {
        target: u32,
    },
    /// A point in a copied body past which the copy does not go (an op it
    /// cannot hold, or a block that throws after the copy did something):
    /// the call goes on as a real call. A frame of the callee is made from
    /// the copy's registers ([`InlineSite::exit`]) and run from op `pc` of
    /// the callee's own code; the caller waits under it, as under a call,
    /// to go on at `target`, the op after the original call, with the
    /// result in the call's destination.
    InlineExit {
        site: u32,
        pc: u32,
        target: u32,
    },
    Ret {
        src: u16,
    },
    /// Mirror of `Op::ReturnUndefined` (returns `frame.completion`).
    RetCompletion,
    Throw {
        src: u16,
    },
    ThrowConstAssign,

    // ---- exceptions / completions ----
    /// Push a try handler recording the CANONICAL operand depth (`depth`),
    /// so an unwind can clear the dead registers above it and place the
    /// exception at `canon(depth)`. `catch`/`finally` are rpcs
    /// (`u32::MAX` = absent), mirroring `Op::PushTryHandler`.
    PushTryHandler {
        catch: u32,
        finally: u32,
        depth: u16,
    },
    PopTryHandler,
    /// `break`/`continue` crossing enclosing `finally` regions: park a
    /// `Jump` completion and run the crossed finallys (mirror of
    /// `Op::CompletionJump`; `target` is an rpc).
    CompletionJump {
        target: u32,
        boundary: u32,
    },
    /// Start of a finalizer landing pad: park the routed-in completion for
    /// this region (mirror of `Op::EnterFinally`).
    EnterFinally,
    /// End of a `finally` body: resume a parked completion, or fall through
    /// on the normal path (mirror of `Op::EndFinally`).
    EndFinally,
    /// IteratorClose on the abrupt-exit landing pad (mirror of
    /// `Op::IteratorClose`; consults the parked completion).
    IteratorClose {
        it: u16,
    },

    // ---- closures / objects / arrays ----
    Closure {
        dst: u16,
        idx: u32,
    },
    NewObject {
        dst: u16,
    },
    /// Elements move out of canonical registers `at..at+n`.
    NewArray {
        dst: u16,
        at: u16,
        n: u16,
    },
    /// Object-literal template instantiation ([`Op::NewObjectTpl`]): values
    /// move out of canonical registers `at..at+n`.
    NewObjectTpl {
        dst: u16,
        at: u16,
        n: u16,
        tpl: u32,
    },
    ArraySpread {
        arr: u16,
        src: u16,
    },
    DefineProp {
        kind: DefKind,
        obj: u16,
        key: u16,
        val: u16,
    },
    SetHomeObject {
        obj: u16,
        val: u16,
    },
    ObjectSpread {
        target: u16,
        src: u16,
    },
    /// Excluded keys move out of canonical registers `at..at+n`.
    CopyDataPropsExcept {
        target: u16,
        src: u16,
        at: u16,
        n: u16,
    },
    GetTemplateObject {
        dst: u16,
        idx: u32,
    },
    NewRegExp {
        dst: u16,
        pattern: u32,
        flags: u32,
    },
    /// Parts move out of canonical registers `at..at+n`.
    ConcatStrings {
        dst: u16,
        at: u16,
        n: u16,
    },
    RequireObjectCoercible {
        src: u16,
    },
    RequireCoercible {
        src: u16,
    },
    RequireIterResult {
        src: u16,
    },
    SetFunctionNameFromKey {
        prefix: u32,
        key: u16,
        val: u16,
    },
    SetProtoFromLiteral {
        obj: u16,
        src: u16,
    },

    // ---- iteration ----
    GetIterator {
        dst: u16,
        src: u16,
    },
    IterNext {
        dst: u16,
        it: u16,
    },
    /// Fused sync for-of round (`Op::IteratorStepValue`): writes the stepped
    /// value to `dst` and the done flag to `dst + 1`.
    IterStepValue {
        dst: u16,
        next: u16,
        it: u16,
    },
    ForInEnumerate {
        dst: u16,
        src: u16,
    },
    /// Writes the next key to `dst` and the has-next flag to `dst + 1`.
    ForInNext {
        dst: u16,
    },
    ForInPop,
}

// =============================================================================
// Eligibility + stack effects
// =============================================================================

/// The stack effect of one translatable op: values popped and pushed on the
/// straight-line path. `None` = the op is outside the translated subset (the
/// whole function declines). Branch/terminal shapes are handled by the
/// callers (`flow_out`, the emitter) — this covers operand traffic only.
fn effect(op: &Op) -> Option<(u32, u32)> {
    use Op::*;
    Some(match op {
        Nop => (0, 0),
        LoadConst(_) | LoadUndefined | LoadHole | LoadNull | LoadTrue | LoadFalse | LoadThis
        | LoadNewTarget | LoadArg(_) | LoadRestArgs(_) | LoadLocal(_) | LoadCell(_)
        | LoadUpvalue(_) | LoadGlobal(_) | LoadGlobalTypeof(_) | LoadArguments | ArgsLength
        | ArrayPushElision => (0, 1),
        RequireObjectCoercible | RequireIterResult => (0, 0),
        ArgsGet => (1, 1),
        BindThisSloppy => (1, 1),
        StoreLocal(_)
        | StoreLocalChecked(_)
        | StoreCell(_)
        | StoreCellChecked(_)
        | InitCell(_)
        | StoreUpvalue(_)
        | StoreUpvalueChecked(_)
        | StoreGlobal(_)
        | RequireCoercible
        | Pop => (1, 0),
        InitLocalTdz(_)
        | InitCellTdz(_)
        | IncLocalStmt { .. }
        | IncCellStmt { .. }
        | CopyLocal { .. }
        | LoadCellInit { .. }
        | ForInPop => (0, 0),
        LoadLocalConst { .. } | LoadCellConst { .. } => (0, 2),
        AddLocalConst { .. }
        | ArithLocalConst { .. }
        | AddCellConst { .. }
        | ArithCellConst { .. } => (0, 1),
        DeclareGlobal { .. } | CanDeclareGlobalFunc(_) => (0, 0),
        DefineGlobalFunc { .. } => (1, 0),
        Dup => (0, 1),
        Swap | Rot3 => (0, 0),
        NewObject | GetTemplateObject(_) | NewRegExp { .. } | Closure(_) => (0, 1),
        NewObjectTpl { n, .. } => (*n, 1),
        NewArray(n) | ConcatStrings(n) => (*n, 1),
        ArraySpread | ObjectSpread => (2, 1),
        CopyDataPropertiesExcept(n) => (*n + 2, 1),
        DefineField | DefineMethod | DefineGetter | DefineSetter | DefineMethodGetter
        | DefineMethodSetter => (3, 1),
        SetHomeObject | SetFunctionNameFromKey(_) => (0, 0),
        SetProtoFromLiteral => (1, 0),
        GetProp(_) | DeleteProp(_) => (1, 1),
        SetProp(_) | GetPropDynamic | DeletePropDynamic | HasProp => (2, 1),
        SetPropDynamic => (3, 1),
        JumpIfNullish(_) => (0, 0),
        Call(argc) => (*argc + 2, 1),
        CallMethodless(argc) => (*argc + 1, 1),
        New(argc) => (*argc + 1, 1),
        CallSpread => (3, 1),
        NewSpread => (2, 1),
        Return | Throw => (1, 0),
        ReturnUndefined | ThrowConstAssign => (0, 0),
        Add | Sub | Mul | Div | Mod | Pow | BitAnd | BitOr | BitXor | Shl | Shr | UShr => (2, 1),
        Neg | Pos | ToNumeric | Inc | Dec | BitNot | Not | TypeofExpr | ToPropertyKey
        | ToStringOp | Await => (1, 1),
        Eq | Ne | StrictEq | StrictNe | Lt | Le | Gt | Ge | InstanceOf => (2, 1),
        Jump(_) => (0, 0),
        JumpIfTrue(_) | JumpIfFalse(_) => (1, 0),
        CmpBranchFalse { .. } | CmpBranchTrue { .. } => (2, 0),
        CmpCellConstBranchFalse { .. }
        | CmpCellConstBranchTrue { .. }
        | CmpLocalConstBranchFalse { .. }
        | CmpLocalConstBranchTrue { .. } => (0, 0),
        JumpIfFalsyPeek(_) | JumpIfTruthyPeek(_) | JumpIfNullishPeek(_) => (0, 0),
        PushTryHandler { .. }
        | PopTryHandler
        | CompletionJump { .. }
        | EnterFinally
        | EndFinally => (0, 0),
        IteratorClose => (1, 0),
        GetIterator | ForInEnumerate => (1, 1),
        IteratorNext => (0, 1),
        IteratorStepValue => (2, 2),
        ForInNext => (0, 2),
        // Everything else — try/finally machinery, `with`/eval scope ops,
        // super/private/class wiring, dispose, suspension, delegation,
        // dynamic import, `Op::LoopKernel` (the unboxed kernels stay in
        // charge of their functions), IteratorClose (coupled to the parked-
        // completion machinery) — declines the function.
        _ => return None,
    })
}

/// Control-flow shape of one translatable op.
enum FlowKind {
    /// Falls through only.
    Linear,
    /// Unconditional jump.
    Jump(u32),
    /// Conditional: both fallthrough and target, at the same depth (after
    /// `effect` pops).
    Branch(u32),
    /// Peek-branch: the TARGET edge keeps the top value; the fallthrough
    /// edge pops it.
    PeekBranch(u32),
    /// Return/Throw: no successors.
    Terminal,
}

fn flow_of(op: &Op) -> FlowKind {
    use Op::*;
    match op {
        Jump(t) => FlowKind::Jump(*t),
        JumpIfTrue(t) | JumpIfFalse(t) | JumpIfNullish(t) => FlowKind::Branch(*t),
        CmpBranchFalse { target, .. }
        | CmpBranchTrue { target, .. }
        | CmpCellConstBranchFalse { target, .. }
        | CmpCellConstBranchTrue { target, .. }
        | CmpLocalConstBranchFalse { target, .. }
        | CmpLocalConstBranchTrue { target, .. } => FlowKind::Branch(*target),
        JumpIfFalsyPeek(t) | JumpIfTruthyPeek(t) | JumpIfNullishPeek(t) => FlowKind::PeekBranch(*t),
        Return | ReturnUndefined | Throw | ThrowConstAssign | CompletionJump { .. } => {
            FlowKind::Terminal
        }
        _ => FlowKind::Linear,
    }
}

// =============================================================================
// TDZ / depth dataflow
// =============================================================================

/// Bitset over local slots that MIGHT hold the TDZ marker at a program point.
/// The first 64 slots live inline (the dataflow copies a set per label, and
/// most functions have no more locals than that), the rest in `hi`.
#[derive(Clone, PartialEq, Eq)]
struct TdzSet {
    lo: u64,
    hi: Box<[u64]>,
}

impl TdzSet {
    fn empty(n: u32) -> TdzSet {
        TdzSet {
            lo: 0,
            hi: vec![0u64; n.saturating_sub(64).div_ceil(64) as usize].into_boxed_slice(),
        }
    }
    fn word(&mut self, i: u32) -> &mut u64 {
        match i / 64 {
            0 => &mut self.lo,
            w => &mut self.hi[w as usize - 1],
        }
    }
    fn set(&mut self, i: u32) {
        *self.word(i) |= 1 << (i % 64);
    }
    fn clear(&mut self, i: u32) {
        *self.word(i) &= !(1 << (i % 64));
    }
    fn get(&self, i: u32) -> bool {
        let w = match i / 64 {
            0 => self.lo,
            w => self.hi[w as usize - 1],
        };
        (w >> (i % 64)) & 1 != 0
    }
    /// Join: a local is maybe-TDZ after the join if it is on ANY inflow edge.
    fn union_with(&mut self, other: &TdzSet) -> bool {
        let mut changed = self.lo | other.lo != self.lo;
        self.lo |= other.lo;
        for (a, b) in self.hi.iter_mut().zip(other.hi.iter()) {
            let n = *a | *b;
            if n != *a {
                *a = n;
                changed = true;
            }
        }
        changed
    }
}

/// Apply one op's effect on the maybe-TDZ set. Reads of a local through the
/// TDZ-checking stack ops PROVE the slot initialized on the fallthrough path
/// (they throw otherwise), so they clear the bit.
fn tdz_transfer(op: &Op, tdz: &mut TdzSet) {
    use Op::*;
    match op {
        InitLocalTdz(i) => tdz.set(*i),
        StoreLocal(i) => tdz.clear(*i),
        // Checked reads/writes prove the slot initialized past this point.
        LoadLocal(i) | StoreLocalChecked(i) | IncLocalStmt { local: i, .. } => tdz.clear(*i),
        LoadLocalConst { local, .. }
        | AddLocalConst { local, .. }
        | ArithLocalConst { local, .. }
        | CmpLocalConstBranchFalse { local, .. }
        | CmpLocalConstBranchTrue { local, .. } => tdz.clear(*local),
        CopyLocal { src, dest } => {
            tdz.clear(*src);
            tdz.clear(*dest);
        }
        _ => {}
    }
}

/// Label states by stack ip.
type LabelMap = HashMap<u32, LabelState, std::hash::BuildHasherDefault<crate::fxhash::FxHasher>>;

/// Per-label converged state from the pre-emission dataflow.
struct LabelState {
    depth: u32,
    tdz: TdzSet,
}

// =============================================================================
// Translator
// =============================================================================

/// One virtual-stack slot during emission.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Entry {
    /// Value lives in `canon(depth)`.
    Temp,
    /// Value lives in register `r` — an alias created by `Dup`; always
    /// `r < canon(own depth)`, see the module docs for why that is sound.
    Reg(u16),
    /// Lazy local reference (TDZ already checked at push where needed).
    Local(u16),
    /// Lazy constant (const-table index).
    K(u32),
    Undef,
    Null,
    True,
    False,
    Hole,
    This,
    NewTarget,
}

struct Emitter<'a> {
    /// The function's const pool — read only by build-time fusions that
    /// need a constant's value (the `TypeofBr` typeof-name check).
    consts: &'a [crate::bytecode::Const],
    num_locals: u16,
    code: Vec<ROp>,
    entries: Vec<Entry>,
    tdz: TdzSet,
    /// Highest register index used so far (register-file size − 1).
    max_reg: u16,
    /// Number of inline-cache sites assigned so far.
    ics: u32,
    /// rpc of the last emitted single-`dst` op whose result is the current
    /// virtual-stack top (for the `StoreLocal` dst-rewrite peephole).
    last_def: Option<usize>,
    /// Normally-reachable ips from the pass-A dataflow: an `EndFinally` at a
    /// normally-unreachable ip sits in an unwind-only pad and never falls
    /// through (the entering unwind always parked a completion).
    normal_visited: Vec<bool>,
    /// `Op::CompletionJump` targets with NO converged label state (sorted).
    /// Reached only through parked completions, so phase 2 draws no edge for
    /// them; emitting a reachable jump to one declines the function.
    unseeded_cj: Vec<u32>,
    /// Per-op budget charges, index-parallel to `code` (see
    /// [`RegProto::costs`]).
    costs: Vec<u32>,
    /// Stack-op units consumed but not yet charged (elided lazy loads,
    /// `Nop`s, peepholed stores, a fused window's trailing pure ops):
    /// charged into the next anchor on the same path, or sunk into a
    /// [`ROp::Charge`] at a fall-through edge.
    pending: u32,
    /// Set by a fusion arm whose window has trailing PURE stack ops after
    /// the semantic anchor (the method-call prologue's `Swap`): the number
    /// of window units up to and including the anchor. `None` = the anchor
    /// is the window's last unit.
    anchor_units: Option<u32>,
    /// Set by a fusion that rewrote an already-emitted op into the window's
    /// anchor instead of emitting one (the `TypeofBr` fusion): the index of
    /// that op, which takes the window's units on top of its own.
    folded_into: Option<usize>,
    /// `code.len()` at the most recent label: ops before it ran on the
    /// fall-through path only, so a rewrite that reaches back to an emitted
    /// op (the `TypeofBr` fusion) must find it at or after this index.
    label_floor: usize,
}

/// Register ops that are PURE for budget purposes: no user code, no throw,
/// no heap- or host-visible effect — executing one past the stack tier's
/// exhaustion point is unobservable, because the uncatchable budget throw
/// kills the frame before anything can read a register. Everything else is
/// an ANCHOR: it takes the accumulated charge as a hard `pre` check and
/// must not execute unless the stack tier would have reached its twin.
/// (Whitelist deliberately minimal — anchoring a pure op is always sound.)
/// The compare that gives `b <cmp'> a` the result and side effects of
/// `a <cmp> b` when `a` is a constant: equality is symmetric, an ordering
/// flips, and a constant has no coercion to run, so which operand converts
/// first cannot be observed.
fn mirror_cmp(cmp: CmpOp) -> CmpOp {
    match cmp {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Ge => CmpOp::Le,
        eq => eq,
    }
}

fn rop_budget_pure(op: &ROp) -> bool {
    matches!(
        op,
        ROp::Charge
            | ROp::LoopKernel { .. }
            | ROp::Mov { .. }
            | ROp::Const { .. }
            | ROp::Undef { .. }
            | ROp::Null { .. }
            | ROp::Bool { .. }
            | ROp::Hole { .. }
            | ROp::This { .. }
            | ROp::NewTarget { .. }
    )
}

/// Translate a function's final stack bytecode into a register program.
/// Returns `None` when the function contains any op outside the translated
/// subset, contains loop kernels, or exceeds the register budget. `consts`
/// is read only by build-time fusions that need a constant's VALUE (the
/// `TypeofBr` typeof-name check). `pos` is the stack code's per-op source
/// position table (index-parallel to `code`, or empty when untracked); each
/// emitted register op inherits the position of the stack op it stands for.
pub fn regify(
    code: &[Op],
    num_locals: u32,
    consts: &[crate::bytecode::Const],
    pos: &[u32],
    kernels: &[crate::bytecode::Kernel],
) -> Option<RegProto> {
    if code.is_empty() || num_locals > u16::MAX as u32 / 2 {
        return None;
    }
    // Embedded loop kernels: for the whole ANALYSIS (effect/flow/TDZ), an
    // `Op::LoopKernel` behaves exactly like its preserved FALLBACK header op
    // — that is what the stack tier executes whenever the kernel does not
    // (guard decline, budget, and every generic iteration after a bail).
    // The kernel path itself only ever leaves via `KOp::Exit`, whose resume
    // ips are forced to be labels below so a resume lands on canonical
    // state.
    fn real_op<'a>(op: &'a Op, kernels: &'a [crate::bytecode::Kernel]) -> &'a Op {
        if let Op::LoopKernel(i) = op {
            &kernels[*i as usize].fallback
        } else {
            op
        }
    }
    let real = |op| real_op(op, kernels);
    // Phase 1: eligibility + label collection.
    let mut labels: Vec<u32> = Vec::new();
    let mut kernel_resume_ips: Vec<u32> = Vec::new();
    for op in code {
        let rop = real(op);
        effect(rop)?;
        match flow_of(rop) {
            FlowKind::Jump(t) | FlowKind::Branch(t) | FlowKind::PeekBranch(t) => labels.push(t),
            _ => {}
        }
        match rop {
            Op::PushTryHandler { catch, finally } => {
                if *catch != u32::MAX {
                    labels.push(*catch);
                }
                if *finally != u32::MAX {
                    labels.push(*finally);
                }
            }
            Op::CompletionJump { target, .. } => labels.push(*target),
            _ => {}
        }
        if let Op::LoopKernel(i) = op {
            for kop in kernels[*i as usize].code.iter() {
                if let crate::bytecode::KOp::Exit { resume_ip, .. } = kop {
                    labels.push(*resume_ip);
                    kernel_resume_ips.push(*resume_ip);
                }
            }
        }
    }
    kernel_resume_ips.sort_unstable();
    kernel_resume_ips.dedup();
    labels.sort_unstable();
    labels.dedup();
    let mut label_bits = vec![false; code.len() + 1];
    for &l in &labels {
        if let Some(b) = label_bits.get_mut(l as usize) {
            *b = true;
        }
    }
    let is_label = |ip: u32| label_bits.get(ip as usize).copied().unwrap_or(false);

    // The conservative maybe-TDZ set for handler entries: a throw can occur
    // at ANY point in the guarded region, so a catch/finally label assumes
    // every TDZ-able local (an `InitLocalTdz` target anywhere in the body)
    // might be uninitialized. Costs only a TdzCheck per read in the rare
    // catch/finally code.
    let all_tdz = {
        let mut t = TdzSet::empty(num_locals);
        for op in code {
            if let Op::InitLocalTdz(i) = op {
                t.set(*i);
            }
        }
        t
    };

    // Phase 2: depth + maybe-TDZ dataflow to a fixpoint over the labels.
    // Depths are deterministic per label (mismatch = malformed input: bail);
    // TDZ sets grow monotonically under union, so this converges.
    //
    // TWO passes. Pass A draws only the NORMAL control-flow edges (plus
    // catch entries, whose code completes normally), recording which ips
    // are normally reachable: an `EndFinally` in an unwind-only
    // finally pad (a for-of close pad — no normal edge ever enters it) can
    // never fall through (the unwind that entered the pad always parked a
    // completion first), so its dead fall-through edge must not constrain
    // the join after the pad. Pass B re-runs the flow with the finally
    // edges too (catch at `depth + 1` — the exception register — and
    // finally at the push-time depth, both with the conservative TDZ set),
    // treating a
    // normally-unreachable `EndFinally` as terminal.
    let dataflow = |handler_edges: bool,
                    endfin_linear: &dyn Fn(u32) -> bool|
     -> Option<(LabelMap, Vec<bool>)> {
        // Never iterated (get/insert only).
        let mut label_states = LabelMap::default();
        let mut visited = vec![false; code.len()];
        let mut changed = true;
        while changed {
            changed = false;
            let mut cur: Option<(u32, TdzSet)> = Some((0, TdzSet::empty(num_locals)));
            for ip in 0..code.len() as u32 {
                if is_label(ip) {
                    // Merge fall-in state into the label, then continue FROM
                    // the label's converged state.
                    if let Some((depth, tdz)) = cur.take() {
                        // The sweep continues from this label's state, so a
                        // change here needs no further sweep.
                        match label_states.get_mut(&ip) {
                            Some(st) => {
                                if st.depth != depth {
                                    return None;
                                }
                                st.tdz.union_with(&tdz);
                            }
                            None => {
                                label_states.insert(ip, LabelState { depth, tdz });
                            }
                        }
                    }
                    cur = label_states.get(&ip).map(|st| (st.depth, st.tdz.clone()));
                }
                let Some((depth, mut tdz)) = cur else {
                    cur = None;
                    continue;
                };
                visited[ip as usize] = true;
                let op = real(&code[ip as usize]);
                let (pops, pushes) = effect(op).unwrap();
                if depth < pops {
                    return None; // malformed: operand-stack underflow
                }
                let after = depth - pops + pushes;
                // Register indices are u16: `canon(depth) = num_locals + depth`
                // (plus a scratch slot) must stay addressable. A pathological
                // operand-stack depth (a 60k-element array literal) declines.
                if num_locals + after + 8 > u16::MAX as u32 {
                    return None;
                }
                tdz_transfer(op, &mut tdz);
                // Propagate to the branch target (if any). Only a target
                // this sweep has already passed needs another sweep: a later
                // one is reached with the merged state.
                let mut edge = |target: u32, depth: u32, tdz: &TdzSet| -> Option<()> {
                    if target as usize > code.len() {
                        return None;
                    }
                    let behind = target <= ip;
                    match label_states.get_mut(&target) {
                        Some(st) => {
                            if st.depth != depth {
                                return None;
                            }
                            if st.tdz.union_with(tdz) && behind {
                                changed = true;
                            }
                        }
                        None => {
                            label_states.insert(
                                target,
                                LabelState {
                                    depth,
                                    tdz: tdz.clone(),
                                },
                            );
                            if behind {
                                changed = true;
                            }
                        }
                    }
                    Some(())
                };
                if let Op::PushTryHandler { catch, finally } = op {
                    // A catch clause is entered by a throw but LEAVES like
                    // any other code, so what follows it — the finalizer of
                    // a `try/catch/finally` whose try body always throws,
                    // and the code after that — is normally reachable: its
                    // edge is drawn in both passes.
                    if *catch != u32::MAX {
                        edge(*catch, depth + 1, &all_tdz)?;
                    }
                    if handler_edges && *finally != u32::MAX {
                        edge(*finally, depth, &all_tdz)?;
                    }
                }
                if matches!(op, Op::EndFinally) && !endfin_linear(ip) {
                    cur = None;
                    continue;
                }
                cur = match flow_of(op) {
                    FlowKind::Linear => Some((after, tdz)),
                    FlowKind::Jump(t) => {
                        edge(t, after, &tdz)?;
                        None
                    }
                    FlowKind::Branch(t) => {
                        edge(t, after, &tdz)?;
                        Some((after, tdz))
                    }
                    FlowKind::PeekBranch(t) => {
                        // Target keeps the top value; fallthrough pops it.
                        edge(t, depth, &tdz)?;
                        Some((depth - 1, tdz))
                    }
                    FlowKind::Terminal => None,
                };
            }
        }
        Some((label_states, visited))
    };
    // Without a `finally` the two passes draw the same edges: one does.
    let has_finally = code.iter().any(|op| match real(op) {
        Op::PushTryHandler { finally, .. } => *finally != u32::MAX,
        Op::EndFinally => true,
        _ => false,
    });
    let (label_states, normal_visited) = if has_finally {
        // Pass A: no finally edges; every EndFinally provisionally falls
        // through.
        let (_, normal_visited) = dataflow(false, &|_| true)?;
        // Pass B: handler edges; an EndFinally falls through iff its pad is
        // ever entered on the normal path.
        let endfin_linear = |ip: u32| normal_visited[ip as usize];
        let (label_states, _) = dataflow(true, &endfin_linear)?;
        (label_states, normal_visited)
    } else {
        dataflow(true, &|_| true)?
    };

    // Embedded-kernel validation: every kernel exit must land on a SEEDED
    // label whose operand depth equals the exit shape's length — that is
    // the contract that lets the runtime write the shape into canonical
    // registers and resume. A mismatch (or an unreached resume label)
    // declines the whole function; the stack tier keeps it.
    for (ip, op) in code.iter().enumerate() {
        if let Op::LoopKernel(i) = op {
            let k = &kernels[*i as usize];
            // The header is a back-edge target, so it is a label; its depth
            // is the BASE every exit shape sits on top of (an enclosing
            // for-of's iterator lives below the loop on the operand stack).
            let base = label_states.get(&(ip as u32)).map(|st| st.depth)?;
            for kop in k.code.iter() {
                if let crate::bytecode::KOp::Exit { resume_ip, shape } = kop {
                    let st = label_states.get(resume_ip)?;
                    if st.depth != base + k.shapes[*shape as usize].len() as u32 {
                        return None;
                    }
                }
            }
        }
    }

    // CompletionJump targets are reached only through the PARKED completion
    // (phase 2 draws no edge): collect the ones no normal edge seeded, so a
    // reachable jump to one declines the function (its code was skipped and
    // the rpc mapping would be garbage) — e.g. a `while(true)` whose sole
    // exits break through a `finally`.
    let mut unseeded_cj: Vec<u32> = code
        .iter()
        .filter_map(|op| match op {
            Op::CompletionJump { target, .. } if !label_states.contains_key(target) => {
                Some(*target)
            }
            _ => None,
        })
        .collect();
    unseeded_cj.sort_unstable();
    unseeded_cj.dedup();

    // Phase 3: emission.
    let mut e = Emitter {
        consts,
        num_locals: num_locals as u16,
        code: Vec::with_capacity(code.len()),
        entries: Vec::new(),
        tdz: TdzSet::empty(num_locals),
        max_reg: num_locals.saturating_sub(1) as u16,
        ics: 0,
        last_def: None,
        normal_visited,
        unseeded_cj,
        costs: Vec::with_capacity(code.len()),
        pending: 0,
        anchor_units: None,
        folded_into: None,
        label_floor: 0,
    };
    // rpc of each stack ip (branch targets remapped through this at the end).
    let mut rpc_at: Vec<u32> = vec![0; code.len() + 1];
    let mut live = true;
    let mut ip: u32 = 0;
    while ip < code.len() as u32 {
        if is_label(ip) {
            if live {
                e.flush_all();
                // Charge stranded pure units on this fall-through edge
                // BEFORE the join (jump-in paths charged theirs at their
                // control op; `rpc_at` below makes them land past this).
                e.sink_pending();
                debug_assert_eq!(
                    e.entries.len() as u32,
                    label_states.get(&ip).map(|s| s.depth).unwrap_or(0)
                );
            } else {
                debug_assert_eq!(e.pending, 0, "dead code cannot strand units");
            }
            match label_states.get(&ip) {
                Some(st) => {
                    e.entries.clear();
                    e.entries.resize(st.depth as usize, Entry::Temp);
                    e.tdz = st.tdz.clone();
                    live = true;
                }
                None => live = false, // label never reached from anywhere
            }
            e.last_def = None;
            e.label_floor = e.code.len();
        }
        rpc_at[ip as usize] = e.code.len() as u32;
        if !live {
            // Unreachable op: emit nothing (jumps around it resolve to the
            // next emitted position).
            ip += 1;
            continue;
        }
        let emit_start = e.code.len();
        let (fallthrough, consumed) = if let Op::LoopKernel(kidx) = &code[ip as usize] {
            // Embedded kernel: the header is a back-edge target (a label),
            // so state here is already canonical. Emit the probe, then the
            // translated FALLBACK twin it falls through to on decline. The
            // fallback is translated as a 1-op slice: its branch target (a
            // stack ip) remaps through `rpc_at` at the end like any other,
            // and no fusion window can form across the substitution.
            e.push_op(ROp::LoopKernel {
                kernel: *kidx,
                base: e.entries.len() as u16,
            });
            let fb = &kernels[*kidx as usize].fallback;
            let (ft, c) = e.emit_op(std::slice::from_ref(fb), 0, &|_| false)?;
            debug_assert_eq!(c, 1);
            (ft, 1)
        } else {
            e.emit_op(code, ip, &is_label)?
        };
        e.assign_cost(emit_start, consumed);
        live = fallthrough;
        for k in 0..consumed {
            tdz_transfer(real(&code[(ip + k) as usize]), &mut e.tdz);
            if k > 0 {
                rpc_at[(ip + k) as usize] = e.code.len() as u32;
            }
        }
        ip += consumed;
    }
    // Stranded pure units on a live fall-off-the-end path charge before the
    // landing pad (jump-to-end targets land ON the pad, past this).
    if live {
        e.sink_pending();
    }
    debug_assert_eq!(e.pending, 0);
    rpc_at[code.len()] = e.code.len() as u32;
    // Per-register-op source positions, derived from the finished `rpc_at`
    // map: every register op emitted for stack ip `i` — flushes and charge
    // sinks included — lands in `[rpc_at[i], rpc_at[i+1])` (interior ops of a
    // multi-op window map to the window head, whose range then covers the
    // whole emission). `rpc_at` is monotone by construction, so this fills
    // the table left to right.
    let mut rpos: Vec<u32> = if pos.len() == code.len() {
        let mut rpos = vec![0u32; e.code.len()];
        for (ip, &p) in pos.iter().enumerate() {
            let (start, end) = (rpc_at[ip] as usize, rpc_at[ip + 1] as usize);
            rpos[start..end].fill(p);
        }
        // The end-of-code return pad pushed below inherits the last position.
        rpos.push(pos.last().copied().unwrap_or(0));
        rpos
    } else {
        Vec::new()
    };
    // Falling off the end of the code returns like the stack loop's
    // `ip >= code.len()` exit; also the landing pad for end-of-code jump
    // targets, so pc can never overrun. Costs one unit: the stack loop
    // charges at its head BEFORE the `ip >= len` return check.
    e.code.push(ROp::RetCompletion);
    e.costs.push(1);
    // Remap branch targets from stack ips to rpcs.
    for op in &mut e.code {
        if let ROp::PushTryHandler { catch, finally, .. } = op {
            if *catch != u32::MAX {
                *catch = rpc_at[*catch as usize];
            }
            if *finally != u32::MAX {
                *finally = rpc_at[*finally as usize];
            }
            continue;
        }
        if let Some(t) = rop_target_mut(op) {
            *t = rpc_at[*t as usize];
        }
    }
    let num_regs = e.max_reg as u32 + 1;
    // The high bit of a register index is the operand-consume marker.
    if num_regs >= TAKE as u32 || num_regs as usize > REG_WINDOW {
        return None;
    }
    let mut kernel_resume: Vec<(u32, u32)> = kernel_resume_ips
        .iter()
        .map(|&sip| (sip, rpc_at[sip as usize]))
        .collect();
    debug_assert_eq!(e.code.len(), e.costs.len());
    debug_assert!(rpos.is_empty() || rpos.len() == e.code.len());
    args_first(&mut e.code, &mut e.costs, &mut rpos, &kernel_resume);
    let direct_args = direct_args(&mut e.code, &kernel_resume);
    let direct_units = direct_args
        .as_deref()
        .map_or(0, |d| e.costs[..d.len()].iter().sum());
    // The leading argument loads are skipped by a direct call, so they do
    // not count against the function.
    let lean = lean_class(&e.code[direct_args.as_deref().map_or(0, <[u16]>::len)..]);
    // Last: every pass above reads branch targets off the ops themselves.
    let mut switches = build_switches(&mut e.code, &e.costs, consts);
    // After everything that reads the op sequence: it only adds ops after
    // the argument loads, of kinds already present.
    copy_jump_targets(
        &mut e.code,
        &mut e.costs,
        &mut rpos,
        &mut kernel_resume,
        &mut switches,
    );
    let ic = (0..e.ics).map(|_| IcEntry::new()).collect();
    let switches = switches.into_boxed_slice();
    Some(RegProto {
        switches,
        direct_units,
        lean,
        entry_init: num_locals as u16,
        entry_mask: crate::localize::low_bits(num_locals),
        entry_work: true,
        code: e.code,
        costs: e.costs.into_boxed_slice(),
        num_regs: num_regs as u16,
        direct_args,
        ic,
        pos: rpos.into_boxed_slice(),
        kernel_resume: kernel_resume.into_boxed_slice(),
        inlines: Box::new([]),
        inline_pos: Box::new([]),
    })
}

/// See [`RegProto::lean`].
pub const LEAN_NONE: u8 = 0;
/// See [`RegProto::lean`].
pub const LEAN_REGS: u8 = 1;
/// See [`RegProto::lean`].
pub const LEAN_FRAME: u8 = 2;
/// See [`RegProto::lean`].
pub const LEAN_CELLS: u8 = 3;

/// The [`RegProto::lean`] class of `code` (a function's ops after the
/// argument loads a direct call skips). The function-level conditions are
/// the compiler's to add.
fn lean_class(code: &[ROp]) -> u8 {
    let mut class = LEAN_REGS;
    for op in code {
        match op {
            // `arguments` needs the function object; a suspended frame
            // leaves the loop whole; global declarations belong to scripts.
            ROp::Arguments { .. }
            | ROp::Await { .. }
            | ROp::DeclareGlobal { .. }
            | ROp::CanDeclareGlobalFunc { .. }
            | ROp::DefineGlobalFunc { .. } => return LEAN_NONE,
            // Cells need a frame's cell vector.
            ROp::LoadCell { .. }
            | ROp::StoreCell { .. }
            | ROp::StoreCellChecked { .. }
            | ROp::InitCell { .. }
            | ROp::InitCellTdz { .. }
            | ROp::IncCell { .. }
            | ROp::LoadCellInit { .. }
            | ROp::AddCellK { .. }
            | ROp::ArithCellK { .. }
            | ROp::CmpBrCellK { .. } => class = LEAN_CELLS,
            ROp::Arg { .. }
            | ROp::RestArgs { .. }
            | ROp::ArgsLength { .. }
            | ROp::ArgsGet { .. }
            | ROp::PushTryHandler { .. }
            | ROp::PopTryHandler
            | ROp::CompletionJump { .. }
            | ROp::EnterFinally
            | ROp::EndFinally
            | ROp::IteratorClose { .. }
            | ROp::ForInEnumerate { .. }
            | ROp::ForInNext { .. }
            | ROp::ForInPop => class = class.max(LEAN_FRAME),
            _ => {}
        }
    }
    class
}

/// The most ops (besides the one that ends it) that [`copy_jump_targets`]
/// copies in place of a jump.
const COPY_MAX: usize = 4;

/// Where the block a jump lands on ends, when [`copy_jump_targets`] may
/// copy it: a short straight run of ops that ends in a return, a throw, a
/// jump or a conditional branch.
fn copy_block_end(code: &[ROp], start: usize) -> Option<usize> {
    for (k, op) in code.iter().enumerate().skip(start).take(COPY_MAX + 1) {
        match op {
            ROp::Ret { .. }
            | ROp::RetUndef
            | ROp::RetCompletion
            | ROp::Throw { .. }
            | ROp::ThrowConstAssign
            | ROp::Jmp { .. }
            | ROp::BrTrue { .. }
            | ROp::BrFalse { .. }
            | ROp::CmpBr { .. }
            | ROp::CmpBrK { .. }
            | ROp::CmpBrNil { .. }
            | ROp::CmpBrCellK { .. }
            | ROp::TypeofBr { .. } => return Some(k),
            // Ops tied to where they stand: the handler and completion
            // machinery, a kernel and its fallback twin, a resume point,
            // and the argument loads a direct call skips.
            ROp::LoopKernel { .. }
            | ROp::PushTryHandler { .. }
            | ROp::PopTryHandler
            | ROp::CompletionJump { .. }
            | ROp::EnterFinally
            | ROp::EndFinally
            | ROp::IteratorClose { .. }
            | ROp::Await { .. }
            | ROp::Arg { .. }
            | ROp::RestArgs { .. }
            | ROp::Arguments { .. }
            | ROp::ArgsLength { .. }
            | ROp::ArgsGet { .. }
            | ROp::Switch { .. }
            | ROp::BrFalsyKeep { .. }
            | ROp::BrTruthyKeep { .. }
            | ROp::BrNotNullishKeep { .. }
            | ROp::BrNullishUndef { .. } => return None,
            _ => {}
        }
    }
    None
}

/// The conditional branch `op` with its sense reversed, or `None` for an op
/// that is not one.
fn invert_branch(op: &ROp) -> Option<ROp> {
    let mut op = op.clone();
    match &mut op {
        ROp::BrTrue { src, target } => {
            op = ROp::BrFalse {
                src: *src,
                target: *target,
            }
        }
        ROp::BrFalse { src, target } => {
            op = ROp::BrTrue {
                src: *src,
                target: *target,
            }
        }
        ROp::CmpBr { if_true, .. }
        | ROp::CmpBrK { if_true, .. }
        | ROp::CmpBrNil { if_true, .. }
        | ROp::CmpBrCellK { if_true, .. } => *if_true = !*if_true,
        ROp::TypeofBr { br_on_eq, .. } => *br_on_eq = !*br_on_eq,
        _ => return None,
    }
    Some(op)
}

/// Replace each `Jmp` by a copy of the short block it lands on (see
/// [`copy_block_end`]), so the jump itself no longer runs:
///
/// * a jump to a jump goes straight to the second one's target;
/// * a jump to a block ending in a return, a throw or a jump becomes that
///   block;
/// * a jump to a block ending in a conditional branch becomes the block,
///   whose branch is followed by a `Jmp` to where the original falls
///   through. At a loop's back-edge the copied branch is reversed when that
///   keeps the loop going on its taken edge: the loop then runs one branch
///   per round where it ran a jump and a branch, and the `Jmp` runs only on
///   the way out. Either way neither path runs more ops than before.
///
/// Budget units stay exact: the jump's own units are charged by the first
/// copied op (nothing observable runs between them), each copied op
/// charges what its original does, and the added `Jmp` charges nothing.
/// The copies are ordinary ops: a call or a throw inside one resumes or
/// reports at the copy, whose source position is the original's, and
/// try-handlers are pushed and popped by ops, never by code ranges, so a
/// copy runs under the same handlers as the jump it replaces.
fn copy_jump_targets(
    code: &mut Vec<ROp>,
    costs: &mut Vec<u32>,
    rpos: &mut Vec<u32>,
    kernel_resume: &mut [(u32, u32)],
    switches: &mut [SwitchTable],
) {
    let n = code.len();
    // A jump to a jump takes the second one's target and units (bounded: a
    // cycle of jumps must not spin here).
    for i in 0..n {
        for _ in 0..8 {
            let ROp::Jmp { target } = &code[i] else { break };
            let t = *target as usize;
            match code.get(t) {
                Some(ROp::Jmp { target: u }) if t != i && *u as usize != t => {
                    let u = *u;
                    costs[i] += costs[t];
                    code[i] = ROp::Jmp { target: u };
                }
                _ => break,
            }
        }
    }
    let has_pos = rpos.len() == n;
    let mut out: Vec<ROp> = Vec::with_capacity(n + n / 4);
    let mut out_costs: Vec<u32> = Vec::with_capacity(n + n / 4);
    let mut out_pos: Vec<u32> = Vec::new();
    let mut map: Vec<u32> = vec![0; n + 1];
    let mut changed = false;
    for i in 0..n {
        map[i] = out.len() as u32;
        let copy = match &code[i] {
            ROp::Jmp { target } if *target as usize != i => {
                let t = *target as usize;
                copy_block_end(code, t).map(|b| (t, b))
            }
            _ => None,
        };
        let Some((t, b)) = copy else {
            out.push(code[i].clone());
            out_costs.push(costs[i]);
            if has_pos {
                out_pos.push(rpos[i]);
            }
            continue;
        };
        changed = true;
        let mut extra_units = costs[i];
        for k in t..=b {
            // A copied property or global access shares its original's
            // inline cache: the same name at the same place in the source
            // meets the same receivers, and an entry is used only after
            // its key is verified.
            out.push(code[k].clone());
            out_costs.push(costs[k] + std::mem::take(&mut extra_units));
            if has_pos {
                out_pos.push(rpos[k]);
            }
        }
        let last = out.len() - 1;
        if let Some(inverted) = invert_branch(&out[last]) {
            let taken = rop_target_mut(&mut out[last]).map_or(0, |t| *t);
            let fall = (b + 1) as u32;
            // At a back-edge, keep the loop (the code from the jump's target
            // up to the jump) on the taken edge.
            let inside = |x: u32| (t..=i).contains(&(x as usize));
            let reverse = t <= i && !inside(taken) && inside(fall);
            let rest = if reverse {
                out[last] = inverted;
                if let Some(tt) = rop_target_mut(&mut out[last]) {
                    *tt = fall;
                }
                taken
            } else {
                fall
            };
            out.push(ROp::Jmp { target: rest });
            out_costs.push(0);
            if has_pos {
                out_pos.push(rpos[b]);
            }
        }
    }
    if !changed {
        return;
    }
    map[n] = out.len() as u32;
    for op in &mut out {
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
    for (_, rpc) in kernel_resume.iter_mut() {
        *rpc = map[*rpc as usize];
    }
    for table in switches.iter_mut() {
        let arms = table
            .dense
            .iter_mut()
            .chain(table.nums.iter_mut().map(|(_, a)| a))
            .chain(table.strs.iter_mut().map(|(_, a)| a))
            .chain(std::iter::once(&mut table.default));
        for arm in arms {
            arm.target = map[arm.target as usize];
        }
    }
    *code = out;
    *costs = out_costs;
    if has_pos {
        *rpos = out_pos;
    }
}

/// Move the argument loads of a function that binds `this` (and
/// `new.target`) ahead of that binding, so they form the leading run a
/// direct call skips ([`RegProto::direct_args`]). The binding reads only
/// the frame's `this` and `new.target` into registers no argument load
/// writes, and neither it nor a load can throw or run user code, so the
/// order between them cannot be observed; each op keeps its budget units
/// and position. Nothing may jump into the reordered ops.
fn args_first(code: &mut [ROp], costs: &mut [u32], rpos: &mut [u32], kernel_resume: &[(u32, u32)]) {
    let m = code
        .iter()
        .take(3)
        .take_while(|op| {
            matches!(
                op,
                ROp::This { .. } | ROp::NewTarget { .. } | ROp::BindThisSloppy { .. }
            )
        })
        .count();
    if m == 0 {
        return;
    }
    let mut k = 0;
    while let Some(ROp::Arg { dst, idx }) = code.get(m + k) {
        let clash = code[..m].iter().any(|op| match op {
            ROp::This { dst: r } | ROp::NewTarget { dst: r } | ROp::BindThisSloppy { reg: r } => {
                r == dst
            }
            _ => true,
        });
        if *idx as usize != k || clash {
            break;
        }
        k += 1;
    }
    let end = (m + k) as u32;
    if k == 0
        || code.iter().any(|op| match op {
            ROp::PushTryHandler { catch, finally, .. } => *catch < end || *finally < end,
            _ => rop_target_mut(&mut op.clone()).is_some_and(|t| *t < end),
        })
        || kernel_resume.iter().any(|&(_, rpc)| rpc < end)
    {
        return;
    }
    code[..m + k].rotate_left(m);
    costs[..m + k].rotate_left(m);
    if rpos.len() == code.len() {
        rpos[..m + k].rotate_left(m);
    }
}

/// See [`RegProto::direct_args`].
fn direct_args(code: &mut [ROp], kernel_resume: &[(u32, u32)]) -> Option<Box<[u16]>> {
    let mut dsts = Vec::new();
    for (i, op) in code.iter().enumerate() {
        match op {
            ROp::Arg { dst, idx } if *idx as usize == i => dsts.push(*dst),
            _ => break,
        }
    }
    let k = dsts.len();
    for op in &code[k..] {
        match op {
            ROp::Arg { .. }
            | ROp::RestArgs { .. }
            | ROp::Arguments { .. }
            | ROp::ArgsLength { .. }
            | ROp::ArgsGet { .. } => return None,
            _ => {}
        }
    }
    // Nothing may re-enter the run: its ops would read an empty buffer.
    let mut min_target = u32::MAX;
    for op in code.iter_mut() {
        if let ROp::PushTryHandler { catch, finally, .. } = op {
            min_target = min_target.min(*catch).min(*finally);
        } else if let Some(t) = rop_target_mut(op) {
            min_target = min_target.min(*t);
        }
    }
    for (_, rpc) in kernel_resume {
        min_target = min_target.min(*rpc);
    }
    (min_target as usize >= k).then(|| dsts.into_boxed_slice())
}

pub(crate) fn rop_target_mut(op: &mut ROp) -> Option<&mut u32> {
    match op {
        ROp::Jmp { target }
        | ROp::BrTrue { target, .. }
        | ROp::BrFalse { target, .. }
        | ROp::BrFalsyKeep { target, .. }
        | ROp::BrTruthyKeep { target, .. }
        | ROp::BrNotNullishKeep { target, .. }
        | ROp::BrNullishUndef { target, .. }
        | ROp::CmpBr { target, .. }
        | ROp::CmpBrK { target, .. }
        | ROp::CmpBrNil { target, .. }
        | ROp::CmpBrCellK { target, .. }
        | ROp::TypeofBr { target, .. }
        | ROp::InlineCall { fail: target, .. }
        | ROp::InlineCallUp { fail: target, .. }
        | ROp::InlineNew { fail: target, .. }
        | ROp::InlineRet { target, .. }
        | ROp::InlineRetUndef { target, .. }
        | ROp::InlineLeave { target }
        | ROp::InlineExit { target, .. }
        | ROp::InlineRetNew { target, .. }
        | ROp::CompletionJump { target, .. } => Some(target),
        _ => None,
    }
}

/// Rewrite the destination register of a single-`dst` op (the `StoreLocal`
/// peephole). Must list every op the emitter marks as `last_def`.
fn rop_set_dst(op: &mut ROp, new_dst: u16) -> bool {
    match op {
        ROp::Mov { dst, .. }
        | ROp::Const { dst, .. }
        | ROp::Undef { dst }
        | ROp::Null { dst }
        | ROp::Bool { dst, .. }
        | ROp::Hole { dst }
        | ROp::This { dst }
        | ROp::NewTarget { dst }
        | ROp::Arg { dst, .. }
        | ROp::RestArgs { dst, .. }
        | ROp::Arguments { dst }
        | ROp::ArgsLength { dst }
        | ROp::ArgsGet { dst, .. }
        | ROp::LoadCell { dst, .. }
        | ROp::AddCellK { dst, .. }
        | ROp::ArithCellK { dst, .. }
        | ROp::LoadUpvalue { dst, .. }
        | ROp::LoadGlobal { dst, .. }
        | ROp::LoadGlobalTypeof { dst, .. }
        | ROp::Add { dst, .. }
        | ROp::AddK { dst, .. }
        | ROp::Arith { dst, .. }
        | ROp::ArithK { dst, .. }
        | ROp::Unary { dst, .. }
        | ROp::Cmp { dst, .. }
        | ROp::CmpK { dst, .. }
        | ROp::CmpNil { dst, .. }
        | ROp::InstanceOf { dst, .. }
        | ROp::GetProp { dst, .. }
        | ROp::SetProp { dst, .. }
        | ROp::GetElem { dst, .. }
        | ROp::SetElem { dst, .. }
        | ROp::DelProp { dst, .. }
        | ROp::DelElem { dst, .. }
        | ROp::HasProp { dst, .. }
        | ROp::Call { dst, .. }
        | ROp::CallRegs { dst, .. }
        | ROp::New { dst, .. }
        | ROp::CallSpread { dst, .. }
        | ROp::NewSpread { dst, .. }
        | ROp::Closure { dst, .. }
        | ROp::NewObject { dst }
        | ROp::NewArray { dst, .. }
        | ROp::NewObjectTpl { dst, .. }
        | ROp::GetTemplateObject { dst, .. }
        | ROp::NewRegExp { dst, .. }
        | ROp::ConcatStrings { dst, .. }
        | ROp::GetIterator { dst, .. }
        | ROp::IterNext { dst, .. } => {
            *dst = new_dst;
            true
        }
        _ => false,
    }
}

impl Emitter<'_> {
    fn canon(&self, depth: usize) -> u16 {
        self.num_locals + depth as u16
    }

    fn touch(&mut self, r: u16) {
        if r > self.max_reg {
            self.max_reg = r;
        }
    }

    fn push_op(&mut self, op: ROp) {
        self.last_def = None;
        self.code.push(op);
        self.costs.push(0);
    }

    /// Emit an op whose single `dst` produced the new virtual-stack top
    /// (arming the `StoreLocal` rewrite peephole).
    fn push_def(&mut self, op: ROp) {
        self.code.push(op);
        self.costs.push(0);
        self.last_def = Some(self.code.len() - 1);
    }

    /// Attach one emission window's stack-op units up to and including its
    /// semantic anchor (`anchor_units`, defaulting to all `consumed`) to the
    /// FIRST anchor op it emitted (see [`rop_budget_pure`]); trailing pure
    /// window units re-enter `pending`. An all-pure emission accumulates
    /// all of its units into `pending` for the next anchor.
    fn assign_cost(&mut self, start: usize, consumed: u32) {
        if let Some(i) = self.folded_into.take() {
            debug_assert_eq!(start, self.code.len(), "a folded window emits nothing");
            self.costs[i] += self.pending + consumed;
            self.pending = 0;
            return;
        }
        let anchor_units = self.anchor_units.take().unwrap_or(consumed);
        for i in start..self.code.len() {
            if !rop_budget_pure(&self.code[i]) {
                debug_assert!((1..=consumed).contains(&anchor_units));
                self.costs[i] = self.pending + anchor_units;
                self.pending = consumed - anchor_units;
                return;
            }
        }
        self.pending += consumed;
    }

    /// Sink accumulated pure units into a [`ROp::Charge`] — required before
    /// a control-flow join reached by fall-through, so every path into the
    /// join has charged exactly its own units.
    fn sink_pending(&mut self) {
        if self.pending > 0 {
            let n = self.pending;
            self.pending = 0;
            self.push_op(ROp::Charge);
            let i = self.code.len() - 1;
            self.costs[i] = n;
        }
    }

    /// Register that currently holds the value of `entries[pos]`, emitting a
    /// materialization for keyword/const entries (into the slot's canonical
    /// register — free, nothing else can occupy it).
    fn reg_of(&mut self, pos: usize) -> u16 {
        let c = self.canon(pos);
        match self.entries[pos] {
            Entry::Temp => c,
            Entry::Reg(r) => r,
            Entry::Local(l) => l,
            e => {
                self.materialize(pos, e, c);
                c
            }
        }
    }

    /// Force `entries[pos]` into its canonical register (for contiguous
    /// argument ranges and control-flow joins).
    fn canonicalize(&mut self, pos: usize) {
        let ent = self.entries[pos];
        if ent == Entry::Temp {
            return;
        }
        let c = self.canon(pos);
        match ent {
            Entry::Reg(r) => self.push_op(ROp::Mov { dst: c, src: r }),
            Entry::Local(l) => self.push_op(ROp::Mov { dst: c, src: l }),
            e => self.materialize(pos, e, c),
        }
        self.touch(c);
        self.entries[pos] = Entry::Temp;
    }

    fn materialize(&mut self, pos: usize, e: Entry, dst: u16) {
        let op = match e {
            Entry::K(idx) => ROp::Const { dst, idx },
            Entry::Undef => ROp::Undef { dst },
            Entry::Null => ROp::Null { dst },
            Entry::True => ROp::Bool { dst, v: true },
            Entry::False => ROp::Bool { dst, v: false },
            Entry::Hole => ROp::Hole { dst },
            Entry::This => ROp::This { dst },
            Entry::NewTarget => ROp::NewTarget { dst },
            Entry::Temp | Entry::Reg(_) | Entry::Local(_) => unreachable!(),
        };
        self.push_op(op);
        self.touch(dst);
        self.entries[pos] = Entry::Temp;
    }

    /// Flush the whole virtual stack to canonical form (control-flow edges).
    fn flush_all(&mut self) {
        for pos in 0..self.entries.len() {
            self.canonicalize(pos);
        }
        self.last_def = None;
    }

    /// Flush any lazy references to local `l` (an op is about to write it).
    fn flush_local(&mut self, l: u16) -> bool {
        let mut any = false;
        for pos in 0..self.entries.len() {
            if self.entries[pos] == Entry::Local(l) {
                self.canonicalize(pos);
                any = true;
            }
        }
        any
    }

    fn pop(&mut self) -> Entry {
        self.last_def = None;
        self.entries.pop().expect("virtual stack underflow")
    }

    /// Pop the top entry and return a register holding its value.
    fn pop_reg(&mut self) -> u16 {
        let pos = self.entries.len() - 1;
        let r = self.reg_of(pos);
        self.entries.pop();
        self.last_def = None;
        r
    }

    /// [`Self::pop_reg`] for an operand the op CONSUMES (its interpreter
    /// arm reads the field through the take-aware `rd!`): a dying
    /// canonical temp comes back tagged with [`TAKE`] so the interpreter
    /// moves the value instead of cloning. A `Local` (binding survives)
    /// or `Reg` alias (value shared with a live lower slot) stays a plain
    /// clone.
    fn pop_reg_take(&mut self) -> u16 {
        let pos = self.entries.len() - 1;
        let take = !matches!(self.entries[pos], Entry::Local(_) | Entry::Reg(_));
        let r = self.pop_reg();
        if take {
            r | TAKE
        } else {
            r
        }
    }

    /// Result register for an op producing at the current top.
    fn dst(&mut self) -> u16 {
        let c = self.canon(self.entries.len());
        self.touch(c);
        c
    }

    fn push_temp(&mut self) {
        self.entries.push(Entry::Temp);
    }

    fn next_ic(&mut self) -> u32 {
        let i = self.ics;
        self.ics += 1;
        i
    }

    /// Read of local `l`: TDZ-check when the dataflow could not prove the
    /// slot initialized, then push a lazy reference.
    fn push_local(&mut self, l: u32) {
        if self.tdz.get(l) {
            self.push_op(ROp::TdzCheck { src: l as u16 });
            self.tdz.clear(l);
        }
        self.entries.push(Entry::Local(l as u16));
    }

    /// TDZ guard for the fused local superinstructions (which read `local`
    /// directly as an operand).
    fn tdz_guard(&mut self, l: u32) {
        if self.tdz.get(l) {
            self.push_op(ROp::TdzCheck { src: l as u16 });
            self.tdz.clear(l);
        }
    }

    /// Store the popped top into local `l`, rewriting the defining op's `dst`
    /// when the value was produced by the immediately preceding op.
    fn store_local(&mut self, l: u16) {
        let needs_flush = self.entries.contains(&Entry::Local(l));
        if !needs_flush {
            if let (Some(def), Some(&Entry::Temp)) = (self.last_def, self.entries.last()) {
                if def + 1 == self.code.len() && rop_set_dst(&mut self.code[def], l) {
                    self.entries.pop();
                    self.last_def = None;
                    return;
                }
            }
            // A lazy top stores straight into the local.
            match self.entries.last().copied() {
                Some(Entry::Local(src)) if src == l => {
                    // x = x: nothing moves.
                    self.entries.pop();
                    self.last_def = None;
                    return;
                }
                Some(Entry::Local(src)) => {
                    self.entries.pop();
                    self.push_op(ROp::Mov { dst: l, src });
                    return;
                }
                Some(
                    e @ (Entry::K(_)
                    | Entry::Undef
                    | Entry::Null
                    | Entry::True
                    | Entry::False
                    | Entry::Hole
                    | Entry::This
                    | Entry::NewTarget),
                ) => {
                    let pos = self.entries.len() - 1;
                    self.materialize(pos, e, l);
                    self.entries.pop();
                    return;
                }
                _ => {}
            }
        } else {
            self.flush_local(l);
        }
        let src = self.pop_reg_take();
        self.push_op(ROp::Mov { dst: l, src });
    }

    /// Emit the translation of the op at `ip` (possibly fusing a following
    /// window). Returns `Some((live, consumed))` where `live` says whether
    /// execution can fall through and `consumed` how many stack ops the
    /// emission covered; `None` = untranslatable (unreachable here — phase 1
    /// vetted every op — but kept as a guard).
    fn emit_op(
        &mut self,
        code: &[Op],
        ip: u32,
        is_label: &dyn Fn(u32) -> bool,
    ) -> Option<(bool, u32)> {
        use Op::*;
        let op = &code[ip as usize];
        match op {
            Nop => {}
            LoadConst(i) => self.entries.push(Entry::K(*i)),
            LoadUndefined => self.entries.push(Entry::Undef),
            LoadHole | ArrayPushElision => self.entries.push(match op {
                LoadHole => Entry::Hole,
                // ArrayPushElision pushes plain `undefined` (see step_cold).
                _ => Entry::Undef,
            }),
            LoadNull => self.entries.push(Entry::Null),
            LoadTrue => self.entries.push(Entry::True),
            LoadFalse => self.entries.push(Entry::False),
            LoadThis => self.entries.push(Entry::This),
            LoadNewTarget => self.entries.push(Entry::NewTarget),
            LoadArg(i) => {
                let dst = self.dst();
                self.push_def(ROp::Arg { dst, idx: *i });
                self.push_temp();
            }
            LoadRestArgs(n) => {
                let dst = self.dst();
                self.push_def(ROp::RestArgs { dst, from: *n });
                self.push_temp();
            }
            LoadArguments => {
                let dst = self.dst();
                self.push_def(ROp::Arguments { dst });
                self.push_temp();
            }
            ArgsLength => {
                let dst = self.dst();
                self.push_def(ROp::ArgsLength { dst });
                self.push_temp();
            }
            ArgsGet => {
                let key = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::ArgsGet { dst, key });
                self.push_temp();
            }
            RequireObjectCoercible => {
                let pos = self.entries.len() - 1;
                let src = self.reg_of(pos);
                self.push_op(ROp::RequireObjectCoercible { src });
            }
            RequireIterResult => {
                let pos = self.entries.len() - 1;
                let src = self.reg_of(pos);
                self.push_op(ROp::RequireIterResult { src });
            }
            RequireCoercible => {
                let src = self.pop_reg();
                self.push_op(ROp::RequireCoercible { src });
            }
            BindThisSloppy => {
                // The sloppy-function prologue `this; BindThisSloppy;
                // StoreLocal(l)`: `this` is loaded into the local and
                // rebound there, with no temp to move out of afterwards.
                // Nothing reads the local between the two ops. The store's
                // unit rides to the next charged op, as an elided store's
                // does.
                if let (Some(Entry::This), Some(StoreLocal(l))) =
                    (self.entries.last(), code.get(ip as usize + 1))
                {
                    let l = *l as u16;
                    if !is_label(ip + 1) && !self.entries.contains(&Entry::Local(l)) {
                        self.entries.pop();
                        self.push_op(ROp::This { dst: l });
                        self.push_op(ROp::BindThisSloppy { reg: l });
                        self.anchor_units = Some(1);
                        return Some((true, 2));
                    }
                }
                // Rebind in place: materialize to canonical, mutate there.
                let pos = self.entries.len() - 1;
                self.canonicalize(pos);
                let reg = self.canon(pos);
                self.push_op(ROp::BindThisSloppy { reg });
            }

            // ---- locals ----
            LoadLocal(i) => self.push_local(*i),
            StoreLocal(i) => self.store_local(*i as u16),
            // An assignment the dataflow proved cannot hit the TDZ marker is
            // an ordinary store: the op that produced the value writes the
            // local directly and no store op is emitted at all.
            StoreLocalChecked(i) if !self.tdz.get(*i) => self.store_local(*i as u16),
            StoreLocalChecked(i) => {
                self.flush_local(*i as u16);
                let src = self.pop_reg_take();
                self.push_op(ROp::StoreLocalChecked {
                    local: *i as u16,
                    src,
                });
            }
            InitLocalTdz(i) => {
                self.flush_local(*i as u16);
                self.push_op(ROp::InitLocalTdz { local: *i as u16 });
            }
            LoadLocalConst { local, konst } => {
                self.push_local(*local);
                self.entries.push(Entry::K(*konst));
            }
            CmpLocalConstBranchFalse {
                local,
                konst,
                cmp,
                target,
            }
            | CmpLocalConstBranchTrue {
                local,
                konst,
                cmp,
                target,
            } => {
                self.tdz_guard(*local);
                self.flush_all();
                let if_true = matches!(op, CmpLocalConstBranchTrue { .. });
                self.push_op(ROp::CmpBrK {
                    cmp: *cmp,
                    a: *local as u16,
                    konst: *konst,
                    if_true,
                    target: *target,
                });
            }
            AddLocalConst { local, konst } => {
                self.tdz_guard(*local);
                let dst = self.dst();
                self.push_def(ROp::AddK {
                    dst,
                    a: *local as u16,
                    konst: *konst,
                });
                self.push_temp();
            }
            ArithLocalConst { local, konst, kind } => {
                self.tdz_guard(*local);
                let dst = self.dst();
                self.push_def(ROp::ArithK {
                    kind: *kind,
                    dst,
                    a: *local as u16,
                    konst: *konst,
                });
                self.push_temp();
            }
            IncLocalStmt { local, dec } => {
                self.flush_local(*local as u16);
                self.push_op(ROp::IncLocal {
                    local: *local as u16,
                    dec: *dec,
                });
            }
            CopyLocal { src, dest } => {
                self.tdz_guard(*src);
                self.flush_local(*dest as u16);
                if src != dest {
                    self.push_op(ROp::Mov {
                        dst: *dest as u16,
                        src: *src as u16,
                    });
                }
            }

            // ---- cells / upvalues ----
            LoadCell(i) => {
                let dst = self.dst();
                self.push_def(ROp::LoadCell { dst, cell: *i });
                self.push_temp();
            }
            LoadCellConst { cell, konst } => {
                let dst = self.dst();
                self.push_def(ROp::LoadCell { dst, cell: *cell });
                self.push_temp();
                self.entries.push(Entry::K(*konst));
            }
            StoreCell(i) => {
                let src = self.pop_reg_take();
                self.push_op(ROp::StoreCell { cell: *i, src });
            }
            StoreCellChecked(i) => {
                let src = self.pop_reg_take();
                self.push_op(ROp::StoreCellChecked { cell: *i, src });
            }
            InitCell(i) => {
                let src = self.pop_reg_take();
                self.push_op(ROp::InitCell { cell: *i, src });
            }
            InitCellTdz(i) => self.push_op(ROp::InitCellTdz { cell: *i }),
            IncCellStmt { cell, dec } => self.push_op(ROp::IncCell {
                cell: *cell,
                dec: *dec,
            }),
            LoadCellInit { src, dest } => self.push_op(ROp::LoadCellInit {
                src: *src,
                dest: *dest,
            }),
            AddCellConst { cell, konst } => {
                let dst = self.dst();
                self.push_def(ROp::AddCellK {
                    dst,
                    cell: *cell,
                    konst: *konst,
                });
                self.push_temp();
            }
            ArithCellConst { cell, konst, kind } => {
                let dst = self.dst();
                self.push_def(ROp::ArithCellK {
                    kind: *kind,
                    dst,
                    cell: *cell,
                    konst: *konst,
                });
                self.push_temp();
            }
            CmpCellConstBranchFalse {
                cell,
                konst,
                cmp,
                target,
            }
            | CmpCellConstBranchTrue {
                cell,
                konst,
                cmp,
                target,
            } => {
                self.flush_all();
                let if_true = matches!(op, CmpCellConstBranchTrue { .. });
                self.push_op(ROp::CmpBrCellK {
                    cmp: *cmp,
                    cell: *cell,
                    konst: *konst,
                    if_true,
                    target: *target,
                });
            }
            LoadUpvalue(i) => {
                let dst = self.dst();
                self.push_def(ROp::LoadUpvalue { dst, idx: *i });
                self.push_temp();
            }
            StoreUpvalue(i) => {
                let src = self.pop_reg_take();
                self.push_op(ROp::StoreUpvalue { idx: *i, src });
            }
            StoreUpvalueChecked(i) => {
                let src = self.pop_reg_take();
                self.push_op(ROp::StoreUpvalueChecked { idx: *i, src });
            }

            // ---- globals ----
            LoadGlobal(i) => {
                let dst = self.dst();
                let ic = self.next_ic();
                self.push_def(ROp::LoadGlobal { dst, name: *i, ic });
                self.push_temp();
            }
            StoreGlobal(i) => {
                let src = self.pop_reg_take();
                self.push_op(ROp::StoreGlobal { name: *i, src });
            }
            LoadGlobalTypeof(i) => {
                let dst = self.dst();
                self.push_def(ROp::LoadGlobalTypeof { dst, name: *i });
                self.push_temp();
            }
            DeclareGlobal { name, deletable } => self.push_op(ROp::DeclareGlobal {
                name: *name,
                deletable: *deletable,
            }),
            CanDeclareGlobalFunc(i) => self.push_op(ROp::CanDeclareGlobalFunc { name: *i }),
            DefineGlobalFunc { name, deletable } => {
                let src = self.pop_reg_take();
                self.push_op(ROp::DefineGlobalFunc {
                    name: *name,
                    deletable: *deletable,
                    src,
                });
            }

            // ---- stack manipulation ----
            Pop => {
                self.pop();
            }
            Dup => {
                // Assignment statement `x = v;` (`Dup; Store; Pop`): the
                // copy exists only to be dropped, so store the value itself.
                // The checked store qualifies when the dataflow proved the
                // local initialized. All three units are unobservable and
                // ride to the next charged op.
                if let (Some(StoreLocal(l) | StoreLocalChecked(l)), Some(Pop)) =
                    (code.get(ip as usize + 1), code.get(ip as usize + 2))
                {
                    let proven = matches!(code.get(ip as usize + 1), Some(StoreLocal(_)))
                        || !self.tdz.get(*l);
                    if proven && !is_label(ip + 1) && !is_label(ip + 2) {
                        self.store_local(*l as u16);
                        return Some((true, 3));
                    }
                }
                // Method-call idiom `Dup; GetProp(name); Swap` (the compiler's
                // `o.m(...)` prologue): fuse so it pays ONE property op (plus
                // at most one move) instead of three dispatches.
                if let (Some(GetProp(name)), Some(Swap)) =
                    (code.get(ip as usize + 1), code.get(ip as usize + 2))
                {
                    if !is_label(ip + 1) && !is_label(ip + 2) {
                        let pos = self.entries.len() - 1;
                        let obj = match self.entries[pos] {
                            Entry::Local(l) => l,
                            Entry::Reg(r) => r,
                            Entry::Temp => {
                                // The receiver belongs in the post-swap slot.
                                // When the op just emitted produced it,
                                // that op writes there directly (the
                                // `StoreLocal` rewrite, applied to a
                                // receiver); otherwise it is moved up.
                                let up = self.canon(pos + 1);
                                self.touch(up);
                                let retargeted = match self.last_def {
                                    Some(def) if def + 1 == self.code.len() => {
                                        rop_set_dst(&mut self.code[def], up)
                                    }
                                    _ => false,
                                };
                                if !retargeted {
                                    self.push_op(ROp::Mov {
                                        dst: up,
                                        src: self.canon(pos),
                                    });
                                }
                                self.last_def = None;
                                self.entries[pos] = Entry::Temp; // method lands here
                                up
                            }
                            e => {
                                // Materialize the lazy receiver directly into
                                // the post-swap slot.
                                let up = self.canon(pos + 1);
                                // materialize() writes entries[pos]; emit by hand.
                                let mat = match e {
                                    Entry::K(idx) => ROp::Const { dst: up, idx },
                                    Entry::Undef => ROp::Undef { dst: up },
                                    Entry::Null => ROp::Null { dst: up },
                                    Entry::True => ROp::Bool { dst: up, v: true },
                                    Entry::False => ROp::Bool { dst: up, v: false },
                                    Entry::Hole => ROp::Hole { dst: up },
                                    Entry::This => ROp::This { dst: up },
                                    Entry::NewTarget => ROp::NewTarget { dst: up },
                                    _ => unreachable!(),
                                };
                                self.push_op(mat);
                                self.touch(up);
                                up
                            }
                        };
                        let dst = self.canon(pos);
                        self.touch(dst);
                        let ic = self.next_ic();
                        self.push_op(ROp::GetProp {
                            dst,
                            obj,
                            name: *name,
                            ic,
                        });
                        // Post-swap shape: [method (canonical), receiver].
                        let recv = match self.entries[pos] {
                            Entry::Local(l) => Entry::Local(l),
                            Entry::Reg(r) => Entry::Reg(r),
                            _ => Entry::Temp,
                        };
                        self.entries[pos] = Entry::Temp;
                        self.entries.push(match recv {
                            // The receiver moved to canon(pos + 1) above.
                            Entry::Temp => Entry::Temp,
                            other => other,
                        });
                        // Budget anchor: the window's observable op is the
                        // `GetProp` at unit 2 of [Dup, GetProp, Swap] — the
                        // trailing pure `Swap` unit re-enters `pending`, so
                        // a getter still runs when the stack tier would
                        // have died exactly AT the Swap.
                        self.anchor_units = Some(2);
                        return Some((true, 3));
                    }
                }
                let pos = self.entries.len() - 1;
                let dup = match self.entries[pos] {
                    // Alias the canonical slot below (sound: r < canon(pos+1)).
                    Entry::Temp => Entry::Reg(self.canon(pos)),
                    e => e, // lazy entries (and existing aliases) copy freely
                };
                self.entries.push(dup);
            }
            Swap => self.swap_top2(),
            Rot3 => {
                // a b c -> b c a: flush the three entries, rotate via scratch.
                let n = self.entries.len();
                for pos in n - 3..n {
                    self.canonicalize(pos);
                }
                let (a, b, c) = (self.canon(n - 3), self.canon(n - 2), self.canon(n - 1));
                let scratch = self.canon(n);
                self.touch(scratch);
                self.push_op(ROp::Mov {
                    dst: scratch,
                    src: a,
                });
                self.push_op(ROp::Mov { dst: a, src: b });
                self.push_op(ROp::Mov { dst: b, src: c });
                self.push_op(ROp::Mov {
                    dst: c,
                    src: scratch,
                });
            }

            // ---- objects / arrays ----
            NewObject => {
                let dst = self.dst();
                self.push_def(ROp::NewObject { dst });
                self.push_temp();
            }
            NewArray(n) => {
                let n = *n as usize;
                let base = self.entries.len() - n;
                for pos in base..self.entries.len() {
                    self.canonicalize(pos);
                }
                let at = self.canon(base);
                self.entries.truncate(base);
                let dst = self.dst();
                self.push_def(ROp::NewArray {
                    dst,
                    at,
                    n: n as u16,
                });
                self.push_temp();
            }
            NewObjectTpl { idx, n } => {
                let n = *n as usize;
                let base = self.entries.len() - n;
                for pos in base..self.entries.len() {
                    self.canonicalize(pos);
                }
                let at = self.canon(base);
                self.entries.truncate(base);
                let dst = self.dst();
                self.push_def(ROp::NewObjectTpl {
                    dst,
                    at,
                    n: n as u16,
                    tpl: *idx,
                });
                self.push_temp();
            }
            GetTemplateObject(idx) => {
                let dst = self.dst();
                self.push_def(ROp::GetTemplateObject { dst, idx: *idx });
                self.push_temp();
            }
            ArraySpread => {
                let src = self.pop_reg_take();
                let pos = self.entries.len() - 1;
                let arr = self.reg_of(pos);
                self.push_op(ROp::ArraySpread { arr, src });
                // The array entry stays as the result.
            }
            DefineField | DefineMethod | DefineGetter | DefineSetter | DefineMethodGetter
            | DefineMethodSetter => {
                let val = self.pop_reg_take();
                let key = self.pop_reg_take();
                let pos = self.entries.len() - 1;
                let obj = self.reg_of(pos);
                let kind = match op {
                    DefineField => DefKind::Field,
                    DefineMethod => DefKind::Method,
                    DefineGetter => DefKind::Getter,
                    DefineSetter => DefKind::Setter,
                    DefineMethodGetter => DefKind::MethodGetter,
                    _ => DefKind::MethodSetter,
                };
                self.push_op(ROp::DefineProp {
                    kind,
                    obj,
                    key,
                    val,
                });
                // The object entry stays as the result.
            }
            SetHomeObject => {
                let n = self.entries.len();
                let val = self.reg_of(n - 1);
                let obj = self.reg_of(n - 3);
                self.push_op(ROp::SetHomeObject { obj, val });
            }
            ObjectSpread => {
                let src = self.pop_reg_take();
                let pos = self.entries.len() - 1;
                let target = self.reg_of(pos);
                self.push_op(ROp::ObjectSpread { target, src });
            }
            CopyDataPropertiesExcept(n) => {
                let n = *n as usize;
                let base = self.entries.len() - n;
                for pos in base..self.entries.len() {
                    self.canonicalize(pos);
                }
                let at = self.canon(base);
                self.entries.truncate(base);
                let src = self.pop_reg_take();
                let pos = self.entries.len() - 1;
                let target = self.reg_of(pos);
                self.push_op(ROp::CopyDataPropsExcept {
                    target,
                    src,
                    at,
                    n: n as u16,
                });
            }
            GetProp(i) => {
                let obj = self.pop_reg_take();
                let dst = self.dst();
                let ic = self.next_ic();
                self.push_def(ROp::GetProp {
                    dst,
                    obj,
                    name: *i,
                    ic,
                });
                self.push_temp();
            }
            SetProp(i) => {
                let src = self.pop_reg_take();
                let obj = self.pop_reg_take();
                let dst = self.dst();
                let ic = self.next_ic();
                self.push_def(ROp::SetProp {
                    dst,
                    obj,
                    name: *i,
                    src,
                    ic,
                });
                self.push_temp();
            }
            GetPropDynamic => {
                let key = self.pop_reg_take();
                let obj = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::GetElem { dst, obj, key });
                self.push_temp();
            }
            SetPropDynamic => {
                let src = self.pop_reg_take();
                let key = self.pop_reg_take();
                let obj = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::SetElem { dst, obj, key, src });
                self.push_temp();
            }
            DeleteProp(i) => {
                let obj = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::DelProp { dst, obj, name: *i });
                self.push_temp();
            }
            DeletePropDynamic => {
                let key = self.pop_reg_take();
                let obj = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::DelElem { dst, obj, key });
                self.push_temp();
            }
            HasProp => {
                let obj = self.pop_reg_take();
                let key = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::HasProp { dst, key, obj });
                self.push_temp();
            }
            SetFunctionNameFromKey(prefix) => {
                let n = self.entries.len();
                let val = self.reg_of(n - 1);
                let key = self.reg_of(n - 2);
                self.push_op(ROp::SetFunctionNameFromKey {
                    prefix: *prefix,
                    key,
                    val,
                });
            }
            SetProtoFromLiteral => {
                let src = self.pop_reg_take();
                let pos = self.entries.len() - 1;
                let obj = self.reg_of(pos);
                self.push_op(ROp::SetProtoFromLiteral { obj, src });
            }

            // ---- calls ----
            Call(argc) | CallMethodless(argc) => {
                let mut has_this = matches!(op, Call(_));
                let argc = *argc as usize;
                let base = self.entries.len() - argc;
                // A short argument list with a local in it is read where
                // it lies (`ROp::CallRegs`) instead of being gathered by
                // moves. An alias of a lower slot keeps the moves: its
                // read has to precede that slot's own (moving) one.
                let args = &self.entries[base..];
                let listed = (1..=3).contains(&argc)
                    && args.iter().any(|e| matches!(e, Entry::Local(_)))
                    && !args.iter().any(|e| matches!(e, Entry::Reg(_)));
                let mut arg_regs = [0u16; 3];
                for pos in base..self.entries.len() {
                    let c = self.canon(pos);
                    match self.entries[pos] {
                        // The paths that want the arguments contiguous
                        // still write its canonical register.
                        Entry::Local(l) if listed => {
                            arg_regs[pos - base] = l;
                            self.touch(c);
                        }
                        _ => {
                            self.canonicalize(pos);
                            if listed {
                                arg_regs[pos - base] = c | TAKE;
                            }
                        }
                    }
                }
                let at = self.canon(base);
                self.entries.truncate(base);
                // A plain call's receiver is a literal `undefined` still on
                // the virtual stack: the op supplies it itself (`has_this:
                // false`) instead of a register write to read it back from.
                let this = if !has_this {
                    0
                } else if matches!(self.entries.last(), Some(Entry::Undef)) {
                    self.entries.pop();
                    has_this = false;
                    0
                } else {
                    self.pop_reg_take()
                };
                let func = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(if listed {
                    ROp::CallRegs {
                        dst,
                        func,
                        this,
                        at,
                        args: arg_regs,
                        argc_this: argc as u8 | if has_this { 0x80 } else { 0 },
                    }
                } else {
                    ROp::Call {
                        dst,
                        func,
                        this,
                        at,
                        argc: argc as u16,
                        has_this,
                    }
                });
                self.push_temp();
            }
            New(argc) => {
                let argc = *argc as usize;
                let base = self.entries.len() - argc;
                for pos in base..self.entries.len() {
                    self.canonicalize(pos);
                }
                let at = self.canon(base);
                self.entries.truncate(base);
                let ctor = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::New {
                    dst,
                    ctor,
                    at,
                    argc: argc as u16,
                });
                self.push_temp();
            }
            CallSpread => {
                let args = self.pop_reg_take();
                let this = self.pop_reg_take();
                let func = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::CallSpread {
                    dst,
                    func,
                    this,
                    args,
                });
                self.push_temp();
            }
            NewSpread => {
                let args = self.pop_reg_take();
                let ctor = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::NewSpread { dst, ctor, args });
                self.push_temp();
            }
            Return if matches!(self.entries.last(), Some(Entry::Undef)) => {
                self.entries.pop();
                self.push_op(ROp::RetUndef);
                return Some((false, 1));
            }
            Return => {
                let src = self.pop_reg_take();
                self.push_op(ROp::Ret { src });
                return Some((false, 1));
            }
            ReturnUndefined => {
                self.push_op(ROp::RetCompletion);
                return Some((false, 1));
            }
            Throw => {
                let src = self.pop_reg_take();
                self.push_op(ROp::Throw { src });
                return Some((false, 1));
            }
            ThrowConstAssign => {
                self.push_op(ROp::ThrowConstAssign);
                return Some((false, 1));
            }

            // ---- exceptions / completions ----
            PushTryHandler { catch, finally } => {
                // A throw anywhere in the guarded region transfers to the
                // catch/finally label assuming all-canonical registers below
                // the recorded depth — flush so the surviving entries (e.g.
                // a for-of loop's iterator) live in their canonical slots.
                self.flush_all();
                let depth = self.entries.len() as u16;
                self.push_op(ROp::PushTryHandler {
                    catch: *catch,
                    finally: *finally,
                    depth,
                });
            }
            PopTryHandler => self.push_op(ROp::PopTryHandler),
            CompletionJump { target, boundary } => {
                // The jump target is reached only through the PARKED
                // completion (phase 2 draws no edge for it): it must have a
                // normally-seeded label state, or the code there was skipped
                // as unreachable and the rpc mapping would be garbage —
                // decline (e.g. a `while(true)` whose sole exits break
                // through a `finally`).
                if self.unseeded_cj.binary_search(target).is_ok() {
                    return None;
                }
                self.flush_all();
                self.push_op(ROp::CompletionJump {
                    target: *target,
                    boundary: *boundary,
                });
                return Some((false, 1));
            }
            EnterFinally => {
                self.flush_all();
                self.push_op(ROp::EnterFinally);
            }
            EndFinally => {
                // A parked completion may leave through handlers; the normal
                // path falls through. Either way the join expects canonical
                // registers.
                self.flush_all();
                self.push_op(ROp::EndFinally);
                // In an unwind-only pad (never entered on the normal path)
                // the completion is ALWAYS parked, so this never falls
                // through — and its phantom fall-through must not flow into
                // the join after the pad (pass B already excluded it).
                if !self.normal_visited[ip as usize] {
                    return Some((false, 1));
                }
            }
            IteratorClose => {
                let it = self.pop_reg();
                self.push_op(ROp::IteratorClose { it });
            }

            Closure(i) => {
                let dst = self.dst();
                self.push_def(ROp::Closure { dst, idx: *i });
                self.push_temp();
            }

            // ---- arithmetic / unary ----
            Add => self.add(),
            Sub => self.arith(ArithKind::Sub),
            Mul => self.arith(ArithKind::Mul),
            Div => self.arith(ArithKind::Div),
            Mod => self.arith(ArithKind::Mod),
            Pow => self.arith(ArithKind::Pow),
            BitAnd => self.arith(ArithKind::BitAnd),
            BitOr => self.arith(ArithKind::BitOr),
            BitXor => self.arith(ArithKind::BitXor),
            Shl => self.arith(ArithKind::Shl),
            Shr => self.arith(ArithKind::Shr),
            UShr => self.arith(ArithKind::UShr),
            Neg => self.unary(RUnary::Neg),
            Pos => self.unary(RUnary::Pos),
            ToNumeric => self.unary(RUnary::ToNumeric),
            Inc => self.unary(RUnary::Inc),
            Dec => self.unary(RUnary::Dec),
            BitNot => self.unary(RUnary::BitNot),
            Not => self.unary(RUnary::Not),
            TypeofExpr => self.unary(RUnary::Typeof),
            ToPropertyKey => self.unary(RUnary::ToKey),
            ToStringOp => self.unary(RUnary::ToStr),
            Await => {
                let src = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::Await { dst, src });
                self.push_temp();
            }

            // ---- comparison ----
            Eq => self.cmp(CmpOp::Eq),
            Ne => self.cmp(CmpOp::Ne),
            StrictEq => self.cmp(CmpOp::StrictEq),
            StrictNe => self.cmp(CmpOp::StrictNe),
            Lt => self.cmp(CmpOp::Lt),
            Gt => self.cmp(CmpOp::Gt),
            Le => self.cmp(CmpOp::Le),
            Ge => self.cmp(CmpOp::Ge),
            InstanceOf => {
                let b = self.pop_reg_take();
                let a = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::InstanceOf { dst, a, b });
                self.push_temp();
            }

            // ---- control flow ----
            Jump(t) => {
                self.flush_all();
                self.push_op(ROp::Jmp { target: *t });
                return Some((false, 1));
            }
            JumpIfTrue(t) | JumpIfFalse(t) => {
                // Pop the condition BEFORE flushing (its slot is dead on both
                // edges), then flush for the join.
                let src = self.pop_reg();
                self.flush_all();
                let opv = if matches!(op, JumpIfTrue(_)) {
                    ROp::BrTrue { src, target: *t }
                } else {
                    ROp::BrFalse { src, target: *t }
                };
                self.push_op(opv);
            }
            CmpBranchFalse { cmp, target } | CmpBranchTrue { cmp, target } => {
                let if_true = matches!(op, CmpBranchTrue { .. });
                // K-fold the right operand when it is a lazy constant.
                let konst = match self.entries.last() {
                    Some(Entry::K(k)) => {
                        let k = *k;
                        self.entries.pop();
                        self.last_def = None;
                        Some(k)
                    }
                    _ => None,
                };
                match konst {
                    Some(k) => {
                        let p = self.entries.len().wrapping_sub(1);
                        if let Some(tag) = self.typeof_test(*cmp, k, p) {
                            self.entries.pop();
                            self.typeof_br(tag, *cmp, if_true, *target);
                        } else {
                            let a = self.pop_reg();
                            self.flush_all();
                            self.push_op(ROp::CmpBrK {
                                cmp: *cmp,
                                a,
                                konst: k,
                                if_true,
                                target: *target,
                            });
                        }
                    }
                    None if matches!(self.entries.last(), Some(Entry::Null | Entry::Undef)) => {
                        let undef = self.entries.pop() == Some(Entry::Undef);
                        let a = self.pop_reg();
                        self.flush_all();
                        self.push_op(ROp::CmpBrNil {
                            cmp: *cmp,
                            a,
                            undef,
                            if_true,
                            target: *target,
                        });
                    }
                    // Constant written first: compare the other way round.
                    None if self.entries.len() >= 2
                        && matches!(
                            self.entries[self.entries.len() - 2],
                            Entry::K(_) | Entry::Null | Entry::Undef
                        ) =>
                    {
                        // `"function" === typeof x`, as minifiers write it.
                        let n = self.entries.len();
                        if let Entry::K(k) = self.entries[n - 2] {
                            if let Some(tag) = self.typeof_test(*cmp, k, n - 1) {
                                self.entries.truncate(n - 2);
                                self.typeof_br(tag, *cmp, if_true, *target);
                                return Some((true, 1));
                            }
                        }
                        let a = self.pop_reg();
                        let lazy = self.entries.pop().expect("checked above");
                        self.last_def = None;
                        self.flush_all();
                        let cmp = mirror_cmp(*cmp);
                        self.push_op(match lazy {
                            Entry::K(konst) => ROp::CmpBrK {
                                cmp,
                                a,
                                konst,
                                if_true,
                                target: *target,
                            },
                            e => ROp::CmpBrNil {
                                cmp,
                                a,
                                undef: e == Entry::Undef,
                                if_true,
                                target: *target,
                            },
                        });
                    }
                    None => {
                        let b = self.pop_reg();
                        let a = self.pop_reg();
                        self.flush_all();
                        self.push_op(ROp::CmpBr {
                            cmp: *cmp,
                            a,
                            b,
                            if_true,
                            target: *target,
                        });
                    }
                }
            }
            JumpIfFalsyPeek(t) | JumpIfTruthyPeek(t) | JumpIfNullishPeek(t) => {
                // The target edge keeps the value: it must sit in its
                // canonical slot on BOTH edges.
                let pos = self.entries.len() - 1;
                self.canonicalize(pos);
                self.flush_all();
                let src = self.canon(pos);
                let opv = match op {
                    JumpIfFalsyPeek(_) => ROp::BrFalsyKeep { src, target: *t },
                    JumpIfTruthyPeek(_) => ROp::BrTruthyKeep { src, target: *t },
                    _ => ROp::BrNotNullishKeep { src, target: *t },
                };
                self.push_op(opv);
                // Fallthrough pops the value.
                self.entries.pop();
            }
            JumpIfNullish(t) => {
                // Both edges keep the value (target sees `undefined`).
                let pos = self.entries.len() - 1;
                self.canonicalize(pos);
                self.flush_all();
                let reg = self.canon(pos);
                self.push_op(ROp::BrNullishUndef { reg, target: *t });
            }

            // ---- iteration ----
            GetIterator => {
                let src = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::GetIterator { dst, src });
                self.push_temp();
            }
            IteratorNext => {
                let pos = self.entries.len() - 1;
                let it = self.reg_of(pos);
                let dst = self.dst();
                self.push_def(ROp::IterNext { dst, it });
                self.push_temp();
            }
            IteratorStepValue => {
                let it = self.pop_reg_take();
                let next = self.pop_reg_take();
                let dst = self.dst();
                self.touch(dst + 1);
                self.push_op(ROp::IterStepValue { dst, next, it });
                self.push_temp();
                self.push_temp();
            }
            ForInEnumerate => {
                let src = self.pop_reg_take();
                let dst = self.dst();
                self.push_def(ROp::ForInEnumerate { dst, src });
                self.push_temp();
            }
            ForInNext => {
                let dst = self.dst();
                self.touch(dst + 1);
                self.push_op(ROp::ForInNext { dst });
                self.push_temp();
                self.push_temp();
            }
            ForInPop => self.push_op(ROp::ForInPop),

            ConcatStrings(n) => {
                let n = *n as usize;
                let base = self.entries.len() - n;
                for pos in base..self.entries.len() {
                    self.canonicalize(pos);
                }
                let at = self.canon(base);
                self.entries.truncate(base);
                let dst = self.dst();
                self.push_def(ROp::ConcatStrings {
                    dst,
                    at,
                    n: n as u16,
                });
                self.push_temp();
            }
            NewRegExp { pattern, flags } => {
                let dst = self.dst();
                self.push_def(ROp::NewRegExp {
                    dst,
                    pattern: *pattern,
                    flags: *flags,
                });
                self.push_temp();
            }

            _ => return None,
        }
        Some((true, 1))
    }

    /// Whether a compare-and-branch of the value at `entries[p]` against
    /// constant `k` is the dispatch idiom `typeof x === "number"`, and if so
    /// the type tag to test. Conditions: an equality compare against a
    /// string literal that IS one of the eight typeof names, whose other
    /// operand is the Temp defined by the immediately preceding
    /// `Unary{Typeof}` into this position's canonical register
    /// (`code.last()` — any interleaving materialization or flush would
    /// have emitted a later op, and a consumed/aliased result would not sit
    /// here as a Temp), with no label between the two: a jump landing after
    /// the `typeof` brings its own value in that register, and the fused
    /// branch would test the `typeof` operand instead. A literal outside
    /// the eight names (`typeof x === "Number"`) keeps the generic compare —
    /// it is reachable but cold.
    fn typeof_test(&self, cmp: CmpOp, k: u32, p: usize) -> Option<TypeofTag> {
        if !matches!(
            cmp,
            CmpOp::StrictEq | CmpOp::Eq | CmpOp::StrictNe | CmpOp::Ne
        ) {
            return None;
        }
        let tag = match self.consts.get(k as usize) {
            Some(crate::bytecode::Const::String(s)) => TypeofTag::of(s.as_str())?,
            _ => return None,
        };
        let fusable = self.code.len() > self.label_floor
            && matches!(self.entries.get(p), Some(Entry::Temp))
            && matches!(
                self.code.last(),
                Some(ROp::Unary { kind: RUnary::Typeof, dst, .. })
                    if *dst == self.canon(p)
            );
        fusable.then_some(tag)
    }

    /// Emit the [`ROp::TypeofBr`] that [`Self::typeof_test`] found, in place
    /// of the `Unary{Typeof}` just emitted and the compare-and-branch being
    /// translated. The caller has popped the compare's operands.
    ///
    /// When the branch needs no flush before it, the `Unary` itself is
    /// rewritten into the branch: it keeps the units it was charged, and
    /// takes this window's on top (`folded_into`) — `typeof` and the constant
    /// load are effect-free, so charging all of them before the branch is
    /// what the stack tier does. Otherwise the `Unary` becomes a `Charge`
    /// carrying its units where they were, and the branch follows the flush.
    fn typeof_br(&mut self, tag: TypeofTag, cmp: CmpOp, if_true: bool, target: u32) {
        let eq_kind = matches!(cmp, CmpOp::StrictEq | CmpOp::Eq);
        let unary_idx = self.code.len() - 1;
        // The fused-away `Unary` read its operand through the take-aware
        // `rd!`, so its `src` may carry [`TAKE`]. `TypeofBr` tests by
        // reference and indexes the field raw, so the bit is stripped here:
        // leaving it on indexed past the register file and panicked.
        // Dropping the take only keeps the dying temp's value alive until
        // its register is rewritten — the branch never needed to own it.
        let src = match self.code[unary_idx] {
            ROp::Unary { src, .. } => src & !TAKE,
            _ => unreachable!("typeof_test matched it"),
        };
        let br = ROp::TypeofBr {
            src,
            tag,
            br_on_eq: if eq_kind { if_true } else { !if_true },
            target,
        };
        self.last_def = None;
        if self.entries.iter().all(|e| *e == Entry::Temp) {
            self.code[unary_idx] = br;
            self.folded_into = Some(unary_idx);
        } else {
            self.code[unary_idx] = ROp::Charge;
            self.flush_all();
            self.push_op(br);
        }
    }

    fn add(&mut self) {
        // K-fold a lazy-const right operand into the AddK form.
        if let Some(Entry::K(k)) = self.entries.last() {
            let k = *k;
            self.entries.pop();
            self.last_def = None;
            let a = self.pop_reg_take();
            let dst = self.dst();
            self.push_def(ROp::AddK { dst, a, konst: k });
            self.push_temp();
            return;
        }
        let b = self.pop_reg_take();
        let a = self.pop_reg_take();
        let dst = self.dst();
        self.push_def(ROp::Add { dst, a, b });
        self.push_temp();
    }

    fn arith(&mut self, kind: ArithKind) {
        if let Some(Entry::K(k)) = self.entries.last() {
            let k = *k;
            self.entries.pop();
            self.last_def = None;
            let a = self.pop_reg_take();
            let dst = self.dst();
            self.push_def(ROp::ArithK {
                kind,
                dst,
                a,
                konst: k,
            });
            self.push_temp();
            return;
        }
        let b = self.pop_reg_take();
        let a = self.pop_reg_take();
        let dst = self.dst();
        self.push_def(ROp::Arith { kind, dst, a, b });
        self.push_temp();
    }

    fn unary(&mut self, kind: RUnary) {
        // `!0` and `!1`, the minifier's `true` and `false`: the negation of
        // a constant is decided here and stays lazy, like the literal it
        // stands for. Truthiness of a number, string, `null`, `undefined`
        // or boolean constant runs nothing.
        if kind == RUnary::Not {
            let truthy = match self.entries.last() {
                Some(Entry::True) => Some(true),
                Some(Entry::False | Entry::Null | Entry::Undef) => Some(false),
                Some(Entry::K(k)) => match self.consts.get(*k as usize) {
                    Some(crate::bytecode::Const::Number(n)) => Some(!(*n == 0.0 || n.is_nan())),
                    Some(crate::bytecode::Const::String(s)) => Some(s.len_utf16() != 0),
                    Some(crate::bytecode::Const::Bool(b)) => Some(*b),
                    Some(crate::bytecode::Const::Null | crate::bytecode::Const::Undefined) => {
                        Some(false)
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(truthy) = truthy {
                self.entries.pop();
                self.last_def = None;
                self.entries
                    .push(if truthy { Entry::False } else { Entry::True });
                return;
            }
        }
        let src = self.pop_reg_take();
        let dst = self.dst();
        self.push_def(ROp::Unary { kind, dst, src });
        self.push_temp();
    }

    fn cmp(&mut self, cmp: CmpOp) {
        // A lazy constant, `null` or `undefined` on the right is compared
        // in place instead of being loaded into a register first.
        match self.entries.last().copied() {
            Some(Entry::K(konst)) => {
                self.entries.pop();
                let a = self.pop_reg();
                let dst = self.dst();
                self.push_def(ROp::CmpK { cmp, dst, a, konst });
                self.push_temp();
                return;
            }
            Some(e @ (Entry::Null | Entry::Undef)) => {
                self.entries.pop();
                let a = self.pop_reg();
                let dst = self.dst();
                self.push_def(ROp::CmpNil {
                    cmp,
                    dst,
                    a,
                    undef: e == Entry::Undef,
                });
                self.push_temp();
                return;
            }
            _ => {}
        }
        // The same with the constant written first (`null === x`, the form
        // minifiers emit): compare the other way round.
        let n = self.entries.len();
        if n >= 2 {
            match self.entries[n - 2] {
                Entry::K(konst) => {
                    let a = self.pop_reg();
                    self.entries.pop();
                    let dst = self.dst();
                    self.push_def(ROp::CmpK {
                        cmp: mirror_cmp(cmp),
                        dst,
                        a,
                        konst,
                    });
                    self.push_temp();
                    return;
                }
                e @ (Entry::Null | Entry::Undef) => {
                    let a = self.pop_reg();
                    self.entries.pop();
                    let dst = self.dst();
                    self.push_def(ROp::CmpNil {
                        cmp: mirror_cmp(cmp),
                        dst,
                        a,
                        undef: e == Entry::Undef,
                    });
                    self.push_temp();
                    return;
                }
                _ => {}
            }
        }
        let b = self.pop_reg();
        let a = self.pop_reg();
        let dst = self.dst();
        self.push_def(ROp::Cmp { cmp, dst, a, b });
        self.push_temp();
    }

    /// `Swap` of the top two entries, preserving the alias invariants.
    fn swap_top2(&mut self) {
        let n = self.entries.len();
        let (i, j) = (n - 2, n - 1);
        let (a, b) = (self.entries[i], self.entries[j]);
        let lazy = |e: Entry| !matches!(e, Entry::Temp | Entry::Reg(_));
        match (a, b) {
            // Two lazy entries (or a below-alias moving down) swap freely.
            _ if lazy(a) && lazy(b) => self.entries.swap(i, j),
            // b is the dup alias of a (`Reg(canon(i))` above a Temp): the
            // stack holds the same value twice; a swap is a no-op.
            (Entry::Temp, Entry::Reg(r)) if r == self.canon(i) => {}
            (Entry::Temp, Entry::Reg(r)) => {
                // r aliases some slot below i, so it is a valid alias at i too.
                self.push_op(ROp::Mov {
                    dst: self.canon(j),
                    src: self.canon(i),
                });
                self.touch(self.canon(j));
                self.entries[i] = Entry::Reg(r);
                self.entries[j] = Entry::Temp;
            }
            (Entry::Temp, Entry::Temp) => {
                // Full three-move rotation through a scratch register.
                let (ci, cj) = (self.canon(i), self.canon(j));
                let scratch = self.canon(n);
                self.touch(scratch);
                self.push_op(ROp::Mov {
                    dst: scratch,
                    src: ci,
                });
                self.push_op(ROp::Mov { dst: ci, src: cj });
                self.push_op(ROp::Mov {
                    dst: cj,
                    src: scratch,
                });
            }
            (Entry::Temp, _b_lazy) => {
                // Value in canon(i) moves up; the lazy entry moves down.
                self.push_op(ROp::Mov {
                    dst: self.canon(j),
                    src: self.canon(i),
                });
                self.touch(self.canon(j));
                self.entries[i] = b;
                self.entries[j] = Entry::Temp;
            }
            (Entry::Reg(r), Entry::Temp) => {
                // a aliases r (< canon(i)); moving it up keeps it valid, and
                // the value at canon(j) moves down into canon(i).
                self.push_op(ROp::Mov {
                    dst: self.canon(i),
                    src: self.canon(j),
                });
                self.entries[i] = Entry::Temp;
                self.entries[j] = Entry::Reg(r);
            }
            (Entry::Reg(_), _) => {
                // Alias + lazy: both position-independent.
                self.entries.swap(i, j);
            }
            (_a_lazy, Entry::Temp) => {
                self.push_op(ROp::Mov {
                    dst: self.canon(i),
                    src: self.canon(j),
                });
                self.entries[j] = a;
                self.entries[i] = Entry::Temp;
            }
            (_a_lazy, Entry::Reg(r)) if r == self.canon(i) => {
                // b aliases canon(i), but slot i holds a LAZY entry — canon(i)
                // is a stale register only reachable through b; materialize b
                // up to canonical and swap the lazies.
                self.push_op(ROp::Mov {
                    dst: self.canon(j),
                    src: r,
                });
                self.touch(self.canon(j));
                self.entries[j] = Entry::Temp;
                self.entries.swap(i, j);
            }
            // Remaining combinations (lazy/lazy, lazy over a valid below-
            // alias) are position-independent: swap entries, move nothing.
            _ => self.entries.swap(i, j),
        }
        self.last_def = None;
    }
}
